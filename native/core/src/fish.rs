//! 养鱼：一条住在鱼缸里的鲸鱼（DeepSeek）替鱼主人先看视频。
//!
//! The engine walks the home feed and runs an auditable **watch plan** per
//! video (see `fishwatch`): metadata, official subtitle/outline, top comments
//! and danmaku peaks, optional local Whisper transcription, optional sampled
//! frames observed by DeepSeek vision. It then asks DeepSeek for a verdict and
//! stores both the verdict and its evidence in an embedded SQLite database
//! (`fish.db`, next to `settings.json`).
//!
//! Design rules that the rest of this module relies on:
//!
//! * **Every channel is a step.** A step that cannot run is recorded as
//!   `skipped(reason)` and the evidence line says so; it never silently
//!   disappears. Tiers (T0–T4) are presets of steps; the owner may edit each
//!   switch, which becomes 自定义.
//! * **A conversation with the player.** ASR polls an atomic playback flag and
//!   waits while any player is playing or buffering (`fish asr paused
//!   reason=playback` → `fish asr resumed waited_ms=…`). Audio for the fish has
//!   its own cache (`cache/fishaudio`, 2 GB LRU), separate from playback.
//! * **Never invent numbers.** Token counts come from DeepSeek's `usage`
//!   block (vision batches included); coverage is *timed seconds covered*, not
//!   characters.
//! * **One worker thread, one video at a time.** The worker `block_on`s the
//!   process-wide Tokio runtime; `conclusion/get` is spaced by
//!   [`crate::fishwatch::transcript::ConclusionGate`].
//!
//! The UI layer consumes [`FishEngine::snapshot`], [`FishEngine::stats`] and
//! [`FishEngine::verdicts`]; it never touches SQLite itself. Live progress is
//! pushed through [`FishEngine::set_step_hook`] and also mirrored in
//! `FishSnapshot::progress`, so a polling page sees the same step checklist.
//!
//! Lifecycle is generation-safe: [`FishEngine::start`] bumps a worker
//! generation, [`FishEngine::pause`] finishes the current video,
//! [`FishEngine::pause_now`] cancels it and returns the queue row, and
//! [`FishEngine::stop`] / [`FishEngine::shutdown`] invalidate the generation
//! and end the worker. The native page calls `shutdown` from `Drop`; a
//! navigation hook in `app.rs` is still needed to call it when leaving the page
//! before app exit.

// The engine's surface is consumed by the UI layer, which is wired in a later
// pass (`main.rs` and `ui/app.slint` belong to another change). Until then the
// whole module would be one long dead-code warning; remove this once
// `snapshot`/`stats`/`verdicts` are called from the app.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use md5::{Digest, Md5};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bilibili::{FavFolderState, Session};
use crate::fishwatch::agent::{AgentImageView, AgentReplyView, AgentStepView, AgentView};
use crate::fishwatch::agent_tools::{self, Candidate, OpenedVideo};
use crate::fishwatch::evidence::{Evidence, StepRecord};
use crate::fishwatch::frames::lab::{self, MovieSource};
use crate::fishwatch::montage;
use crate::fishwatch::poster;
use crate::fishwatch::steps::StepId;
use crate::fishwatch::transcript::ConclusionGate;
use crate::fishwatch::{
    AsrOptions, DeepseekOptions, Gathered, Meta, ProgressHook, StepProgress, StepSelection,
    VisionOptions, WatchConfig, WatchCtx, WatchRun,
};
use crate::settings::{self, Settings};

/// One feed card, as handed over by `bilibili::homepage_feed_from`.
pub type FeedItem = crate::bilibili::FeedVideo;

/// `fish.db` lives beside `settings.json`, i.e. in the project root.
const DB_FILE: &str = "fish.db";

// ---------------------------------------------------------------------------
// 食谱 (prompt presets)
// ---------------------------------------------------------------------------

/// One selectable "recipe": the instruction the owner can swap in one click
/// instead of writing a prompt from scratch.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct FishPreset {
    /// Stable id, so the picker can mark the active card after a restart.
    pub id: &'static str,
    /// Card title (2–4 characters read best).
    pub name: &'static str,
    /// One line under the title, explaining the taste.
    pub tagline: &'static str,
    /// What is written into `settings.fish_instruction`.
    pub body: &'static str,
}

/// The built-in recipes, in the order the picker shows them. The first one is
/// the default the app ships with.
pub const PRESETS: &[FishPreset] = &[
    FishPreset {
        id: "strict",
        name: "严格影评人",
        tagline: "默认。注水、复述、广告直接扣分",
        body: "按影评人的标准判断：值不值得花时间。注水、复述剧情、广告直接指出并扣分。",
    },
    FishPreset {
        id: "bait",
        name: "标题党克星",
        tagline: "标题与内容不符就吐刺",
        body: "只判断标题与内容是否一致。不一致就判不看，并引用最能证明不一致的那句话。",
    },
    FishPreset {
        id: "digest",
        name: "干货提取器",
        tagline: "只留可执行的步骤和参数",
        body: "只找可执行的东西：步骤、参数、结论、链接。找不到就判不看。",
    },
    FishPreset {
        id: "learner",
        name: "学习向导",
        tagline: "适不适合入门、缺什么前置",
        body: "判断适不适合入门：需要什么前置知识、能学到什么、哪一段讲得不清楚。",
    },
    FishPreset {
        id: "timebox",
        name: "时间管家",
        tagline: "给时间戳，只建议看哪几段",
        body: "估算最少需要看哪几段，给出时间戳；其余段落建议跳过。",
    },
    FishPreset {
        id: "debate",
        name: "争议雷达",
        tagline: "评论区在争什么，谁说得对",
        body: "评论区在争什么？两派各自最强的一句话是什么？视频有没有回避争议。",
    },
    FishPreset {
        id: "tech",
        name: "技术审稿",
        tagline: "数据自洽吗，结论站得住吗",
        body: "检查技术细节：数据是否自洽、结论是否被材料支持、有没有明显错误。",
    },
    FishPreset {
        id: "vibe",
        name: "下饭指数",
        tagline: "好不好看，适不适合下饭",
        body: "纯娱乐向：好不好看、笑点或爽点在哪、适不适合吃饭时看。",
    },
    FishPreset {
        id: "cold",
        name: "冷面吐槽",
        tagline: "毒舌模式，但句句有据",
        body: "毒舌一点，直接说难听的真话；但每一条都必须有材料里的依据。",
    },
];

/// Every built-in recipe.
pub fn presets() -> &'static [FishPreset] {
    PRESETS
}

/// The recipe whose body is exactly `instruction`, if any. The picker uses it
/// to mark the active card; an edited instruction simply highlights nothing.
pub fn active_preset(instruction: &str) -> Option<&'static FishPreset> {
    let wanted = instruction.trim();
    PRESETS.iter().find(|preset| preset.body == wanted)
}

/// OpenCode Go's OpenAI-compatible chat completions endpoint. Every request
/// carries an `x-opencode-session` header for gateway routing.
const OPENCODE_GO_URL: &str = "https://opencode.ai/zen/go/v1/chat/completions";

/// A per-conversation routing id for OpenCode Go. The gateway only requires a
/// non-empty value; keeping it stable lets related turns share a route.
fn opencode_session(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "o11a1-{prefix}-{stamp}-{}",
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// DeepSeek V4.1 Flash's official peak window is Beijing time 09:00–12:00 and
/// 14:00–18:00 on weekdays. Holidays are not modelled; the UI labels the price
/// as an estimate.
fn deepseek_is_peak(at: SystemTime) -> bool {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let beijing = secs.saturating_add(8 * 3600);
    let days = beijing / 86_400;
    // 1970-01-01 was a Thursday; 0 = Sunday, 1 = Monday, ...
    let weekday = (days + 4) % 7;
    if weekday == 0 || weekday == 6 {
        return false;
    }
    let hour = (beijing % 86_400) / 3_600;
    (9..12).contains(&hour) || (14..18).contains(&hour)
}

/// Official DeepSeek V4.1 Flash CNY price for one request. Cache hit / miss
/// prices differ between peak and off-peak; output is priced separately.
fn deepseek_cost_cny(cached: u64, miss: u64, output: u64, peak: bool) -> f64 {
    let (hit_price, miss_price, out_price) = if peak {
        (0.04, 2.0, 8.0)
    } else {
        (0.02, 1.0, 4.0)
    };
    (cached as f64 * hit_price
        + miss as f64 * miss_price
        + output as f64 * out_price)
        / 1_000_000.0
}
/// Bump when [`SCHEMA`] changes; stored in `kv('schema_version')`.
const SCHEMA_VERSION: &str = "4";
/// Front of a transcript that is always kept, in characters.
const PROMPT_HEAD_CHARS: usize = 12_000;
/// Tail of a long transcript that is kept so the ending is never lost.
const PROMPT_TAIL_CHARS: usize = 800;
/// Description characters kept in the prompt (they arrive as one long line).
const PROMPT_DESC_CHARS: usize = 400;
/// One comment, after whitespace collapse, never exceeds this many characters.
const PROMPT_COMMENT_CHARS: usize = 240;
/// Total character budget for the comment section of the prompt.
const PROMPT_COMMENTS_BUDGET: usize = 2_000;
/// A video judged less than this long ago is not queued again.
const DEDUPE_WINDOW_S: i64 = 7 * 24 * 3600;
/// Busiest danmaku minutes kept in the fallback signal.
#[cfg(test)]
const DANMAKU_TOP_MINUTES: usize = 5;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS kv (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS videos (
    bvid       TEXT PRIMARY KEY,
    cid        INTEGER NOT NULL DEFAULT 0,
    title      TEXT NOT NULL DEFAULT '',
    up_mid     INTEGER NOT NULL DEFAULT 0,
    up_name    TEXT NOT NULL DEFAULT '',
    duration_s INTEGER NOT NULL DEFAULT 0,
    view_count INTEGER NOT NULL DEFAULT 0,
    pub_ts     INTEGER NOT NULL DEFAULT 0,
    cover      TEXT NOT NULL DEFAULT '',
    tname      TEXT NOT NULL DEFAULT '',
    first_seen INTEGER NOT NULL DEFAULT 0,
    last_seen  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS signals (
    bvid              TEXT PRIMARY KEY REFERENCES videos(bvid) ON DELETE CASCADE,
    summary           TEXT NOT NULL DEFAULT '',
    outline_json      TEXT NOT NULL DEFAULT '[]',
    transcript        TEXT NOT NULL DEFAULT '',
    transcript_source TEXT NOT NULL DEFAULT 'none',
    transcript_chars  INTEGER NOT NULL DEFAULT 0,
    comments_json     TEXT NOT NULL DEFAULT '[]',
    danmaku_json      TEXT NOT NULL DEFAULT '[]',
    conclusion_code   INTEGER NOT NULL DEFAULT 0,
    fetched_at        INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS verdicts (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    bvid         TEXT NOT NULL REFERENCES videos(bvid) ON DELETE CASCADE,
    at           INTEGER NOT NULL,
    model        TEXT NOT NULL DEFAULT '',
    prompt_hash  TEXT NOT NULL DEFAULT '',
    score        REAL NOT NULL DEFAULT 0,
    verdict      TEXT NOT NULL DEFAULT '也许',
    one_line     TEXT NOT NULL DEFAULT '',
    reasons_json TEXT NOT NULL DEFAULT '[]',
    tags_json    TEXT NOT NULL DEFAULT '[]',
    quote        TEXT NOT NULL DEFAULT '',
    tokens_in    INTEGER NOT NULL DEFAULT 0,
    tokens_out   INTEGER NOT NULL DEFAULT 0,
    elapsed_ms   INTEGER NOT NULL DEFAULT 0,
    error        TEXT,
    channels      TEXT NOT NULL DEFAULT '',
    coverage      REAL NOT NULL DEFAULT 0,
    coverage_note TEXT NOT NULL DEFAULT '',
    cost_ms       INTEGER NOT NULL DEFAULT 0,
    cost_bytes    INTEGER NOT NULL DEFAULT 0,
    cost_tokens   INTEGER NOT NULL DEFAULT 0,
    steps_json    TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS queue (
    bvid       TEXT PRIMARY KEY,
    state      TEXT NOT NULL DEFAULT 'pending',
    priority   INTEGER NOT NULL DEFAULT 0,
    attempts   INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS watched (
    bvid   TEXT PRIMARY KEY,
    at     INTEGER NOT NULL,
    source TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS chats (
    id            TEXT PRIMARY KEY,
    title         TEXT NOT NULL DEFAULT '',
    created_at    INTEGER NOT NULL DEFAULT 0,
    updated_at    INTEGER NOT NULL DEFAULT 0,
    message_count INTEGER NOT NULL DEFAULT 0,
    tokens_in     INTEGER NOT NULL DEFAULT 0,
    tokens_out    INTEGER NOT NULL DEFAULT 0,
    tokens_cached INTEGER NOT NULL DEFAULT 0,
    cost_cny      REAL NOT NULL DEFAULT 0,
    model_ms      INTEGER NOT NULL DEFAULT 0,
    data          TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS active_findings (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    bvid            TEXT NOT NULL,
    title           TEXT NOT NULL DEFAULT '',
    up_name         TEXT NOT NULL DEFAULT '',
    cover           TEXT NOT NULL DEFAULT '',
    score           REAL NOT NULL DEFAULT 0,
    verdict         TEXT NOT NULL DEFAULT '',
    one_line        TEXT NOT NULL DEFAULT '',
    why_you         TEXT NOT NULL DEFAULT '',
    highlights_json TEXT NOT NULL DEFAULT '[]',
    best_segment    TEXT NOT NULL DEFAULT '',
    time_cost_min   INTEGER NOT NULL DEFAULT 0,
    risks_json      TEXT NOT NULL DEFAULT '[]',
    tags_json       TEXT NOT NULL DEFAULT '[]',
    confidence      REAL NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'new'
);
CREATE TABLE IF NOT EXISTS active_seen (
    bvid TEXT PRIMARY KEY,
    at   INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS active_runs (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    mode      TEXT NOT NULL DEFAULT 'fast',
    bvid      TEXT NOT NULL,
    title     TEXT NOT NULL DEFAULT '',
    up_name   TEXT NOT NULL DEFAULT '',
    cover     TEXT NOT NULL DEFAULT '',
    score     REAL NOT NULL DEFAULT 0,
    verdict   TEXT NOT NULL DEFAULT '',
    one_line  TEXT NOT NULL DEFAULT '',
    report    TEXT NOT NULL DEFAULT '',
    trace_json TEXT NOT NULL DEFAULT '{}',
    state     TEXT NOT NULL DEFAULT 'done',
    tokens_in INTEGER NOT NULL DEFAULT 0,
    tokens_out INTEGER NOT NULL DEFAULT 0,
    cost_cny  REAL NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_verdicts_at ON verdicts(at DESC);
CREATE INDEX IF NOT EXISTS idx_queue_state ON queue(state, priority DESC);
CREATE INDEX IF NOT EXISTS idx_watched_at ON watched(at DESC);
CREATE INDEX IF NOT EXISTS idx_chats_updated ON chats(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_active_findings_at ON active_findings(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_active_runs_at ON active_runs(created_at DESC);
INSERT INTO kv (k, v) VALUES ('schema_version', '4') ON CONFLICT(k) DO UPDATE SET v = excluded.v;
"#;

/// 养鱼出巡的流水线。
const SYSTEM_PROMPT: &str = "你是一条住在鱼缸里的鲸鱼，替鱼主人先看视频。你的职责是替他做决定：\
这个视频到底要不要花时间看。只依据材料判断，不编造数字、不编造情节。\
默认必须给出“看”或“不看”；只有材料确实不足以判断时才用“也许”，并在 reasons 里写清楚缺什么。\
严格输出 JSON 对象，不要输出 JSON 以外的任何文字。";

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// What the engine is doing right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum FishState {
    /// Nothing queued (or the last run finished its budget).
    Idle,
    /// `deepseek_key` is empty: no network at all until the user adds one.
    NeedsKey,
    Running,
    /// The queue is empty but auto-fill is on: the worker stays alive and
    /// waits for the page to feed it the next video.
    Waiting,
    Paused,
    /// The engine stopped on a fatal problem (e.g. `fish.db` became unwritable).
    Error(String),
}

impl Default for FishState {
    fn default() -> Self {
        FishState::Idle
    }
}

/// One poll of the engine: what the fish panel paints.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FishSnapshot {
    pub state: FishState,
    /// `pending` + `running` rows.
    pub queued: usize,
    /// Videos with a successful verdict (all time).
    pub done: u32,
    /// Queue rows currently in `error` state.
    pub errors: u32,
    /// `(bvid, title)` of the video being judged.
    pub current: Option<(String, String)>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Live per-step channel for the current (or most recent) video. `None`
    /// before the first run and after a clear. Kept in the snapshot so a
    /// polling UI needs no second call; [`FishEngine::set_step_hook`] is the
    /// push-style equivalent.
    pub progress: Option<FishProgressView>,
    /// The same run as a chat transcript: prompt, tool rows, DeepSeek thinking
    /// and the reply card. Kept beside `progress` because the Agent panel uses
    /// the richer shape while older surfaces keep the checklist.
    pub agent: Option<AgentView>,
    /// True when the worker is in single-step mode.
    pub agent_debug: bool,
    /// True while the worker is stopped at a single-step approval gate.
    pub agent_waiting: bool,
    /// True while a conversational Agent turn is in flight.
    pub chat_busy: bool,
    /// True while a `fish-worker` thread exists.
    pub worker_alive: bool,
    /// The newest successful verdict.
    pub last: Option<VerdictView>,
    /// True while the active patrol loop is running.
    pub active_running: bool,
    /// What the patrol loop is doing now.
    pub active_note: String,
    /// `(bvid, title)` currently being examined by the patrol loop.
    pub active_current: Option<(String, String)>,
    /// `fast` | `agent` for the current or most recent active run.
    pub active_mode: String,
    /// Findings written by the current patrol run.
    pub active_found: u32,
    /// Candidates skipped by the current patrol run.
    pub active_skipped: u32,
    /// Chat-style trace of the current (or most recent) patrol video: system
    /// prompt, tool rows, model judgement and the finding reply.
    pub active_agent: Option<AgentView>,
    /// Cumulative model usage for the current patrol run.
    pub active_tokens_in: u64,
    pub active_tokens_out: u64,
    pub active_tokens_cached: u64,
    pub active_cost_cny: f64,
    /// Markdown report from the last one-shot 热门分析 run.
    pub active_report: Option<String>,
    /// 赛博湖泊 montage worker: progress and the last finished entry.
    pub montage: montage::MontageStatus,
    pub poster: poster::PosterStatus,
}

/// Model usage accumulated across every video the patrol has judged in this
/// run. The per-video trace keeps its own numbers; this is the run total the
/// header shows.
#[derive(Clone, Debug, Default)]
struct ActiveUsage {
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    cost_cny: f64,
}

/// One finished video of a 热门分析 run, kept in rank order for the report.
struct RankingEntry {
    rank: usize,
    duration_s: u64,
    view: u64,
    finding: ActiveFinding,
}

/// The membership delta for one video. `added` / `removed` carry the folder
/// names so the tool result is readable without another lookup.
#[derive(Clone, Debug, Default)]
struct FavoriteChange {
    added: Vec<FavFolderState>,
    removed: Vec<FavFolderState>,
}

fn favorite_folders(session: &Session) -> Result<Vec<FavFolderState>> {
    runtime().block_on(session.fav_folders_all(0))
}

fn favorite_folder_json(folder: &FavFolderState) -> serde_json::Value {
    serde_json::json!({
        "folder_id": folder.id,
        "name": folder.name,
        "count": folder.count,
        "is_default": folder.is_default(),
    })
}

/// Resolve one folder selector: a numeric media_id, a numeric string, or the
/// exact (case-insensitive) folder name. Ambiguous names are rejected instead
/// of silently picking the first folder.
fn resolve_favorite_folder(
    folders: &[FavFolderState],
    selector: &serde_json::Value,
) -> Result<FavFolderState> {
    let text = selector
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let numeric = selector
        .as_i64()
        .or_else(|| text.and_then(|value| value.parse::<i64>().ok()))
        .filter(|id| *id > 0);
    if let Some(id) = numeric {
        if let Some(folder) = folders.iter().find(|folder| folder.id == id) {
            return Ok(folder.clone());
        }
    }
    let Some(name) = text else {
        bail!("收藏夹必须是 folder_id 或名称");
    };
    let matches: Vec<_> = folders
        .iter()
        .filter(|folder| folder.name.trim().eq_ignore_ascii_case(name))
        .cloned()
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => {
            let available = folders
                .iter()
                .take(12)
                .map(|folder| format!("{}（{}）", folder.name, folder.id))
                .collect::<Vec<_>>()
                .join("、");
            bail!("找不到收藏夹「{name}」；现有：{available}")
        }
        _ => bail!("收藏夹名称「{name}」不唯一，请改用 folder_id"),
    }
}

/// Resolve an array of selectors (a single selector is accepted too) and
/// dedupe by media_id. Missing selectors use the default folder only when
/// `default_when_missing` is set.
fn favorite_targets(
    folders: &[FavFolderState],
    value: Option<&serde_json::Value>,
    default_when_missing: bool,
) -> Result<Vec<FavFolderState>> {
    let Some(value) = value else {
        if !default_when_missing {
            return Ok(Vec::new());
        }
        let fallback = folders
            .iter()
            .find(|folder| folder.is_default())
            .or_else(|| folders.first())
            .cloned()
            .ok_or_else(|| anyhow!("账号没有可用的收藏夹"))?;
        return Ok(vec![fallback]);
    };
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    let items: Vec<&serde_json::Value> = match value {
        serde_json::Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in items {
        let folder = resolve_favorite_folder(folders, item)?;
        if seen.insert(folder.id) {
            selected.push(folder);
        }
    }
    Ok(selected)
}

fn favorite_aid(session: &Session, state: &AgentRunState, bvid: &str) -> Result<i64> {
    if let Some(opened) = state.opened.as_ref() {
        if opened.bvid == bvid {
            return Ok(opened.aid);
        }
    }
    Ok(runtime().block_on(session.fish_meta(bvid))?.aid)
}

/// Find a video in the given favourite folders when the detail endpoint no
/// longer knows it. Deleted entries answer 62002, but the folder list still
/// carries their aid, which is enough for a direct list delete. Returns the
/// aid and every folder that currently lists the video.
fn favorite_aid_in_folders(
    session: &Session,
    folders: &[FavFolderState],
    bvid: &str,
) -> Result<Option<(i64, Vec<FavFolderState>)>> {
    let wanted = bvid.trim();
    if wanted.is_empty() {
        return Ok(None);
    }
    let mut aid = 0i64;
    let mut hits = Vec::new();
    for folder in folders {
        if folder.count == 0 {
            continue;
        }
        let pages = ((folder.count as u64 + 19) / 20).clamp(1, 200) as u32;
        for page in 1..=pages {
            let (items, has_more) = runtime().block_on(session.fav_items(folder.id, page))?;
            if items.is_empty() {
                break;
            }
            if let Some(item) = items
                .iter()
                .find(|item| item.aid > 0 && item.bvid.eq_ignore_ascii_case(wanted))
            {
                if aid == 0 {
                    aid = item.aid as i64;
                }
                if item.aid as i64 == aid {
                    hits.push(folder.clone());
                }
                break;
            }
            if !has_more {
                break;
            }
        }
    }
    Ok((aid > 0).then_some((aid, hits)))
}

/// Resolve the aid for one favourite change and apply it. A deleted video has
/// no detail record, so a pure removal falls back to the folder list and
/// deletes the resource directly instead of giving up on 62002.
fn resolve_favorite_change(
    session: &Session,
    state: &AgentRunState,
    bvid: &str,
    folders: &[FavFolderState],
    target: &[FavFolderState],
    mode: &str,
) -> Result<(i64, FavoriteChange)> {
    match favorite_aid(session, state, bvid) {
        Ok(aid) => Ok((aid, apply_favorite_change(session, aid, target, mode)?)),
        Err(detail_error) => {
            let scan: &[FavFolderState] = if mode == "remove" && !target.is_empty() {
                target
            } else {
                folders
            };
            let Some((aid, hits)) = favorite_aid_in_folders(session, scan, bvid)? else {
                return Err(detail_error);
            };
            if mode == "add" || (mode == "set" && !target.is_empty()) {
                bail!("视频 {bvid} 已失效，只能取消收藏");
            }
            let mut removed = Vec::new();
            for folder in hits {
                runtime().block_on(session.fav_batch_delete(folder.id, &[aid]))?;
                removed.push(folder);
            }
            Ok((aid, FavoriteChange {
                added: Vec::new(),
                removed,
            }))
        }
    }
}

/// Apply one exact/add/remove membership change. `set` is a true overwrite:
/// the target folders become the video's complete favourite membership.
fn apply_favorite_change(
    session: &Session,
    aid: i64,
    target: &[FavFolderState],
    mode: &str,
) -> Result<FavoriteChange> {
    if aid <= 0 {
        bail!("收藏需要有效的 aid");
    }
    let current_states = runtime().block_on(session.fav_folders_all(aid))?;
    let current: Vec<FavFolderState> = current_states
        .iter()
        .filter(|folder| folder.member == Some(true))
        .cloned()
        .collect();
    // If the picker did not report membership for every folder, confirm the
    // total from fav_state before deleting anything. A mismatch means we could
    // leave an unknown folder behind, so the overwrite is refused.
    if current_states.iter().any(|folder| folder.member.is_none()) {
        let (_, count) = runtime().block_on(session.fav_state(aid))?;
        if count.max(0) as usize != current.len() {
            bail!("无法确认该视频当前所在的收藏夹，未做覆盖修改；请稍后重试");
        }
    }
    let current_ids: HashSet<i64> = current.iter().map(|folder| folder.id).collect();
    let target_ids: HashSet<i64> = target.iter().map(|folder| folder.id).collect();
    let (added, removed) = match mode {
        "add" => (
            target
                .iter()
                .filter(|folder| !current_ids.contains(&folder.id))
                .cloned()
                .collect::<Vec<_>>(),
            Vec::new(),
        ),
        "remove" => {
            let removed = if target.is_empty() {
                current.clone()
            } else {
                current
                    .iter()
                    .filter(|folder| target_ids.contains(&folder.id))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            (Vec::new(), removed)
        }
        "set" => (
            target
                .iter()
                .filter(|folder| !current_ids.contains(&folder.id))
                .cloned()
                .collect::<Vec<_>>(),
            current
                .iter()
                .filter(|folder| !target_ids.contains(&folder.id))
                .cloned()
                .collect::<Vec<_>>(),
        ),
        other => bail!("不支持的收藏操作：{other}"),
    };
    let add_ids: Vec<i64> = added.iter().map(|folder| folder.id).collect();
    let del_ids: Vec<i64> = removed.iter().map(|folder| folder.id).collect();
    if !add_ids.is_empty() || !del_ids.is_empty() {
        runtime().block_on(session.fav_deal(aid, &add_ids, &del_ids))?;
    }
    Ok(FavoriteChange { added, removed })
}



/// One live step row (metadata / subtitle / outline / comments / ASR / frames).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FishStepView {
    pub id: String,
    pub label: String,
    /// `running` | `ok` | `skipped` | `failed`.
    pub state: String,
    /// Ok detail or skip/failure reason.
    pub detail: String,
    pub ms: u64,
    pub bytes: u64,
    pub tokens: u64,
}

/// The live watch-plan of the video the fish is working on. The UI shows this
/// as a checklist with cost and coverage, so "current video" is not the only
/// signal the owner gets.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FishProgressView {
    pub bvid: String,
    pub title: String,
    /// 1-based position of the running/finished step.
    pub index: usize,
    pub total: usize,
    /// `running` | `done` | `cancelled` | `error`.
    pub state: String,
    /// One line for the running step (`ASR 3/8 段`) or the final summary.
    pub note: String,
    pub steps: Vec<FishStepView>,
    /// Index into `steps` while one step is in flight.
    pub current: Option<usize>,
    pub coverage: f64,
    pub cost_ms: u64,
    pub cost_bytes: u64,
    pub cost_tokens: u64,
}

/// One queue row that stopped with an error. The overview shows these verbatim
/// so the owner can act (retry / clear) without opening `fish.db`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct QueueError {
    pub bvid: String,
    pub title: String,
    pub attempts: i64,
    pub last_error: String,
    pub updated_at: i64,
}

/// One stored verdict, flattened with the video it belongs to.
#[derive(Clone, Debug, Default, Serialize)]
pub struct VerdictView {
    pub bvid: String,
    pub title: String,
    pub up_name: String,
    pub cover: String,
    pub score: f64,
    pub verdict: String,
    pub one_line: String,
    pub reasons: Vec<String>,
    pub tags: Vec<String>,
    pub quote: String,
    /// Unix seconds.
    pub at: i64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// 看片证据：channels / coverage / cost / per-step detail.
    pub evidence: Evidence,
}

/// One rating dimension for a single-video report (知识性 / 乐趣 / 信息密度 …).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveDimension {
    pub name: String,
    pub score: f64,
}

/// One "why this matters / watch this part" point inside an active finding.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveHighlight {
    pub at: String,
    pub title: String,
    pub kind: String,
    pub why: String,
    /// 分段报告里这一段的核心内容；旧的“重点”卡片留空。
    pub summary: String,
    /// 分段报告里这一段的 0-10 分；旧的“重点”卡片为 0。
    pub score: f64,
}

/// One active-mode discovery card. These are written by the background patrol
/// loop and read by the standalone Agent window.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveFinding {
    pub id: i64,
    pub bvid: String,
    pub title: String,
    pub up_name: String,
    pub cover: String,
    pub score: f64,
    pub verdict: String,
    pub one_line: String,
    pub why_you: String,
    /// Per-dimension scores from the single-video prompts. The patrol/ranking
    /// prompts leave this empty and keep their single score.
    pub dimensions: Vec<ActiveDimension>,
    pub highlights: Vec<ActiveHighlight>,
    pub best_segment: String,
    pub time_cost_min: u32,
    pub risks: Vec<String>,
    pub tags: Vec<String>,
    pub confidence: f64,
    pub created_at: i64,
    /// `new` | `saved` | `ignored`.
    pub status: String,
}

/// One persisted 主动 analysis run in the history list.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ActiveRunSummary {
    pub id: i64,
    /// `fast` | `agent`.
    pub mode: String,
    pub bvid: String,
    pub title: String,
    pub up_name: String,
    pub cover: String,
    pub score: f64,
    pub verdict: String,
    pub one_line: String,
    /// `done` | `empty` | `error`.
    pub state: String,
    pub created_at: i64,
}

/// Aggregate view of the last `days` days (`0` = everything).
///
/// The Slint app reads [`FishEngine::dashboard`] instead; `o11a1-core` exposes
/// this flat window so a native page can show one range without the 3-window
/// board.
#[derive(Clone, Debug, Serialize)]
#[allow(dead_code)] // used by `o11a1-core`; the legacy app uses `dashboard`
pub struct FishStats {
    pub watched: u32,
    pub recommend: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub top_tags: Vec<(String, u32)>,
    /// Bucket `i` counts verdicts whose score rounds to `i` (`0..=10`).
    pub score_histogram: [u32; 11],
}

/// The four numbers one window shows: how many videos were judged, how they
/// split, and what they cost. `Default` is the all-zero window, which is what
/// a fresh install renders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FishCounts {
    pub watched: u32,
    pub recommend: u32,
    pub skip: u32,
    pub maybe: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl FishCounts {
    /// Total tokens spent (in + out), the number the header prints as `1.2k tok`.
    pub fn tokens(&self) -> u64 {
        self.tokens_in.saturating_add(self.tokens_out)
    }
}

/// Everything the 鱼缸 header shows: **today** (local midnight → now) is the
/// number the owner acts on; 7 and 30 days are the small print beside it.
///
/// Windows are local *calendar* days, not rolling 24h blocks: "今日 3 条" has to
/// mean the same thing as the 今天 section of the history, otherwise the two
/// disagree for a few hours around midnight.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FishDashboard {
    pub today: FishCounts,
    pub week: FishCounts,
    pub month: FishCounts,
    pub top_tags: Vec<(String, u32)>,
    pub score_histogram: [u32; 11],
}

/// One day's worth of history, newest verdict first.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FishDayGroup {
    /// Local day number (days since the Unix epoch in local time).
    pub day: i64,
    /// `今天 · 3 条` / `昨天 · 5 条` / `10-24 周六 · 2 条`.
    pub label: String,
    pub rows: Vec<VerdictView>,
}

impl FishDayGroup {
    pub fn count(&self) -> usize {
        self.rows.len()
    }
}

/// What a 清空 left behind, printed by the UI and logged as
/// `fish clear queue=… verdicts_kept=…`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ClearReport {
    /// Queue rows deleted (pending / running / error).
    pub cleared: usize,
    /// Verdict rows still in the database: history is never touched.
    pub verdicts_kept: usize,
}

impl Default for FishStats {
    fn default() -> Self {
        FishStats {
            watched: 0,
            recommend: 0,
            tokens_in: 0,
            tokens_out: 0,
            top_tags: Vec::new(),
            score_histogram: [0; 11],
        }
    }
}

/// Callback invoked after every state change, for a UI that does not poll.
pub type SnapshotHook = Arc<dyn Fn(FishSnapshot) + Send + Sync>;

/// Push-style per-step callback (metadata / subtitle / outline / comments /
/// ASR / frames). Fired on the engine worker thread; the snapshot's `progress`
/// field carries the same data for polling UIs.
pub type StepHook = Arc<dyn Fn(FishProgressView) + Send + Sync>;

// ---------------------------------------------------------------------------
// Engine internals
// ---------------------------------------------------------------------------

/// How the worker gets its signals. `Stub` is the offline mode used by the
/// mock-server test; production always uses `Live`.
#[derive(Clone)]
enum Signals {
    Live(Arc<Session>),
    #[cfg(test)]
    Stub,
}

/// Everything the worker reads from `settings.json`, snapshotted per run so a
/// mid-run settings edit never half-applies.
#[derive(Clone, Debug)]
struct EngineConfig {
    key: String,
    model: String,
    instruction: String,
    budget_videos: u32,
    interval_ms: u64,
    /// Keep the worker alive when the queue empties; the page's auto-filler
    /// feeds it the next random unwatched video.
    autofill: bool,
    endpoint: String,
    /// 看片力度 + ASR/视觉参数，passed to `fishwatch` unchanged.
    watch: WatchConfig,
}

impl EngineConfig {
    fn from_settings(settings: &Settings) -> Self {
        let model = settings::normalise_fish_model(&settings.fish_model);
        let key = settings.deepseek_key.trim().to_string();
        let endpoint = OPENCODE_GO_URL.to_string();
        EngineConfig {
            key: key.clone(),
            model: model.clone(),
            instruction: settings::normalise_fish_instruction(&settings.fish_instruction),
            budget_videos: settings::normalise_fish_budget(settings.fish_budget_videos),
            interval_ms: settings::normalise_fish_interval(settings.fish_interval_ms),
            autofill: settings.fish_autofill,
            endpoint: endpoint.clone(),
            watch: watch_config_from_settings(settings, &key, &model, &endpoint),
        }
    }

    /// The per-run config with the current online state. The step selection was
    /// snapshotted in [`EngineConfig::from_settings`], so a mid-run settings
    /// edit only applies to the next video.
    fn watch_config(&self, online: bool) -> WatchConfig {
        let mut watch = self.watch.clone();
        watch.online = online;
        watch.deepseek = DeepseekOptions {
            key: self.key.clone(),
            model: self.model.clone(),
            endpoint: self.endpoint.clone(),
        };
        watch
    }
}

/// Expand the owner's tier/switches into a watch config. `fish_tier < 5` is a
/// preset: its six stored switches are ignored, so a hand-edited file can never
/// hold a tier that disagrees with its switches. The 自定义 tier uses them, and
/// an all-off selection is repaired to T1 (a run with no steps has no evidence).
fn watch_config_from_settings(
    settings: &Settings,
    key: &str,
    model: &str,
    endpoint: &str,
) -> WatchConfig {
    let tier = settings::normalise_fish_tier(settings.fish_tier);
    let mut selection = if tier < settings::FISH_TIER_CUSTOM {
        StepSelection::for_tier(tier)
    } else {
        StepSelection {
            meta: settings.fish_step_meta,
            subtitle: settings.fish_step_subtitle,
            outline: settings.fish_step_outline,
            comments: settings.fish_step_comments,
            asr: settings.fish_step_asr,
            frames: settings.fish_step_frames,
        }
    };
    if selection.is_empty() {
        selection = StepSelection::for_tier(1);
    }
    let model_dir = if settings.fish_asr_model_dir.trim().is_empty() {
        crate::paths::root().join("models/whisper")
    } else {
        PathBuf::from(settings.fish_asr_model_dir.trim())
    };
    WatchConfig {
        selection,
        online: false,
        asr: AsrOptions {
            enabled: settings.fish_asr_enabled,
            engine: settings::normalise_fish_asr_engine(&settings.fish_asr_engine),
            device: settings::normalise_fish_asr_device(&settings.fish_asr_device),
            model: settings::normalise_fish_asr_model(&settings.fish_asr_model),
            threads: settings::normalise_fish_asr_threads(settings.fish_asr_threads),
        },
        vision: VisionOptions {
            detail: settings::normalise_fish_vision_detail(&settings.fish_vision_detail),
            interval_s: settings::normalise_fish_frame_interval(settings.fish_frame_interval_s)
                as u64,
            ..VisionOptions::default()
        },
        deepseek: DeepseekOptions {
            key: key.to_string(),
            model: model.to_string(),
            endpoint: endpoint.to_string(),
        },
        model_dir,
        audio_dir: crate::paths::root().join("cache/fishaudio"),
        work_dir: std::env::temp_dir().join("o11a1-fishwatch"),
        ffmpeg: {
            let candidate = crate::paths::ffmpeg_dir().join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            });
            if candidate.is_file() {
                candidate.to_string_lossy().into_owned()
            } else {
                "ffmpeg".to_string()
            }
        },
    }
}

/// The watch config for the UI thread (settings panel / model status), without
/// opening a session. Kept beside the engine's own expansion so both agree.
pub fn watch_config(prefs: &Settings) -> WatchConfig {
    let model = settings::normalise_fish_model(&prefs.fish_model);
    watch_config_from_settings(prefs, prefs.deepseek_key.trim(), &model, OPENCODE_GO_URL)
}

/// Everything the knowledge extractor reads for one poster feedback. The
/// engine passes the already-rendered poster text and the explicit verdict so
/// the model can separate user preferences from content facts.
#[derive(Clone, Debug, Default)]
pub struct KnowledgeExtractionInput {
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub content_type: String,
    pub content: String,
    /// Takeaways / recipe / game steps / appreciation, already flattened by
    /// the caller. Keeps the extractor focused on the usable result.
    pub key_results: String,
    pub verdict: String,
    pub rating: u8,
    pub likes: Vec<String>,
    pub dislikes: Vec<String>,
    pub comment: String,
}

/// One fact extracted for 知识库. `title` is the card heading, `fact` the
/// standalone statement, `note` the evidence / explanation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KnowledgeFact {
    pub title: String,
    pub fact: String,
    pub note: String,
}

/// One manual tool invocation, as the 养鱼 工具台 renders it.
#[derive(Clone, Debug, Serialize)]
pub struct ToolRunView {
    pub id: String,
    pub label: String,
    /// `ok` | `skipped` | `failed`.
    pub state: String,
    pub reason: String,
    pub detail: String,
    /// Material excerpt the step actually produced (subtitle text, comments,
    /// outline, frame observations, …). Empty when the step produced none.
    pub preview: String,
    pub ms: u64,
    pub bytes: u64,
    pub tokens: u64,
    pub bvid: String,
    pub cid: u64,
}

/// Run exactly one watch step for a video, outside the queue. This is the
/// backend of the 工具台: it uses the same `make_step` factory and the same
/// `WatchRun` executor, so a manual result is byte-for-byte what the agent
/// would see.
pub async fn run_tool(
    session: Arc<Session>,
    mut config: WatchConfig,
    id: &str,
    bvid: &str,
    cid: u64,
) -> Result<ToolRunView> {
    let step = StepId::from_str(id).ok_or_else(|| anyhow!("未知工具：{id}"))?;
    let bvid = bvid.trim();
    if bvid.is_empty() {
        bail!("缺少 bvid");
    }
    let info = session
        .fish_meta(bvid)
        .await
        .with_context(|| format!("读取视频信息失败：{bvid}"))?;
    let cid = if cid > 0 { cid } else { info.cid };
    if cid == 0 {
        bail!("视频没有可用的 cid");
    }
    let meta = Meta {
        bvid: bvid.to_string(),
        cid,
        aid: info.aid,
        title: info.title,
        up_mid: info.up_mid,
        up_name: info.up_name,
        duration_s: info.duration_s,
        view: info.view,
        pub_ts: info.pub_ts,
        cover: info.cover,
        tname: info.tname,
        desc: info.desc,
    };
    config.selection = StepSelection::only(step);
    config.online = true;
    let ctx = WatchCtx::new(config, meta).with_session(session);
    let run = WatchRun::new(ctx);
    let timeout = run.timeout();
    let outcome = tokio::time::timeout(timeout, run.execute())
        .await
        .map_err(|_| anyhow!("工具调用超时（{}s）", timeout.as_secs()))?;
    let record = outcome
        .evidence
        .steps
        .iter()
        .find(|row| row.id == step.as_str())
        .cloned()
        .ok_or_else(|| anyhow!("工具没有返回结果"))?;
    Ok(ToolRunView {
        id: step.as_str().to_string(),
        label: step.label().to_string(),
        state: record.state,
        reason: record.reason,
        detail: record.detail,
        preview: tool_preview(step, &outcome.gathered),
        ms: record.ms,
        bytes: record.bytes,
        tokens: record.tokens,
        bvid: bvid.to_string(),
        cid,
    })
}

/// Human-readable material excerpt for the tool tester. Deliberately bounded:
/// the panel shows a sample, not a 90-minute transcript.
fn tool_preview(id: StepId, gathered: &Gathered) -> String {
    let text = match id {
        StepId::Meta => format!(
            "{} · {} · {} · {} 播放 · {}\n{}",
            gathered.meta.title,
            gathered.meta.up_name,
            mmss(gathered.meta.duration_s),
            gathered.meta.view,
            if gathered.meta.tname.is_empty() {
                "未知分区"
            } else {
                &gathered.meta.tname
            },
            clip(&gathered.meta.desc, 900)
        ),
        StepId::Subtitle | StepId::Asr => {
            let source = if gathered.transcript_source.trim().is_empty() {
                "未知来源"
            } else {
                gathered.transcript_source.as_str()
            };
            format!(
                "来源：{source} · {} 字 · {} 段\n{}",
                gathered.transcript.chars().count(),
                gathered.transcript_segments.len(),
                clip(&gathered.transcript, 1800)
            )
        }
        StepId::Outline => {
            let mut out = String::new();
            for section in gathered.outline.iter().take(12) {
                out.push_str(&format!("{} {}\n", mmss(section.timestamp), section.title));
                for point in section.points.iter().take(3) {
                    out.push_str(&format!("  · {}\n", point.content));
                }
            }
            out
        }
        StepId::Comments => {
            let mut out = String::new();
            for comment in gathered.comments.iter().take(10) {
                out.push_str(&format!("{} 赞 · {}\n", comment.like, comment.text));
            }
            for peak in gathered.danmaku.iter().take(3) {
                out.push_str(&format!(
                    "弹幕 {} · {} 条 · {}\n",
                    mmss(peak.minute as u64 * 60),
                    peak.count,
                    peak.sample
                ));
            }
            out
        }
        StepId::Frames => gathered
            .frames
            .as_ref()
            .map(|frames| {
                format!(
                    "{} 帧 / 每 {}s · 图片 {} 字节 · {} tok\n{}",
                    frames.frames,
                    frames.interval_s,
                    frames.image_bytes,
                    frames.tokens,
                    clip(&frames.observations, 1800)
                )
            })
            .unwrap_or_default(),
    };
    if text.trim().is_empty() {
        "（本次没有拿到材料）".to_string()
    } else {
        text
    }
}

/// One queue row the worker picked up.
#[derive(Clone, Debug)]
struct Job {
    bvid: String,
    title: String,
    attempts: i64,
}

/// Single-step debug gate. The worker parks here at the top of every model
/// turn; the UI releases one permit per click. A permit left over from Start
/// lets the first turn run immediately.
#[derive(Debug, Default)]
struct StepGate {
    waiting: bool,
    permit: bool,
}

/// The text material of one video, gathered once and then used for the prompt,
/// the `signals` row and the verdict.
#[derive(Clone, Debug, Default)]
struct Materials {
    bvid: String,
    cid: u64,
    aid: i64,
    title: String,
    up_mid: u64,
    up_name: String,
    duration_s: u64,
    view: u64,
    pub_ts: i64,
    cover: String,
    tname: String,
    desc: String,
    summary: String,
    outline: Vec<crate::bilibili::OutlineSection>,
    transcript: String,
    /// `official` (Bilibili's AI transcript) or `none`.
    transcript_source: String,
    comments: Vec<StoredComment>,
    danmaku: Vec<Peak>,
    conclusion_code: i32,
    /// Sampled-frame observations from DeepSeek vision (phase 3). Empty when
    /// the frames step did not run.
    frame_observations: String,
    /// Blind-spot sentence from `fishwatch::coverage`.
    coverage_note: String,
}

/// One top comment kept as material.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredComment {
    like: u64,
    text: String,
}

/// One busy danmaku minute.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Peak {
    minute: u32,
    count: u32,
    sample: String,
}

/// A parsed model answer (before it is written to the database).
#[derive(Clone, Debug, Default)]
struct ParsedVerdict {
    score: f64,
    verdict: String,
    one_line: String,
    reasons: Vec<String>,
    tags: Vec<String>,
    quote: String,
}

/// Raw DeepSeek answer plus the usage numbers it reported.
struct Asked {
    content: String,
    /// The model's reasoning text, when the endpoint returns it. Kept for the
    /// 主动 page's thinking row; the chat endpoint already returns this.
    reasoning: String,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    cost_cny: f64,
    /// The raw response body (pretty printed when it is valid JSON).
    response: String,
}

/// One assistant turn from the tool-calling endpoint.
struct AgentAsk {
    content: String,
    reasoning: String,
    tool_calls: Vec<AgentToolCall>,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    cost_cny: f64,
    /// Pretty raw response for the transcript.
    response: String,
}

#[derive(Clone, Debug)]
struct AgentToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// One watched segment, kept for the verdict's evidence.
struct AgentClipRecord {
    start_s: u64,
    end_s: u64,
    subtitles: usize,
    danmaku: usize,
    frames: usize,
    sheets: usize,
    subtitle_text: String,
    danmaku_sample: String,
}

/// Mutable state of one agent video. Reset for every rate_video.
struct AgentRunState {
    opened: Option<OpenedVideo>,
    movie: Option<MovieSource>,
    work_dir: PathBuf,
    clip_count: usize,
    clips: Vec<AgentClipRecord>,
    network_bytes: u64,
    system_prompt: String,
    user_prompt: String,
    total_in: u64,
    total_out: u64,
    rate: Option<ParsedVerdict>,
    no_candidates: bool,
    /// True for a conversational turn; avoids mutating the old queue table.
    chat: bool,
}

/// One conversational Agent session. The API messages and the tool state are
/// kept across user turns, so "open that video" then "watch the first minute"
/// works without repeating the context.
struct ChatSession {
    /// Stable id of this conversation in the `chats` table.
    id: String,
    /// First user line, shown in the standalone Agent conversation list.
    title: String,
    messages: Vec<serde_json::Value>,
    tools: AgentRunState,
    work_dir: PathBuf,
    /// Stable OpenCode Go routing id for every turn of this conversation.
    session: String,
    /// Cumulative usage for this conversation. The live AgentView carries the
    /// same numbers, but these survive save/restore and feed the chat list.
    tokens_cached: u64,
    cost_cny: f64,
    /// Sum of model request durations, excluding idle time between messages.
    model_ms: u64,
}

/// One persisted conversation. The API messages and the visible transcript
/// travel together so switching back restores both what the model remembers
/// and what the owner sees.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct SavedChat {
    id: String,
    title: String,
    agent: AgentView,
    messages: Vec<serde_json::Value>,
    opened: Option<OpenedVideo>,
    work_dir: String,
    session: String,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    cost_cny: f64,
    model_ms: u64,
    /// Contact-sheet key -> file path, so a restored transcript can still load
    /// the images its tool rows reference.
    images: HashMap<String, String>,
}

#[derive(Serialize)]
struct ChatMeta {
    id: String,
    title: String,
    created_at: i64,
    updated_at: i64,
    message_count: i64,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    cost_cny: f64,
    model_ms: u64,
}

/// The native player window the Agent is currently watching with the owner.
/// `watch_tick` keeps the playhead fresh; tools read this to resolve the
/// window id and video without asking the model to invent either.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WatchBinding {
    pub player_id: String,
    pub bvid: String,
    pub title: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub paused: bool,
    pub updated_at: i64,
}

/// One scheduled moment in the watch timeline. The UI fires cues against the
/// live playhead; the engine only stores them so tools and the window agree.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WatchCue {
    pub id: String,
    pub player_id: String,
    pub at_s: f64,
    pub kind: String,
    pub text: String,
    pub start_s: f64,
    pub end_s: f64,
    pub confidence: f64,
    pub status: String,
    pub created_at: i64,
}

/// What one tool call produced for the transcript and the model.
struct AgentToolOutcome {
    /// JSON/text handed back in the `tool` message.
    content: String,
    /// Pretty JSON shown in the expanded transcript row.
    output: String,
    summary: String,
    images: Vec<AgentImageView>,
    bytes: u64,
    /// Set by rate_video.
    rate: Option<ParsedVerdict>,
}

/// Read-only tools share the same transcript shape: a pretty JSON payload and
/// one compact summary line.
fn plain_tool_outcome(output: serde_json::Value, summary: impl Into<String>) -> AgentToolOutcome {
    let text = pretty_json(&output);
    AgentToolOutcome {
        content: text.clone(),
        output: text,
        summary: summary.into(),
        images: Vec::new(),
        bytes: 0,
        rate: None,
    }
}

/// Only observation tools are retried. Never retry a write action: a timeout
/// after the server accepted a DM/like/favourite would duplicate it.
fn tool_retryable(name: &str) -> bool {
    matches!(
        name,
        "list_videos"
            | "open_video"
            | "subtitles"
            | "danmaku"
            | "comments"
            | "watch_clip"
            | "search_videos"
            | "search_users"
            | "browse"
            | "up_info"
            | "up_videos"
            | "related_videos"
            | "search_in_video"
            | "video_peaks"
            | "history"
            | "favorites"
            | "favorites_audit"
            | "dynamic"
            | "messages"
            | "dm_sessions"
            | "dm_thread"
            | "player_now"
            | "my_followings"
            | "web_search"
    )
}

/// Retry transient model failures (network, timeout, 429 and 5xx) but do not
/// hammer a malformed request or an unauthorized key.
fn model_error_retryable(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    if text.contains("http 400")
        || text.contains("http 401")
        || text.contains("http 403")
        || text.contains("http 404")
    {
        return false;
    }
    if text.contains("解析失败") || text.contains("密钥") || text.contains("api key") {
        return false;
    }
    true
}

/// The 养鱼 engine. Build it once via [`FishEngine::open`] and share the `Arc`.
pub struct FishEngine {
    db: Mutex<Connection>,
    path: PathBuf,
    config: Mutex<EngineConfig>,
    state: Mutex<FishState>,
    current: Mutex<Option<(String, String)>>,
    /// Live step checklist for the current/most-recent video.
    progress: Mutex<Option<FishProgressView>>,
    /// The same run as the Agent chat transcript (tool / thinking / reply).
    agent: Mutex<Option<AgentView>>,
    /// Contact sheets referenced by the current transcript. Files stay on disk
    /// and the UI loads them by key, so the one-second snapshot poll never
    /// carries megabytes of base64.
    agent_images: Mutex<HashMap<String, PathBuf>>,
    agent_image_seq: AtomicU64,
    /// Work directory of the transcript currently on screen. Kept until the
    /// next video starts so its contact sheets stay loadable.
    agent_work_dir: Mutex<Option<PathBuf>>,
    /// Conversational Agent state (API messages + the open video/clips).
    chat: Mutex<Option<ChatSession>>,
    /// Native player window the standalone Agent is currently watching with.
    watch: Mutex<Option<WatchBinding>>,
    /// Cue sheet for that window. The renderer schedules these against the
    /// live playhead; no model thread sleeps waiting for a timestamp.
    watch_cues: Mutex<Vec<WatchCue>>,
    watch_cue_seq: AtomicU64,
    /// True while one `fish-chat` turn is talking to DeepSeek or running tools.
    chat_busy: AtomicBool,
    /// Active patrol loop state (independent from the chat and the legacy fish
    /// worker).
    active_running: AtomicBool,
    active_cancel: Arc<AtomicBool>,
    active_note: Mutex<String>,
    active_current: Mutex<Option<(String, String)>>,
    /// `fast` (one fixed prompt + one model call) or `agent` (tool loop).
    active_mode: Mutex<String>,
    active_found: AtomicU64,
    active_skipped: AtomicU64,
    /// Chat-style transcript for the current patrol video.
    active_trace: Mutex<Option<AgentView>>,
    /// Token / cost totals for the current patrol run.
    active_usage: Mutex<ActiveUsage>,
    /// Markdown report of the current or most recent 热门分析 run.
    active_report: Mutex<Option<String>>,
    /// Last time `progress` was pushed to the snapshot hook (throttle).
    last_progress_publish: Mutex<Option<Instant>>,
    signals: Mutex<Option<Signals>>,
    hook: Mutex<Option<SnapshotHook>>,
    step_hook: Mutex<Option<StepHook>>,
    conclusion_gate: Arc<ConclusionGate>,
    paused: AtomicBool,
    /// Set by [`FishEngine::pause`]: finish the current video, take no new one.
    /// [`FishEngine::pause_now`] additionally sets `cancel_current`.
    stop_requested: AtomicBool,
    /// Cooperative cancellation for the current run (ASR child, vision batch,
    /// DeepSeek request, between watch steps). Shared with `WatchCtx`.
    cancel_current: Arc<AtomicBool>,
    /// Desired worker generation. Bumped by `start`/`stop`; a worker whose
    /// captured generation is older exits without writing anything.
    generation: AtomicU64,
    /// Generation of the live worker (`0` when none).
    worker_generation: AtomicU64,
    /// A `start` arrived while the previous generation was still winding down.
    restart: AtomicBool,
    /// True while a worker thread exists (guards `start` against a second one).
    worker: AtomicBool,
    /// Single-step debug mode for the agent loop.
    debug_steps: AtomicBool,
    step_gate: Mutex<StepGate>,
    step_cv: Condvar,
    /// Whether [`FishEngine::set_instruction`] writes `settings.json`. Tests
    /// must never touch the user's file.
    persist: AtomicBool,
    self_ref: Mutex<Weak<FishEngine>>,
    http: reqwest::Client,
}

// ---------------------------------------------------------------------------
// Opening / schema
// ---------------------------------------------------------------------------

impl FishEngine {
    /// Open (or create) `fish.db` beside `settings.json`.
    ///
    /// `BILI_FISH_DB` overrides the path; the QA capture hooks point it at a
    /// scratch database so an injected fixture never lands in the owner's
    /// `fish.db`.
    pub fn open() -> Result<Arc<Self>> {
        let path = std::env::var_os("BILI_FISH_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::root().join(DB_FILE));
        Self::open_at(&path)
    }

    /// Open a database at an explicit path (tests, and a future custom location).
    pub fn open_at(path: &Path) -> Result<Arc<Self>> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("创建养鱼数据目录失败：{}", dir.display()))?;
            }
        }
        let db = open_db(path)?;
        // A row left in `running` belongs to a previous process that died (crash,
        // kill, power loss). Nothing will ever finish it, and `pop_next` skips
        // it, so the queue would silently lose that video forever. Put it back.
        let requeued = db
            .execute(
                "UPDATE queue SET state = 'pending' WHERE state = 'running'",
                [],
            )
            .unwrap_or(0);
        if requeued > 0 {
            crate::debug_log(&format!("fish requeued running rows={requeued}"));
        }
        let settings = settings::load();
        let state = if settings.deepseek_key.trim().is_empty() {
            FishState::NeedsKey
        } else {
            FishState::Idle
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .context("创建 DeepSeek HTTP 客户端失败")?;
        let engine = Arc::new(FishEngine {
            db: Mutex::new(db),
            path: path.to_path_buf(),
            config: Mutex::new(EngineConfig::from_settings(&settings)),
            state: Mutex::new(state),
            current: Mutex::new(None),
            progress: Mutex::new(None),
            agent: Mutex::new(None),
            agent_images: Mutex::new(HashMap::new()),
            agent_image_seq: AtomicU64::new(1),
            agent_work_dir: Mutex::new(None),
            chat: Mutex::new(None),
            watch: Mutex::new(None),
            watch_cues: Mutex::new(Vec::new()),
            watch_cue_seq: AtomicU64::new(1),
            chat_busy: AtomicBool::new(false),
            active_running: AtomicBool::new(false),
            active_cancel: Arc::new(AtomicBool::new(false)),
            active_note: Mutex::new(String::new()),
            active_current: Mutex::new(None),
            active_mode: Mutex::new("fast".to_string()),
            active_found: AtomicU64::new(0),
            active_skipped: AtomicU64::new(0),
            active_trace: Mutex::new(None),
            active_usage: Mutex::new(ActiveUsage::default()),
            active_report: Mutex::new(None),
            last_progress_publish: Mutex::new(None),
            signals: Mutex::new(None),
            hook: Mutex::new(None),
            step_hook: Mutex::new(None),
            conclusion_gate: Arc::new(ConclusionGate::default()),
            paused: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            cancel_current: Arc::new(AtomicBool::new(false)),
            generation: AtomicU64::new(0),
            worker_generation: AtomicU64::new(0),
            restart: AtomicBool::new(false),
            worker: AtomicBool::new(false),
            debug_steps: AtomicBool::new(false),
            step_gate: Mutex::new(StepGate::default()),
            step_cv: Condvar::new(),
            persist: AtomicBool::new(true),
            self_ref: Mutex::new(Weak::new()),
            http,
        });
        if let Ok(mut slot) = engine.self_ref.lock() {
            *slot = Arc::downgrade(&engine);
        }
        Ok(engine)
    }

    /// Where this engine stores its data.
    pub fn db_path(&self) -> &Path {
        &self.path
    }

    /// Read one contact sheet back to the renderer. The transcript keeps only
    /// the key; images never ride the snapshot poll.
    pub fn agent_image_data_url(&self, key: &str) -> Result<String> {
        let path = self
            .agent_images
            .lock()
            .map_err(|_| anyhow!("图片索引锁被污染"))?
            .get(key)
            .cloned()
            .ok_or_else(|| anyhow!("图片已过期"))?;
        let bytes = std::fs::read(&path)
            .with_context(|| format!("读取拼图失败：{}", path.display()))?;
        if bytes.len() > 16 * 1024 * 1024 {
            bail!("拼图过大，拒绝发送");
        }
        Ok(format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ))
    }

    // -- watch companion ---------------------------------------------------

    /// Bind the standalone Agent to one native player window. Rebinding the
    /// same window/video keeps its cue sheet; a different window starts clean.
    pub fn watch_bind(
        &self,
        player_id: &str,
        bvid: &str,
        title: &str,
        duration_ms: u64,
    ) -> Result<()> {
        let player_id = player_id.trim();
        if player_id.is_empty() {
            bail!("缺少播放窗口编号");
        }
        let bvid = bvid.trim();
        let title = title.trim();
        let mut watch = self
            .watch
            .lock()
            .map_err(|_| anyhow!("一起看状态锁被污染"))?;
        let same = watch
            .as_ref()
            .map(|row| row.player_id == player_id && row.bvid == bvid)
            .unwrap_or(false);
        *watch = Some(WatchBinding {
            player_id: player_id.to_string(),
            bvid: bvid.to_string(),
            title: title.to_string(),
            position_ms: 0,
            duration_ms,
            paused: false,
            updated_at: now(),
        });
        drop(watch);
        if !same {
            if let Ok(mut cues) = self.watch_cues.lock() {
                cues.retain(|cue| cue.player_id != player_id);
            }
        }
        Ok(())
    }

    /// Merge one live playhead reading from the Agent window. Unknown windows
    /// are ignored so a late poll cannot revive a cleared binding.
    pub fn watch_tick(
        &self,
        player_id: &str,
        position_ms: u64,
        duration_ms: u64,
        paused: bool,
    ) {
        let Ok(mut watch) = self.watch.lock() else {
            return;
        };
        let Some(binding) = watch.as_mut() else {
            return;
        };
        if binding.player_id != player_id {
            return;
        }
        binding.position_ms = if duration_ms > 0 {
            position_ms.min(duration_ms)
        } else {
            position_ms
        };
        if duration_ms > 0 {
            binding.duration_ms = duration_ms;
        }
        binding.paused = paused;
        binding.updated_at = now();
    }

    pub fn watch_unbind(&self) {
        if let Ok(mut watch) = self.watch.lock() {
            *watch = None;
        }
        if let Ok(mut cues) = self.watch_cues.lock() {
            cues.clear();
        }
    }

    pub fn watch_state(&self) -> serde_json::Value {
        let binding = self
            .watch
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let cues = self
            .watch_cues
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        serde_json::json!({ "binding": binding, "cues": cues })
    }

    fn watch_binding(&self) -> Option<WatchBinding> {
        self.watch.lock().ok().and_then(|guard| guard.clone())
    }

    /// Append or replace the Agent's cue sheet for the bound window. This is
    /// called by the `cue_plan` tool, never by a sleeping model thread.
    pub fn watch_plan(
        &self,
        player_id: &str,
        cues: &serde_json::Value,
        mode: &str,
    ) -> Result<Vec<WatchCue>> {
        let binding = self
            .watch_binding()
            .ok_or_else(|| anyhow!("请先在 Agent 的一起看面板连接播放窗口"))?;
        if binding.player_id != player_id.trim() {
            bail!("cue_plan 的 player_id 与当前连接的播放窗口不一致");
        }
        let rows = cues
            .as_array()
            .ok_or_else(|| anyhow!("cue_plan 需要 cues 数组"))?;
        if rows.is_empty() {
            return Ok(self
                .watch_cues
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default());
        }
        if rows.len() > 100 {
            bail!("一次最多写入 100 条打点");
        }
        let replace = mode.eq_ignore_ascii_case("replace");
        let mut store = self
            .watch_cues
            .lock()
            .map_err(|_| anyhow!("打点状态锁被污染"))?;
        if replace {
            store.retain(|cue| cue.player_id != binding.player_id);
        }
        let duration_s = binding.duration_ms as f64 / 1000.0;
        for row in rows {
            let kind = row
                .get("kind")
                .and_then(|value| value.as_str())
                .unwrap_or("comment")
                .trim()
                .to_string();
            if !matches!(kind.as_str(), "comment" | "ask" | "skip_offer" | "highlight") {
                bail!("不支持的打点类型：{kind}");
            }
            let text = row
                .get("text")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if text.is_empty() {
                bail!("打点 {kind} 缺少 text");
            }
            let mut start_s = row
                .get("start_s")
                .and_then(|value| value.as_f64())
                .unwrap_or(0.0)
                .max(0.0);
            let end_s = row
                .get("end_s")
                .and_then(|value| value.as_f64())
                .unwrap_or(0.0)
                .max(0.0);
            let at_s = row
                .get("at_s")
                .and_then(|value| value.as_f64())
                .unwrap_or(start_s);
            if kind == "skip_offer" {
                if start_s <= 0.0 {
                    start_s = at_s;
                }
                if end_s <= start_s {
                    bail!("skip_offer 需要 end_s 大于 start_s");
                }
                if at_s <= 0.0 {
                    start_s = start_s.max(0.0);
                }
            }
            let at_s = if kind == "skip_offer" { start_s.max(0.0) } else { at_s };
            if !at_s.is_finite() || at_s < 0.0 {
                bail!("打点 at_s 无效");
            }
            let at_s = if duration_s > 0.0 {
                at_s.min(duration_s)
            } else {
                at_s
            };
            let end_s = if duration_s > 0.0 {
                end_s.min(duration_s)
            } else {
                end_s
            };
            let confidence = row
                .get("confidence")
                .and_then(|value| value.as_f64())
                .unwrap_or(0.7)
                .clamp(0.0, 1.0);
            let id = format!(
                "cue-{}",
                self.watch_cue_seq.fetch_add(1, Ordering::SeqCst)
            );
            store.push(WatchCue {
                id,
                player_id: binding.player_id.clone(),
                at_s,
                kind,
                text: clip(&text, 500),
                start_s,
                end_s,
                confidence,
                status: "pending".to_string(),
                created_at: now(),
            });
        }
        Ok(store
            .iter()
            .filter(|cue| cue.player_id == binding.player_id)
            .cloned()
            .collect())
    }

    pub fn watch_ack(&self, player_id: &str, cue_id: &str, status: &str) -> Result<()> {
        let status = status.trim();
        if !matches!(status, "fired" | "accepted" | "dismissed" | "expired") {
            bail!("无效的打点状态");
        }
        let mut cues = self
            .watch_cues
            .lock()
            .map_err(|_| anyhow!("打点状态锁被污染"))?;
        let cue = cues
            .iter_mut()
            .find(|cue| cue.id == cue_id && cue.player_id == player_id.trim())
            .ok_or_else(|| anyhow!("找不到这条打点"))?;
        cue.status = status.to_string();
        Ok(())
    }

    pub fn watch_clear(&self, player_id: &str) -> Result<()> {
        let mut cues = self
            .watch_cues
            .lock()
            .map_err(|_| anyhow!("打点状态锁被污染"))?;
        cues.retain(|cue| cue.player_id != player_id.trim());
        Ok(())
    }

    fn watch_context_text(&self) -> Option<String> {
        let binding = self.watch_binding()?;
        let total = if binding.duration_ms > 0 {
            mmss(binding.duration_ms / 1000)
        } else {
            "--:--".to_string()
        };
        Some(format!(
            "【一起看上下文】\n播放窗口: player_id={}；视频: {}《{}》；当前 {:02}:{:02} / {}；{}\n规则：预看可直接用这个 bvid 调用 subtitles / danmaku / watch_clip；所有打点必须调用 cue_plan 并带 player_id；skip_offer 只提案，等用户点确认，绝不能直接控制播放器。",
            binding.player_id,
            binding.bvid,
            binding.title,
            binding.position_ms / 60_000,
            (binding.position_ms / 1_000) % 60,
            total,
            if binding.paused { "已暂停" } else { "播放中" },
        ))
    }

    fn clear_agent_images(&self) {
        if let Ok(mut map) = self.agent_images.lock() {
            map.clear();
        }
    }

    fn register_agent_image(
        &self,
        path: PathBuf,
        label: &str,
        width: u32,
        height: u32,
        bytes: u64,
    ) -> AgentImageView {
        let key = format!(
            "img-{}",
            self.agent_image_seq.fetch_add(1, Ordering::SeqCst)
        );
        if let Ok(mut map) = self.agent_images.lock() {
            map.insert(key.clone(), path);
        }
        AgentImageView {
            key,
            label: label.to_string(),
            width,
            height,
            bytes,
        }
    }

    /// Optional push-style update for the UI (called after every state change).
    pub fn set_snapshot_hook(&self, hook: Option<SnapshotHook>) {
        if let Ok(mut slot) = self.hook.lock() {
            *slot = hook;
        }
    }

    /// Optional push-style per-step updates. The snapshot's `progress` field
    /// carries the same data for a UI that polls instead.
    pub fn set_step_hook(&self, hook: Option<StepHook>) {
        if let Ok(mut slot) = self.step_hook.lock() {
            *slot = hook;
        }
    }

    /// The instruction that will be hashed into the next prompt.
    pub fn instruction(&self) -> String {
        self.config()
            .map(|config| config.instruction)
            .unwrap_or_else(|_| settings::default_fish_instruction())
    }

    // -- reading -----------------------------------------------------------

    /// Everything the fish panel needs, in one call.
    pub fn snapshot(&self) -> FishSnapshot {
        let state = self
            .state
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or(FishState::Idle);
        let current = self.current.lock().ok().and_then(|guard| guard.clone());
        let progress = self.progress.lock().ok().and_then(|guard| guard.clone());
        let agent = self.agent.lock().ok().and_then(|guard| guard.clone());
        let active_agent = self.active_trace.lock().ok().and_then(|guard| guard.clone());
        let active_usage = self
            .active_usage
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let agent_waiting = self
            .step_gate
            .lock()
            .map(|gate| gate.waiting)
            .unwrap_or(false);
        let mut snapshot = FishSnapshot {
            state,
            current,
            progress,
            agent,
            agent_debug: self.debug_steps.load(Ordering::SeqCst),
            agent_waiting,
            chat_busy: self.chat_busy.load(Ordering::SeqCst),
            worker_alive: self.worker.load(Ordering::SeqCst),
            active_running: self.active_running.load(Ordering::SeqCst),
            active_note: self
                .active_note
                .lock()
                .map(|note| note.clone())
                .unwrap_or_default(),
            active_current: self
                .active_current
                .lock()
                .ok()
                .and_then(|current| current.clone()),
            active_mode: self
                .active_mode
                .lock()
                .map(|mode| mode.clone())
                .unwrap_or_else(|_| "fast".to_string()),
            active_found: self.active_found.load(Ordering::SeqCst) as u32,
            active_skipped: self.active_skipped.load(Ordering::SeqCst) as u32,
            active_agent,
            active_tokens_in: active_usage.tokens_in,
            active_tokens_out: active_usage.tokens_out,
            active_tokens_cached: active_usage.tokens_cached,
            active_cost_cny: active_usage.cost_cny,
            active_report: self
                .active_report
                .lock()
                .ok()
                .and_then(|report| report.clone()),
            montage: montage::status(),
            poster: poster::status(),
            ..FishSnapshot::default()
        };
        let Ok(db) = self.db.lock() else {
            return snapshot;
        };
        snapshot.queued = count(
            &db,
            "SELECT COUNT(*) FROM queue WHERE state IN ('pending','running')",
        )
        .unwrap_or(0) as usize;
        snapshot.done = count(
            &db,
            "SELECT COUNT(DISTINCT bvid) FROM verdicts WHERE error IS NULL",
        )
        .unwrap_or(0) as u32;
        snapshot.errors =
            count(&db, "SELECT COUNT(*) FROM queue WHERE state = 'error'").unwrap_or(0) as u32;
        if let Ok((tokens_in, tokens_out)) = db.query_row(
            "SELECT COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_out), 0) FROM verdicts",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ) {
            snapshot.tokens_in = tokens_in.max(0) as u64;
            snapshot.tokens_out = tokens_out.max(0) as u64;
        }
        snapshot.last = last_verdict(&db).ok().flatten();
        snapshot
    }

    /// Newest verdicts first (failed attempts are not shown).
    pub fn verdicts(&self, limit: usize) -> Result<Vec<VerdictView>> {
        let db = self.lock_db()?;
        let mut statement = db.prepare(VERDICT_SELECT)?;
        let rows = statement.query_map(params![limit as i64], verdict_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Queue rows in `error`, newest first. The overview shows `last_error`
    /// verbatim; this is the "why did nothing happen?" answer.
    pub fn errors(&self, limit: usize) -> Result<Vec<QueueError>> {
        let db = self.lock_db()?;
        let mut statement = db.prepare(
            "SELECT q.bvid, COALESCE(v.title, ''), q.attempts, \
             COALESCE(q.last_error, ''), q.updated_at FROM queue q \
             LEFT JOIN videos v ON v.bvid = q.bvid \
             WHERE q.state = 'error' ORDER BY q.updated_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit.max(1) as i64], |row| {
            Ok(QueueError {
                bvid: row.get(0)?,
                title: row.get(1)?,
                attempts: row.get(2)?,
                last_error: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Whether this video is already in the watched ledger. The feed picker
    /// skips these; the test bench can also check one directly.
    pub fn is_watched(&self, bvid: &str) -> Result<bool> {
        let bvid = bvid.trim();
        if bvid.is_empty() {
            return Ok(false);
        }
        let db = self.lock_db()?;
        let row: Option<String> = db
            .query_row(
                "SELECT bvid FROM watched WHERE bvid = ?1",
                params![bvid],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.is_some())
    }

    /// True while the row is anywhere in the queue (pending / running / error).
    /// Auto-fill uses this together with [`FishEngine::is_watched`] so it never
    /// feeds a video that is already in the database queue; retrying an error
    /// stays an explicit action.
    pub fn is_queued(&self, bvid: &str) -> Result<bool> {
        let bvid = bvid.trim();
        if bvid.is_empty() {
            return Ok(false);
        }
        let db = self.lock_db()?;
        let row: Option<String> = db
            .query_row(
                "SELECT bvid FROM queue WHERE bvid = ?1",
                params![bvid],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.is_some())
    }

    /// Record a video as watched. `source` is `fish` for a completed watch run
    /// and `manual` for the test bench.
    pub fn mark_watched(&self, bvid: &str, source: &str) -> Result<()> {
        let bvid = bvid.trim();
        if bvid.is_empty() {
            bail!("缺少 bvid");
        }
        let db = self.lock_db()?;
        db.execute(
            "INSERT INTO watched (bvid, at, source) VALUES (?1, ?2, ?3) \
             ON CONFLICT(bvid) DO UPDATE SET at = excluded.at, source = excluded.source",
            params![bvid, now(), source.trim()],
        )?;
        Ok(())
    }

    /// Move every `error` row back to `pending` (attempts are kept, so a
    /// permanently broken video cannot masquerade as a fresh one).
    pub fn retry_errors(&self) -> Result<usize> {
        let at = now();
        let changed = {
            let db = self.lock_db()?;
            db.execute(
                "UPDATE queue SET state = 'pending', last_error = NULL, updated_at = ?1 \
                 WHERE state = 'error'",
                params![at],
            )?
        };
        crate::debug_log(&format!("fish retry errors rows={changed}"));
        self.publish();
        Ok(changed)
    }

    /// Aggregates for the last `days` days; `0` means "since the beginning".
    ///
    /// The native UI can use [`FishEngine::dashboard`] for the 今日/7 天/30 天
    /// header; this is the flat window form used by tests and one-off reports.
    #[allow(dead_code)] // see `FishStats`
    pub fn stats(&self, days: u32) -> Result<FishStats> {
        let since = if days == 0 {
            0
        } else {
            now() - days as i64 * 86_400
        };
        let tally = {
            let db = self.lock_db()?;
            aggregate_since(&db, since)?
        };
        Ok(FishStats {
            watched: tally.counts.watched,
            recommend: tally.counts.recommend,
            tokens_in: tally.counts.tokens_in,
            tokens_out: tally.counts.tokens_out,
            top_tags: tally.top_tags,
            score_histogram: tally.score_histogram,
        })
    }

    /// The header's numbers: today / 7 days / 30 days, on **local calendar**
    /// day boundaries so they agree with the history's day sections.
    pub fn dashboard(&self) -> Result<FishDashboard> {
        let offset = local_offset();
        let today = day_key(now(), offset);
        // `day_start` is the Unix second of local midnight.
        let today_start = today * 86_400 - offset;
        let db = self.lock_db()?;
        let today_tally = aggregate_since(&db, today_start)?;
        let week_tally = aggregate_since(&db, today_start - 6 * 86_400)?;
        let month_tally = aggregate_since(&db, today_start - 29 * 86_400)?;
        Ok(FishDashboard {
            today: today_tally.counts,
            week: week_tally.counts,
            month: month_tally.counts,
            top_tags: month_tally.top_tags,
            score_histogram: month_tally.score_histogram,
        })
    }

    /// When the owner last cleared the 推荐流, or `0` for "never".
    ///
    /// The marker lives in `kv` (not in the verdicts table): 清空 drops the
    /// queue and hides the cards judged before the click, while every verdict
    /// row stays readable in 历史.
    pub fn cleared_at(&self) -> i64 {
        let Ok(db) = self.lock_db() else {
            return 0;
        };
        db.query_row("SELECT v FROM kv WHERE k = 'cleared_at'", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0)
    }

    /// 清空推荐流: drop every queue row and pin the cleared marker to *now*.
    ///
    /// Verdicts are history and are never deleted — the report says how many
    /// were kept, and the UI keeps rendering them under 历史.
    pub fn clear_queue(&self) -> Result<ClearReport> {
        let at = now();
        let (cleared, kept) = {
            let mut db = self.lock_db()?;
            let tx = db.transaction()?;
            let cleared = tx.execute(
                "DELETE FROM queue WHERE state IN ('pending','running','error')",
                [],
            )?;
            tx.execute(
                "INSERT INTO kv (k, v) VALUES ('cleared_at', ?1) \
                 ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![at.to_string()],
            )?;
            let kept: i64 = tx.query_row("SELECT COUNT(*) FROM verdicts", [], |row| row.get(0))?;
            tx.commit()?;
            (cleared, kept.max(0) as usize)
        };
        crate::debug_log(&format!("fish clear queue={cleared} verdicts_kept={kept}"));
        self.set_current(None);
        self.clear_progress();
        // After the transaction released the connection: `publish` takes the
        // same lock for its snapshot.
        self.publish();
        Ok(ClearReport {
            cleared,
            verdicts_kept: kept,
        })
    }

    // -- writing -----------------------------------------------------------

    /// Queue feed cards for the next run.
    ///
    /// Dedupe rules, in order: an empty `bvid` is dropped; a video judged
    /// successfully within [`DEDUPE_WINDOW_S`] is skipped entirely; a row that
    /// is already `pending`/`running` keeps its state (only its priority may
    /// rise), so a second `enqueue` never duplicates work in flight.
    pub fn enqueue(&self, items: &[FeedItem]) {
        self.enqueue_with(items, false);
    }

    /// Re-watch now: the same queue path without the seven-day dedupe. Used by
    /// an explicit "再看一次" / QA run; the store keeps the previous verdict as
    /// history and the feed shows the newest row.
    pub fn enqueue_now(&self, items: &[FeedItem]) {
        self.enqueue_with(items, true);
    }

    /// Test/QA only alias kept so older tests read naturally.
    #[cfg(test)]
    pub fn enqueue_forced(&self, items: &[FeedItem]) {
        self.enqueue_with(items, true);
    }

    fn enqueue_with(&self, items: &[FeedItem], force: bool) {
        if items.is_empty() {
            return;
        }
        if let Err(err) = self.enqueue_inner(items, force) {
            crate::debug_log(&format!("fish enqueue failed: {err:#}"));
        }
        self.publish();
    }

    /// Feed exactly one video (the auto-filler path). Returns false when the
    /// seven-day dedupe skipped it, so the page can try another candidate.
    pub fn enqueue_one(&self, item: &FeedItem) -> Result<bool> {
        let accepted = self.enqueue_inner(std::slice::from_ref(item), false)?;
        if accepted > 0 {
            self.publish();
        }
        Ok(accepted > 0)
    }

    fn enqueue_inner(&self, items: &[FeedItem], force: bool) -> Result<usize> {
        let at = now();
        let mut db = self.lock_db()?;
        let tx = db.transaction()?;
        let total = items.len() as i64;
        let mut accepted = 0usize;
        for (index, item) in items.iter().enumerate() {
            let bvid = item.bvid.trim();
            if bvid.is_empty() {
                continue;
            }
            let recent: Option<i64> = if force {
                None
            } else {
                tx.query_row(
                    "SELECT at FROM verdicts WHERE bvid = ?1 AND error IS NULL \
                     ORDER BY at DESC LIMIT 1",
                    params![bvid],
                    |row| row.get(0),
                )
                .optional()?
            };
            if let Some(at) = recent {
                if at >= now() - DEDUPE_WINDOW_S {
                    continue;
                }
            }
            tx.execute(
                "INSERT INTO videos (bvid, cid, title, up_mid, up_name, duration_s, view_count, \
                 pub_ts, cover, tname, first_seen, last_seen) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, ?10) \
                 ON CONFLICT(bvid) DO UPDATE SET cid = excluded.cid, title = excluded.title, \
                 up_mid = excluded.up_mid, up_name = excluded.up_name, \
                 duration_s = excluded.duration_s, view_count = excluded.view_count, \
                 pub_ts = excluded.pub_ts, cover = excluded.cover, last_seen = excluded.last_seen",
                params![
                    bvid,
                    item.cid as i64,
                    item.title,
                    item.owner_mid,
                    item.owner,
                    item.duration as i64,
                    item.view as i64,
                    item.pub_ts,
                    item.pic,
                    at
                ],
            )?;
            // Earlier feed cards get higher priority: the fish walks the feed in
            // the order the user would have scrolled it.
            let priority = total - index as i64;
            let changed = tx.execute(
                "INSERT INTO queue (bvid, state, priority, attempts, last_error, updated_at) \
                 VALUES (?1, 'pending', ?2, 0, NULL, ?3) \
                 ON CONFLICT(bvid) DO UPDATE SET \
                 priority = MAX(queue.priority, excluded.priority), \
                 state = CASE queue.state WHEN 'running' THEN 'running' ELSE 'pending' END, \
                 updated_at = excluded.updated_at",
                params![bvid, priority, at],
            )?;
            if changed > 0 {
                accepted += 1;
            }
        }
        tx.commit()?;
        Ok(accepted)
    }

    /// Replace the 鱼主人的指令 and persist it (settings, when this engine owns
    /// the user's file).
    pub fn set_instruction(&self, text: &str) {
        let value = settings::normalise_fish_instruction(text);
        if let Ok(mut config) = self.config.lock() {
            config.instruction = value.clone();
        }
        if self.persist.load(Ordering::SeqCst) {
            let mut stored = settings::load();
            stored.fish_instruction = value;
            if let Err(err) = settings::save(&stored) {
                crate::debug_log(&format!("fish instruction save failed: {err:#}"));
            }
        }
        self.publish();
    }

    /// Re-read `settings.json` (key, model, instruction, budget, interval).
    pub fn refresh_from_settings(&self) {
        let stored = settings::load();
        let next = EngineConfig::from_settings(&stored);
        if let Ok(mut config) = self.config.lock() {
            *config = next;
        }
    }

    // -- control -----------------------------------------------------------

    /// Turn single-step debugging on/off. Turning it off releases a parked
    /// worker and lets it continue; turning it on takes effect at the next
    /// model turn boundary.
    pub fn set_agent_debug(&self, enabled: bool) {
        let was = self.debug_steps.swap(enabled, Ordering::SeqCst);
        let was_waiting = self
            .step_gate
            .lock()
            .map(|mut gate| {
                if enabled {
                    gate.permit = false;
                    gate.waiting
                } else {
                    let waiting = gate.waiting;
                    gate.permit = true;
                    gate.waiting = false;
                    waiting
                }
            })
            .unwrap_or(false);
        if !enabled {
            if was_waiting && self.worker_alive() && self.paused.load(Ordering::SeqCst) {
                self.paused.store(false, Ordering::SeqCst);
                self.set_state(FishState::Running);
            }
            self.step_cv.notify_all();
        }
        crate::debug_log(&format!(
            "fish agent debug={} was={was}",
            u8::from(enabled)
        ));
        self.publish();
    }

    /// Release exactly one model turn. The worker consumes the permit at its
    /// next gate, runs one turn (DeepSeek request + any tool calls), then parks
    /// again if debug mode is still on.
    pub fn approve_agent_step(&self) -> bool {
        if !self.debug_steps.load(Ordering::SeqCst) || self.paused.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(mut gate) = self.step_gate.lock() else {
            return false;
        };
        gate.permit = true;
        gate.waiting = false;
        drop(gate);
        self.step_cv.notify_all();
        self.publish();
        true
    }

    fn clear_step_waiting(&self) {
        if let Ok(mut gate) = self.step_gate.lock() {
            gate.waiting = false;
            gate.permit = false;
        }
        self.step_cv.notify_all();
    }

    /// Park the worker before one model turn when debug mode is on. Returns
    /// false when the worker was stopped/paused while waiting.
    fn wait_for_agent_step(&self, generation: u64) -> bool {
        if !self.debug_steps.load(Ordering::SeqCst) {
            return true;
        }
        let Ok(mut gate) = self.step_gate.lock() else {
            return false;
        };
        if gate.permit {
            gate.permit = false;
            gate.waiting = false;
            drop(gate);
            return true;
        }
        gate.waiting = true;
        drop(gate);
        self.agent_with(|agent| agent.set_note("单步调试 · 等待下一步"));
        self.progress_note("单步调试 · 等待下一步");
        self.publish();
        let Ok(mut gate) = self.step_gate.lock() else {
            return false;
        };
        loop {
            if self.stop_requested.load(Ordering::SeqCst)
                || self.cancel_current.load(Ordering::SeqCst)
                || generation != self.generation.load(Ordering::SeqCst)
            {
                gate.waiting = false;
                drop(gate);
                self.publish();
                return false;
            }
            if gate.permit {
                gate.permit = false;
                gate.waiting = false;
                drop(gate);
                self.publish();
                return true;
            }
            match self
                .step_cv
                .wait_timeout(gate, Duration::from_millis(100))
            {
                Ok((next, _)) => gate = next,
                Err(poisoned) => {
                    let (next, _) = poisoned.into_inner();
                    gate = next;
                }
            }
        }
    }

    /// Start (or resume) the worker with a logged-in Bilibili session.
    ///
    /// Every call bumps the worker generation. A worker from an older
    /// generation stops at its next safe point and never writes a verdict; if it
    /// is still winding down, [`FishEngine::spawn_worker`] hands the new
    /// generation to a fresh thread. This is what makes `stop` → `start` safe.
    pub fn start(&self, session: Arc<Session>) {
        self.refresh_from_settings();
        // A debug run parked at the approval gate keeps its whole session
        // (messages, chosen video, clips).  Start resumes that exact run with
        // one turn instead of spawning a fresh worker and losing the context.
        let parked = self.worker_alive()
            && self.debug_steps.load(Ordering::SeqCst)
            && self.paused.load(Ordering::SeqCst)
            && self
                .step_gate
                .lock()
                .map(|gate| gate.waiting)
                .unwrap_or(false);
        if parked {
            if let Ok(mut slot) = self.signals.lock() {
                *slot = Some(Signals::Live(session));
            }
            self.cancel_current.store(false, Ordering::SeqCst);
            self.paused.store(false, Ordering::SeqCst);
            self.set_state(FishState::Running);
            self.approve_agent_step();
            return;
        }
        // A redundant 开始 while the worker is already running only replaces
        // the session: bumping the generation here would abort the video in
        // flight. Paused/stopped workers take the generation-safe path below.
        let running = self.worker_alive()
            && !self.paused.load(Ordering::SeqCst)
            && !self.stop_requested.load(Ordering::SeqCst);
        if running {
            if let Ok(mut slot) = self.signals.lock() {
                *slot = Some(Signals::Live(session));
            }
            self.cancel_current.store(false, Ordering::SeqCst);
            self.paused.store(false, Ordering::SeqCst);
            return;
        }
        // In single-step mode the first click of 开始 should run one turn, not
        // sit at the gate before the user can see anything. `spawn_with` clears
        // the paused flag below; do it before priming so approve_agent_step
        // does not reject the permit.
        self.paused.store(false, Ordering::SeqCst);
        if self.debug_steps.load(Ordering::SeqCst) {
            self.approve_agent_step();
        }
        self.spawn_with(Signals::Live(session));
    }

    /// Ask the worker to finish the current video and take no new one. The
    /// verdict for that video is never lost.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.set_state(FishState::Paused);
    }

    /// Pause **now**: the current watch run is cancelled at the next step /
    /// ASR chunk / vision batch / DeepSeek poll, its queue row goes back to
    /// `pending`, and the worker waits for `start`. Safe when no worker exists.
    pub fn pause_now(&self) {
        self.cancel_current.store(true, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
        self.clear_step_waiting();
        self.finish_progress("cancelled", "已暂停；正在取消当前步骤");
        self.set_state(FishState::Paused);
        self.publish();
    }

    /// Stop the worker and invalidate its generation. The current run is
    /// cancelled like `pause_now` and its row returns to the queue; the thread
    /// exits instead of waiting. Call this when leaving the fish page or the
    /// application. Idempotent.
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stop_requested.store(true, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
        self.cancel_current.store(true, Ordering::SeqCst);
        self.restart.store(false, Ordering::SeqCst);
        self.clear_step_waiting();
        self.set_current(None);
        self.finish_progress("cancelled", "已停止；当前视频已放回队列");
        self.set_state(FishState::Idle);
        crate::debug_log("fish stop requested");
    }

    /// Alias used by the UI's Drop/exit path: there is no separate shutdown
    /// hook in `core`.
    pub fn shutdown(&self) {
        self.stop();
    }

    /// Send one user message to the conversational Agent. A second message
    /// while the previous answer is still running is rejected; the UI disables
    /// the composer until the snapshot says the turn has finished.
    pub fn chat(&self, session: Arc<Session>, text: String) -> Result<()> {
        let text = text.trim().to_string();
        if text.is_empty() {
            bail!("消息不能为空");
        }
        if self.chat_busy.swap(true, Ordering::SeqCst) {
            bail!("Agent 正在回复，等它说完");
        }
        let config = match self.config() {
            Ok(config) => config,
            Err(error) => {
                self.chat_busy.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let mut guard = match self.chat.lock() {
            Ok(guard) => guard,
            Err(_) => {
                self.chat_busy.store(false, Ordering::SeqCst);
                bail!("Agent 会话状态不可用");
            }
        };
        if guard.is_none() {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let work_dir = std::env::temp_dir()
                .join("o11a1-fish-chat")
                .join(format!("chat-{stamp}"));
            if let Err(error) = std::fs::create_dir_all(&work_dir) {
                self.chat_busy.store(false, Ordering::SeqCst);
                bail!("创建 Agent 工作目录失败：{error}");
            }
            let system = agent_tools::CHAT_SYSTEM_PROMPT.to_string();
            self.clear_agent_images();
            if let Ok(mut slot) = self.agent.lock() {
                let mut view = AgentView::begin_chat(&config.model);
                view.system_prompt = system.clone();
                *slot = Some(view);
            }
            if let Ok(mut slot) = self.agent_work_dir.lock() {
                *slot = Some(work_dir.clone());
            }
            let session = opencode_session("chat");
            *guard = Some(ChatSession {
                id: session.clone(),
                title: String::new(),
                messages: vec![serde_json::json!({ "role": "system", "content": system })],
                tools: AgentRunState {
                    opened: None,
                    movie: None,
                    work_dir: work_dir.clone(),
                    clip_count: 0,
                    clips: Vec::new(),
                    network_bytes: 0,
                    system_prompt: system.clone(),
                    user_prompt: String::new(),
                    total_in: 0,
                    total_out: 0,
                    rate: None,
                    no_candidates: false,
                    chat: true,
                },
                work_dir,
                session,
                tokens_cached: 0,
                cost_cny: 0.0,
                model_ms: 0,
            });
        }
        let Some(mut chat) = guard.take() else {
            self.chat_busy.store(false, Ordering::SeqCst);
            bail!("Agent 会话状态不可用");
        };
        drop(guard);

        let wire_text = match self.watch_context_text() {
            Some(context) => format!("{context}\n\n用户：{text}"),
            None => text.clone(),
        };
        chat.messages.push(serde_json::json!({
            "role": "user",
            "content": wire_text,
        }));
        self.agent_push(AgentStepView {
            id: self.agent_next_id("msg"),
            kind: "user".to_string(),
            title: "你".to_string(),
            state: "ok".to_string(),
            detail: clip(&collapse_ws(&text), 180),
            thinking: text.clone(),
            tool: "user".to_string(),
            ..AgentStepView::default()
        });
        self.agent_with(|agent| {
            agent.state = "running".to_string();
            agent.note = "正在回复…".to_string();
        });
        if chat.title.trim().is_empty() {
            chat.title = chat_title(&text);
        }
        if let Err(error) = self.persist_chat(&chat) {
            crate::debug_log(&format!("agent chat persist failed: {error:#}"));
        }
        self.set_state(FishState::Running);
        self.publish();

        let Some(engine) = self.self_ref.lock().ok().and_then(|slot| slot.upgrade()) else {
            self.chat_busy.store(false, Ordering::SeqCst);
            bail!("引擎未初始化");
        };
        let spawned = std::thread::Builder::new()
            .name("fish-chat".into())
            .spawn(move || {
                let generation = engine.generation.load(Ordering::SeqCst);
                let (chat, result) = engine.run_chat_turn(&config, generation, chat, session);
                if let Ok(mut slot) = engine.chat.lock() {
                    *slot = Some(chat);
                }
                if let Err(error) = engine.persist_current_chat() {
                    crate::debug_log(&format!("agent chat persist failed: {error:#}"));
                }
                engine.cancel_current.store(false, Ordering::SeqCst);
                match result {
                    Ok(()) => {
                        engine.agent_with(|agent| {
                            agent.state = "idle".to_string();
                            agent.note = "等你说话。".to_string();
                        });
                        engine.set_state(FishState::Idle);
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        if message.contains("已取消") {
                            engine.agent_with(|agent| {
                                agent.state = "idle".to_string();
                                agent.note = "已停止。".to_string();
                            });
                            engine.set_state(FishState::Idle);
                        } else {
                            engine.agent_push(AgentStepView {
                                id: engine.agent_next_id("error"),
                                kind: "error".to_string(),
                                title: "运行出错".to_string(),
                                state: "failed".to_string(),
                                detail: clip(&message, 240),
                                thinking: message.clone(),
                                tool: "deepseek".to_string(),
                                ..AgentStepView::default()
                            });
                            engine.agent_with(|agent| {
                                agent.state = "error".to_string();
                                agent.note = message.clone();
                            });
                            engine.set_state(FishState::Error(message));
                        }
                    }
                }
                engine.chat_busy.store(false, Ordering::SeqCst);
                engine.publish();
            });
        if spawned.is_err() {
            self.chat_busy.store(false, Ordering::SeqCst);
            self.set_state(FishState::Error("无法启动 Agent 线程".to_string()));
            bail!("无法启动 Agent 线程");
        }
        Ok(())
    }

    /// Stop the current chat turn. The thread keeps the conversation; the next
    /// message can continue from the same context.
    pub fn cancel_chat(&self) {
        self.cancel_current.store(true, Ordering::SeqCst);
        self.agent_with(|agent| {
            agent.note = "正在停止…".to_string();
        });
        self.publish();
    }

    /// Conversations persisted for the standalone Agent window, newest first.
    pub fn chat_list(&self) -> Result<serde_json::Value> {
        let current = self
            .chat
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|chat| chat.id.clone()));
        let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
        let mut statement = db.prepare(
            "SELECT id, title, created_at, updated_at, message_count, \
             tokens_in, tokens_out, tokens_cached, cost_cny, model_ms \
             FROM chats ORDER BY updated_at DESC LIMIT 100",
        )?;
        let items = statement
            .query_map([], |row| {
                Ok(ChatMeta {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                    message_count: row.get(4)?,
                    tokens_in: row.get::<_, i64>(5)?.max(0) as u64,
                    tokens_out: row.get::<_, i64>(6)?.max(0) as u64,
                    tokens_cached: row.get::<_, i64>(7)?.max(0) as u64,
                    cost_cny: row.get(8)?,
                    model_ms: row.get::<_, i64>(9)?.max(0) as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::json!({ "current": current, "items": items }))
    }

    /// Restore one persisted conversation into the live chat slot.
    pub fn select_chat(&self, id: &str) -> Result<()> {
        if self.chat_busy.load(Ordering::SeqCst) {
            bail!("Agent 正在回复，等它说完");
        }
        let id = id.trim();
        if id.is_empty() {
            bail!("需要对话 id");
        }
        self.persist_current_chat()?;
        let data: Option<String> = {
            let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
            db.query_row(
                "SELECT data FROM chats WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?
        };
        let Some(data) = data else {
            bail!("对话不存在");
        };
        let saved: SavedChat = serde_json::from_str(&data).context("读取对话失败")?;
        let work_dir = PathBuf::from(&saved.work_dir);
        std::fs::create_dir_all(&work_dir)
            .with_context(|| format!("创建对话工作目录失败：{}", work_dir.display()))?;
        let tokens_in = saved.tokens_in.max(saved.agent.tokens_in);
        let tokens_out = saved.tokens_out.max(saved.agent.tokens_out);
        let tokens_cached = saved.tokens_cached.max(saved.agent.tokens_cached);
        let cost_cny = if saved.cost_cny > 0.0 {
            saved.cost_cny
        } else {
            saved.agent.cost_cny
        };
        let model_ms = if saved.model_ms > 0 {
            saved.model_ms
        } else {
            saved.agent.steps.iter().map(|step| step.ms).sum()
        };
        let mut agent = saved.agent;
        agent.state = "idle".to_string();
        agent.note = "等你说话。".to_string();
        let current = saved
            .opened
            .as_ref()
            .map(|opened| (opened.bvid.clone(), opened.title.clone()));
        let system = if agent.system_prompt.trim().is_empty() {
            agent_tools::CHAT_SYSTEM_PROMPT.to_string()
        } else {
            agent.system_prompt.clone()
        };
        let chat = ChatSession {
            id: saved.id,
            title: saved.title,
            messages: saved.messages,
            tools: AgentRunState {
                opened: saved.opened,
                movie: None,
                work_dir: work_dir.clone(),
                clip_count: 0,
                clips: Vec::new(),
                network_bytes: 0,
                system_prompt: system,
                user_prompt: String::new(),
                total_in: tokens_in,
                total_out: tokens_out,
                rate: None,
                no_candidates: false,
                chat: true,
            },
            work_dir: work_dir.clone(),
            session: saved.session,
            tokens_cached,
            cost_cny,
            model_ms,
        };
        if let Ok(mut slot) = self.chat.lock() {
            *slot = Some(chat);
        }
        if let Ok(mut slot) = self.agent.lock() {
            *slot = Some(agent);
        }
        if let Ok(mut slot) = self.agent_work_dir.lock() {
            *slot = Some(work_dir);
        }
        self.clear_agent_images();
        if let Ok(mut map) = self.agent_images.lock() {
            for (key, path) in saved.images {
                map.insert(key, PathBuf::from(path));
            }
        }
        self.set_current(current);
        self.set_state(FishState::Idle);
        self.publish();
        Ok(())
    }

    /// Delete one persisted conversation and its working directory. Deleting
    /// the current conversation loads the newest remaining one, or starts a
    /// fresh empty chat when this was the last one.
    pub fn delete_chat(&self, id: &str) -> Result<()> {
        if self.chat_busy.load(Ordering::SeqCst) {
            bail!("Agent 正在回复，等它说完");
        }
        let id = id.trim();
        if id.is_empty() {
            bail!("需要对话 id");
        }
        let current = self
            .chat
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|chat| chat.id.clone()));
        let data: Option<String> = {
            let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
            db.query_row(
                "SELECT data FROM chats WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?
        };
        let Some(data) = data else {
            bail!("对话不存在");
        };
        let is_current = current.as_deref() == Some(id);
        if is_current {
            let session = self.chat.lock().ok().and_then(|mut guard| guard.take());
            if let Some(session) = session {
                let _ = std::fs::remove_dir_all(&session.work_dir);
            }
            self.clear_agent_images();
            if let Ok(mut slot) = self.agent_work_dir.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = self.agent.lock() {
                *slot = None;
            }
            self.set_current(None);
            self.set_state(FishState::Idle);
        } else if let Ok(saved) = serde_json::from_str::<SavedChat>(&data) {
            if !saved.work_dir.trim().is_empty() {
                let _ = std::fs::remove_dir_all(&saved.work_dir);
            }
        }
        {
            let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
            db.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
        }
        if is_current {
            let next: Option<String> = {
                let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
                db.query_row(
                    "SELECT id FROM chats ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?
            };
            if let Some(next) = next {
                self.select_chat(&next)?;
            } else {
                self.reset_chat()?;
            }
        }
        self.publish();
        Ok(())
    }

    fn persist_current_chat(&self) -> Result<()> {
        let guard = self
            .chat
            .lock()
            .map_err(|_| anyhow!("Agent 会话状态不可用"))?;
        if let Some(chat) = guard.as_ref() {
            self.persist_chat(chat)?;
        }
        Ok(())
    }

    fn persist_chat(&self, chat: &ChatSession) -> Result<()> {
        let has_user = chat
            .messages
            .iter()
            .any(|message| message.get("role").and_then(|value| value.as_str()) == Some("user"));
        if !has_user {
            return Ok(());
        }
        let agent = self
            .agent
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_default();
        let mut images = HashMap::new();
        if let Ok(map) = self.agent_images.lock() {
            for step in &agent.steps {
                for image in &step.images {
                    if let Some(path) = map.get(&image.key) {
                        images.insert(image.key.clone(), path.to_string_lossy().to_string());
                    }
                }
            }
        }
        let messages = chat
            .messages
            .iter()
            .filter_map(strip_chat_images)
            .collect::<Vec<_>>();
        let saved = SavedChat {
            id: chat.id.clone(),
            title: chat.title.clone(),
            agent,
            messages,
            opened: chat.tools.opened.clone(),
            work_dir: chat.work_dir.to_string_lossy().to_string(),
            session: chat.session.clone(),
            tokens_in: chat.tools.total_in,
            tokens_out: chat.tools.total_out,
            tokens_cached: chat.tokens_cached,
            cost_cny: chat.cost_cny,
            model_ms: chat.model_ms,
            images,
        };
        let data = serde_json::to_string(&saved)?;
        let db = self.db.lock().map_err(|_| anyhow!("对话数据库不可用"))?;
        db.execute(
            "INSERT INTO chats (id, title, created_at, updated_at, message_count, \
             tokens_in, tokens_out, tokens_cached, cost_cny, model_ms, data) \
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, \
             updated_at = excluded.updated_at, message_count = excluded.message_count, \
             tokens_in = excluded.tokens_in, tokens_out = excluded.tokens_out, \
             tokens_cached = excluded.tokens_cached, cost_cny = excluded.cost_cny, \
             model_ms = excluded.model_ms, data = excluded.data",
            params![
                chat.id,
                chat.title,
                now(),
                chat.messages.len() as i64,
                chat.tools.total_in as i64,
                chat.tools.total_out as i64,
                chat.tokens_cached as i64,
                chat.cost_cny,
                chat.model_ms as i64,
                data
            ],
        )?;
        Ok(())
    }

    /// Start a fresh conversation and release the old contact sheets.
    pub fn reset_chat(&self) -> Result<()> {
        if self.chat_busy.load(Ordering::SeqCst) {
            bail!("Agent 正在回复，等它说完");
        }
        let previous = self.chat.lock().ok().and_then(|mut guard| guard.take());
        if let Some(session) = previous {
            let has_user = session
                .messages
                .iter()
                .any(|message| message.get("role").and_then(|value| value.as_str()) == Some("user"));
            if has_user {
                if let Err(error) = self.persist_chat(&session) {
                    crate::debug_log(&format!("agent chat persist failed: {error:#}"));
                }
            } else {
                let _ = std::fs::remove_dir_all(&session.work_dir);
            }
        }
        self.clear_agent_images();
        if let Ok(mut slot) = self.agent_work_dir.lock() {
            *slot = None;
        }
        let model = self.config().map(|config| config.model).unwrap_or_default();
        if let Ok(mut slot) = self.agent.lock() {
            *slot = Some(AgentView::begin_chat(&model));
        }
        self.set_state(FishState::Idle);
        self.publish();
        Ok(())
    }

    /// Start the active patrol loop. It is independent from the chat and the
    /// legacy fish worker, so the owner can keep talking while it runs.
    pub fn active_start(&self, session: Arc<Session>) -> Result<()> {
        if self.active_running.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let config = match self.config() {
            Ok(config) => config,
            Err(error) => {
                self.active_running.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        if config.key.trim().is_empty() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("没有 API Key，不能开启主动巡逻");
            bail!("没有 API Key，不能开启主动巡逻");
        }
        self.active_cancel.store(false, Ordering::SeqCst);
        self.active_found.store(0, Ordering::SeqCst);
        self.active_skipped.store(0, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut usage) = self.active_usage.lock() {
            *usage = ActiveUsage::default();
        }
        if let Ok(mut trace) = self.active_trace.lock() {
            let mut view = AgentView::begin("主动巡逻", &config.model);
            view.system_prompt = ACTIVE_SYSTEM_PROMPT.to_string();
            view.note = "正在找候选…".to_string();
            *trace = Some(view);
        }
        self.active_set_note("准备巡逻…");
        let Some(engine) = self.self_ref.lock().ok().and_then(|slot| slot.upgrade()) else {
            self.active_running.store(false, Ordering::SeqCst);
            bail!("引擎未初始化");
        };
        let spawned = std::thread::Builder::new()
            .name("fish-active".into())
            .spawn(move || engine.active_loop(config, session));
        if spawned.is_err() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("无法启动主动巡逻线程");
            bail!("无法启动主动巡逻线程");
        }
        self.publish();
        Ok(())
    }

    /// Start a one-shot 热门分析: analyse the top `limit` videos of the 全站
    /// (`rid = 0`) or one 分区 ranking, in rank order, and build a Markdown
    /// report. It shares the active-job slot with the retired patrol.
    pub fn active_ranking_start(
        &self,
        session: Arc<Session>,
        rid: i64,
        limit: usize,
        label: &str,
    ) -> Result<()> {
        if self.active_running.swap(true, Ordering::SeqCst) {
            bail!("已有主动任务在运行，请先停止");
        }
        let config = match self.config() {
            Ok(config) => config,
            Err(error) => {
                self.active_running.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        if config.key.trim().is_empty() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("没有 API Key，不能分析热门");
            bail!("没有 API Key，不能分析热门");
        }
        let limit = limit.clamp(1, 15);
        let label = clip(label.trim(), 40);
        let label = if label.is_empty() {
            if rid == 0 {
                "全站热门".to_string()
            } else {
                format!("分区热门（rid {rid}）")
            }
        } else {
            label
        };
        self.active_cancel.store(false, Ordering::SeqCst);
        self.active_found.store(0, Ordering::SeqCst);
        self.active_skipped.store(0, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut usage) = self.active_usage.lock() {
            *usage = ActiveUsage::default();
        }
        if let Ok(mut report) = self.active_report.lock() {
            *report = None;
        }
        if let Ok(mut trace) = self.active_trace.lock() {
            let mut view = AgentView::begin("热门分析", &config.model);
            view.system_prompt = RANKING_SYSTEM_PROMPT.to_string();
            view.note = "准备读取排行榜…".to_string();
            *trace = Some(view);
        }
        self.active_set_note(format!("准备分析{label}前 {limit} 个视频…"));
        let Some(engine) = self.self_ref.lock().ok().and_then(|slot| slot.upgrade()) else {
            self.active_running.store(false, Ordering::SeqCst);
            bail!("引擎未初始化");
        };
        let spawned = std::thread::Builder::new()
            .name("fish-ranking".into())
            .spawn(move || engine.active_ranking_loop(config, session, rid, limit, label));
        if spawned.is_err() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("无法启动热门分析线程");
            bail!("无法启动热门分析线程");
        }
        self.publish();
        Ok(())
    }

    /// Start a one-shot analysis of one owner-provided BV. The 主动 tab uses
    /// this instead of a ranking batch: one video, one trace, one report.
    pub fn active_video_start(&self, session: Arc<Session>, bvid: &str, mode: &str) -> Result<()> {
        if self.active_running.swap(true, Ordering::SeqCst) {
            bail!("已有主动任务在运行，请先停止");
        }
        let bvid = bvid.trim().to_string();
        if bvid.len() < 10 || !bvid.starts_with("BV") {
            self.active_running.store(false, Ordering::SeqCst);
            bail!("请输入有效的 BV 号");
        }
        let mode = match mode.trim() {
            "agent" | "advanced" => "agent",
            _ => "fast",
        }
        .to_string();
        if let Ok(mut slot) = self.active_mode.lock() {
            *slot = mode.clone();
        }
        let config = match self.config() {
            Ok(config) => config,
            Err(error) => {
                self.active_running.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        if config.key.trim().is_empty() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("没有 API Key，不能分析视频");
            bail!("没有 API Key，不能分析视频");
        }
        self.active_cancel.store(false, Ordering::SeqCst);
        self.active_found.store(0, Ordering::SeqCst);
        self.active_skipped.store(0, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut usage) = self.active_usage.lock() {
            *usage = ActiveUsage::default();
        }
        if let Ok(mut report) = self.active_report.lock() {
            *report = None;
        }
        if let Ok(mut trace) = self.active_trace.lock() {
            let mut view = AgentView::begin(
                if mode == "fast" { "快速分析" } else { "进阶分析" },
                &config.model,
            );
            view.system_prompt = if mode == "fast" {
                FAST_VIDEO_SYSTEM_PROMPT.to_string()
            } else {
                ACTIVE_AGENT_SYSTEM_PROMPT.to_string()
            };
            view.note = "准备读取视频…".to_string();
            *trace = Some(view);
        }
        self.active_set_note(format!(
            "准备{} {bvid}…",
            if mode == "fast" { "快速分析" } else { "进阶分析" }
        ));
        let Some(engine) = self.self_ref.lock().ok().and_then(|slot| slot.upgrade()) else {
            self.active_running.store(false, Ordering::SeqCst);
            bail!("引擎未初始化");
        };
        let spawned = std::thread::Builder::new()
            .name("fish-video".into())
            .spawn(move || {
                if mode == "fast" {
                    engine.active_video_fast_loop(config, session, bvid);
                } else {
                    engine.active_video_loop(config, session, bvid);
                }
            });
        if spawned.is_err() {
            self.active_running.store(false, Ordering::SeqCst);
            self.active_set_note("无法启动视频分析线程");
            bail!("无法启动视频分析线程");
        }
        self.publish();
        Ok(())
    }

    /// Start one 赛博湖泊 montage. The worker is global: only one montage runs
    /// at a time, and the UI reads its state from [`FishSnapshot::montage`].
    pub fn montage_start(&self, session: Arc<Session>, request: montage::MontageRequest) -> Result<()> {
        let config = self.config()?;
        montage::start(session, config.watch.ffmpeg.clone(), request)
    }

    pub fn montage_cancel(&self) {
        montage::cancel();
    }

    pub fn montage_list(&self) -> Vec<montage::MontageEntry> {
        montage::list()
    }

    pub fn montage_delete(&self, id: &str) -> Result<()> {
        montage::delete(id)
    }

    /// Ask the patrol loop to stop after the current step.
    pub fn active_stop(&self) {
        self.active_cancel.store(true, Ordering::SeqCst);
        self.active_set_note("正在停止巡逻…");
        if !self.active_running.load(Ordering::SeqCst) {
            self.active_set_note("巡逻已停止");
        }
    }

    /// Clear the patrol's own cache: videos it already evaluated, today's
    /// findings, the run trace and the run token counters. Real watch history,
    /// taste memory and verdicts are deliberately kept — this only makes the
    /// patrol willing to look at the same videos again.
    pub fn active_clear_cache(&self) -> Result<usize> {
        if self.active_running.load(Ordering::SeqCst) {
            bail!("请先停止巡逻，再清空缓存");
        }
        let removed = {
            let db = self.lock_db()?;
            let findings = db.execute("DELETE FROM active_findings", [])?;
            db.execute("DELETE FROM active_seen", [])?;
            findings
        };
        self.active_found.store(0, Ordering::SeqCst);
        self.active_skipped.store(0, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut usage) = self.active_usage.lock() {
            *usage = ActiveUsage::default();
        }
        if let Ok(mut report) = self.active_report.lock() {
            *report = None;
        }
        if let Ok(mut trace) = self.active_trace.lock() {
            *trace = None;
        }
        self.active_set_note("缓存已清空，可以重新开始巡逻");
        self.publish();
        Ok(removed)
    }

    /// Newest active findings first.
    pub fn active_findings(&self, limit: usize) -> Result<Vec<ActiveFinding>> {
        let db = self.lock_db()?;
        let mut statement = db.prepare(
            "SELECT id, bvid, title, up_name, cover, score, verdict, one_line, why_you, \
             highlights_json, best_segment, time_cost_min, risks_json, tags_json, \
             confidence, created_at, status FROM active_findings \
             ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            let highlights: String = row.get(9)?;
            let risks: String = row.get(12)?;
            let tags: String = row.get(13)?;
            Ok(ActiveFinding {
                id: row.get(0)?,
                bvid: row.get(1)?,
                title: row.get(2)?,
                up_name: row.get(3)?,
                cover: row.get(4)?,
                score: row.get(5)?,
                verdict: row.get(6)?,
                one_line: row.get(7)?,
                why_you: row.get(8)?,
                dimensions: Vec::new(),
                highlights: serde_json::from_str(&highlights).unwrap_or_default(),
                best_segment: row.get(10)?,
                time_cost_min: row.get::<_, i64>(11)?.max(0) as u32,
                risks: serde_json::from_str(&risks).unwrap_or_default(),
                tags: serde_json::from_str(&tags).unwrap_or_default(),
                confidence: row.get(14)?,
                created_at: row.get(15)?,
                status: row.get(16)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Mark an active finding as saved / ignored (or back to new).
    pub fn active_feedback(&self, id: i64, status: &str) -> Result<()> {
        let status = match status.trim() {
            "saved" | "ignored" | "new" => status.trim(),
            _ => bail!("未知状态：{status}"),
        };
        {
            let db = self.lock_db()?;
            db.execute(
                "UPDATE active_findings SET status = ?1 WHERE id = ?2",
                params![status, id],
            )?;
        }
        // Saving / ignoring a finding is the only explicit taste signal the
        // patrol gets, so fold its tags into the taste profile immediately.
        if status != "new" {
            if let Err(error) = self.learn_taste(id, status == "saved") {
                crate::debug_log(&format!("active taste learn failed: {error:#}"));
            }
        }
        Ok(())
    }

    /// Add a finding's tags to likes/dislikes. Newest tags win, duplicates are
    /// ignored, and the list stays short enough for the prompt budget.
    fn learn_taste(&self, id: i64, liked: bool) -> Result<()> {
        let tags_json: String = {
            let db = self.lock_db()?;
            db.query_row(
                "SELECT tags_json FROM active_findings WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?
        };
        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        self.learn_tags_taste(&tags, liked)
    }

    /// Fold any topic / quality tags into the taste profile. Poster feedback
    /// uses the same path as saved patrol findings, so both signals agree.
    pub fn learn_tags_taste(&self, tags: &[String], liked: bool) -> Result<()> {
        let tags: Vec<String> = tags
            .iter()
            .map(|tag| tag.trim().to_string())
            .filter(|tag| !tag.is_empty())
            .collect();
        if tags.is_empty() {
            return Ok(());
        }
        let key = if liked { "likes" } else { "dislikes" };
        let opposite = if liked { "dislikes" } else { "likes" };
        let mut taste = self.taste_get()?;
        // A saved finding overrides an earlier dislike of the same tag, and
        // vice versa, so the profile never says both at once.
        let mut opposite_items: Vec<String> = taste
            .get(opposite)
            .and_then(|value| value.as_array())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        opposite_items.retain(|item| !tags.iter().any(|tag| tag == item));
        taste[opposite] = serde_json::json!(opposite_items);
        let mut items: Vec<String> = taste
            .get(key)
            .and_then(|value| value.as_array())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        for tag in tags {
            if items.iter().any(|item| item == &tag) {
                continue;
            }
            items.push(tag);
        }
        if items.len() > 40 {
            items.drain(0..items.len() - 40);
        }
        taste[key] = serde_json::json!(items);
        self.taste_set(taste)
    }

    pub fn taste_get(&self) -> Result<serde_json::Value> {
        let db = self.lock_db()?;
        let raw: Option<String> = db
            .query_row("SELECT v FROM kv WHERE k = 'agent_taste'", [], |row| row.get(0))
            .optional()?;
        Ok(raw
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| {
                serde_json::json!({ "likes": [], "dislikes": [], "notes": "" })
            }))
    }

    pub fn taste_set(&self, value: serde_json::Value) -> Result<()> {
        if !value.is_object() {
            bail!("口味必须是 JSON 对象");
        }
        let text = serde_json::to_string(&value)?;
        let db = self.lock_db()?;
        db.execute(
            "INSERT INTO kv (k, v) VALUES ('agent_taste', ?1) \
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![text],
        )?;
        Ok(())
    }

    fn taste_text(&self) -> String {
        self.taste_get()
            .ok()
            .and_then(|value| serde_json::to_string(&value).ok())
            .map(|text| clip(&text, 1_200))
            .unwrap_or_default()
    }

    fn active_loop(&self, config: EngineConfig, session: Arc<Session>) {
        let mut found = 0u32;
        while !self.active_cancel.load(Ordering::SeqCst) {
            self.active_set_note("正在找候选…");
            self.active_trace_note("正在找候选…");
            let candidates_started = Instant::now();
            let candidates = runtime().block_on(agent_tools::fetch_candidates(
                &session, "home", 0, 12,
            ));
            let candidates_ms = candidates_started.elapsed().as_millis() as u64;
            let videos = match candidates {
                Ok(list) => list.videos,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 120);
                    self.active_trace_tool(
                        "list_videos",
                        "推荐视频",
                        "failed",
                        reason.clone(),
                        serde_json::json!({ "source": "home", "limit": 12 }),
                        serde_json::json!({ "error": reason }),
                        candidates_ms,
                        0,
                    );
                    self.active_trace_mark("error", format!("找候选失败：{reason}"));
                    self.active_set_note(format!("找候选失败：{reason}"));
                    if !self.active_sleep(10) {
                        break;
                    }
                    continue;
                }
            };
            self.active_trace_note(format!("已找到 {} 条候选，正在挑选…", videos.len()));
            let mut picked = None;
            for video in &videos {
                if self.active_cancel.load(Ordering::SeqCst) {
                    break;
                }
                if self.is_watched(&video.bvid).unwrap_or(false)
                    || self.active_seen(&video.bvid)
                {
                    self.active_skipped.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                picked = Some(video.clone());
                break;
            }
            let Some(video) = picked else {
                self.active_trace_note("暂时没有新候选，稍后再试");
                self.active_set_note("暂时没有新候选，稍后再试");
                if !self.active_sleep(20) {
                    break;
                }
                continue;
            };
            self.mark_active_seen(&video.bvid);
            self.set_active_current(Some((video.bvid.clone(), video.title.clone())));
            self.active_trace_begin_video(&video, &videos, candidates_ms);
            self.active_set_note(format!("正在看《{}》…", clip(&video.title, 30)));
            let open_started = Instant::now();
            let opened = runtime().block_on(agent_tools::open_video(
                &session,
                &self.conclusion_gate,
                &video.bvid,
                30,
            ));
            let open_ms = open_started.elapsed().as_millis() as u64;
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 120);
                    self.active_trace_tool(
                        "open_video",
                        "视频信息",
                        "failed",
                        reason.clone(),
                        serde_json::json!({ "bvid": video.bvid }),
                        serde_json::json!({ "error": reason }),
                        open_ms,
                        0,
                    );
                    self.active_trace_mark("error", format!("读取失败：{reason}"));
                    self.active_skipped.fetch_add(1, Ordering::SeqCst);
                    self.active_set_note(format!("读取失败：{reason}"));
                    if !self.active_sleep(8) {
                        break;
                    }
                    continue;
                }
            };
            if let Ok(mut guard) = self.active_trace.lock() {
                if let Some(view) = guard.as_mut() {
                    view.set_video(
                        &opened.bvid,
                        &opened.title,
                        &opened.up_name,
                        &opened.cover,
                        opened.duration_s,
                    );
                    view.updated_at = now();
                }
            }
            self.active_trace_tool(
                "open_video",
                "视频信息",
                "ok",
                format!(
                    "{} · {} · 字幕 {} 句 · 评论 {} 条",
                    clip(&opened.title, 60),
                    mmss(opened.duration_s),
                    opened.cues.len(),
                    opened.comments.len()
                ),
                serde_json::json!({ "bvid": opened.bvid }),
                serde_json::json!({
                    "bvid": opened.bvid,
                    "title": opened.title,
                    "up_name": opened.up_name,
                    "duration": mmss(opened.duration_s),
                    "duration_s": opened.duration_s,
                    "view": opened.view,
                    "tname": opened.tname,
                    "desc": clip(&opened.desc, 600),
                    "comments_total": opened.comments_total,
                    "subtitle_cues": opened.cues.len(),
                }),
                open_ms,
                0,
            );
            self.active_trace_tool(
                "subtitles",
                "字幕",
                if opened.cues.is_empty() { "skipped" } else { "ok" },
                if opened.cues.is_empty() {
                    "无官方字幕".to_string()
                } else {
                    format!("{} 句官方字幕", opened.cues.len())
                },
                serde_json::json!({ "bvid": opened.bvid, "window_s": opened.duration_s }),
                serde_json::json!({
                    "count": opened.cues.len(),
                    "cues": opened.cues.iter().take(8).map(|cue| {
                        serde_json::json!({
                            "at": mmss(cue.start_s.max(0.0) as u64),
                            "text": clip(&cue.text, 200),
                        })
                    }).collect::<Vec<_>>(),
                }),
                0,
                0,
            );
            self.active_trace_tool(
                "comments",
                "评论",
                if opened.comments.is_empty() { "skipped" } else { "ok" },
                format!("{} 条热门评论", opened.comments.len()),
                serde_json::json!({ "bvid": opened.bvid, "sort": "hot", "limit": 30 }),
                serde_json::json!({
                    "count": opened.comments.len(),
                    "total": opened.comments_total,
                    "items": opened.comments.iter().take(5).map(|comment| {
                        serde_json::json!({
                            "user": comment.user,
                            "like": comment.like,
                            "text": clip(&comment.text, 300),
                        })
                    }).collect::<Vec<_>>(),
                }),
                0,
                0,
            );
            self.active_set_note("正在看弹幕反应…");
            self.active_trace_note("正在看弹幕反应…");
            let danmaku_started = Instant::now();
            let (peaks, peak_items) = self.active_danmaku_peaks(&session, &opened);
            let danmaku_ms = danmaku_started.elapsed().as_millis() as u64;
            self.active_trace_tool(
                "danmaku",
                "弹幕",
                if peak_items.is_empty() { "skipped" } else { "ok" },
                if peak_items.is_empty() {
                    "没有弹幕".to_string()
                } else {
                    format!("{} 个高能片段", peak_items.len())
                },
                serde_json::json!({ "bvid": opened.bvid, "window_s": 30 }),
                serde_json::json!({
                    "count": peak_items.len(),
                    "peaks": peak_items,
                }),
                danmaku_ms,
                0,
            );
            let taste = self.taste_text();
            let (system, user) = active_prompt(&opened, &taste, &peaks);
            self.active_trace_user_prompt(&user);
            self.active_set_note("正在提炼重点…");
            self.active_trace_note("正在提炼重点…");
            let think_id = self.active_trace_think_running(
                &config.model,
                "综合字幕、评论和弹幕判断是否值得看",
            );
            let ask_started = Instant::now();
            let asked =
                runtime().block_on(self.ask(&config, &config.model, &system, &user, 800));
            let ask_ms = ask_started.elapsed().as_millis() as u64;
            let asked = match asked {
                Ok(asked) => asked,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 160);
                    self.active_trace_think_done(
                        &think_id,
                        "failed",
                        reason.clone(),
                        String::new(),
                        ask_ms,
                        0,
                    );
                    self.active_trace_mark("error", format!("模型失败：{reason}"));
                    self.active_skipped.fetch_add(1, Ordering::SeqCst);
                    self.active_set_note(format!("模型失败：{reason}"));
                    if !self.active_sleep(8) {
                        break;
                    }
                    continue;
                }
            };
            self.active_usage_add(&asked);
            self.active_trace_think_done(
                &think_id,
                "ok",
                format!(
                    "输入 {} · 输出 {} · 缓存 {} tok",
                    asked.tokens_in, asked.tokens_out, asked.tokens_cached
                ),
                String::new(),
                ask_ms,
                asked.tokens_in.saturating_add(asked.tokens_out),
            );
            let Some(finding) = parse_active_finding(&asked.content, &opened) else {
                self.active_trace_tool(
                    "save_finding",
                    "收件箱",
                    "failed",
                    "模型没有返回结构化结果",
                    serde_json::json!({ "bvid": opened.bvid }),
                    serde_json::json!({ "error": "模型没有返回结构化结果" }),
                    0,
                    0,
                );
                self.active_trace_mark("error", "模型没有返回结构化结果");
                self.active_skipped.fetch_add(1, Ordering::SeqCst);
                self.active_set_note("模型没有返回结构化结果");
                if !self.active_sleep(8) {
                    break;
                }
                continue;
            };
            // The inbox is for things worth spending time on; negative verdicts
            // stay out of it instead of becoming noise the owner must clear.
            if finding.verdict == "不值得" || finding.score < 4.0 {
                self.active_trace_tool(
                    "save_finding",
                    "收件箱",
                    "skipped",
                    format!("跳过：{}", finding.one_line),
                    serde_json::json!({ "bvid": opened.bvid }),
                    serde_json::json!({
                        "score": finding.score,
                        "verdict": finding.verdict,
                        "one_line": finding.one_line,
                    }),
                    0,
                    0,
                );
                self.active_trace_mark("done", format!("跳过：{}", finding.one_line));
                self.active_skipped.fetch_add(1, Ordering::SeqCst);
                self.active_set_note(format!("跳过：{}", finding.one_line));
                self.publish();
                if !self.active_sleep(6) {
                    break;
                }
                continue;
            }
            match self.save_active_finding(&finding) {
                Ok(()) => {
                    self.active_trace_tool(
                        "save_finding",
                        "收件箱",
                        "ok",
                        "已放入发现收件箱",
                        serde_json::json!({ "bvid": opened.bvid }),
                        serde_json::json!({
                            "score": finding.score,
                            "verdict": finding.verdict,
                            "one_line": finding.one_line,
                            "why_you": finding.why_you,
                            "highlights": finding.highlights,
                            "best_segment": finding.best_segment,
                            "time_cost_min": finding.time_cost_min,
                            "risks": finding.risks,
                            "tags": finding.tags,
                        }),
                        0,
                        0,
                    );
                    self.active_trace_finding(&finding);
                    found = found.saturating_add(1);
                    self.active_found.store(found as u64, Ordering::SeqCst);
                    self.active_set_note(format!("发现：{}", finding.one_line));
                    self.publish();
                }
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 120);
                    self.active_trace_tool(
                        "save_finding",
                        "收件箱",
                        "failed",
                        reason.clone(),
                        serde_json::json!({ "bvid": opened.bvid }),
                        serde_json::json!({ "error": reason }),
                        0,
                        0,
                    );
                    self.active_trace_mark("error", format!("保存发现失败：{reason}"));
                    self.active_set_note(format!("保存发现失败：{reason}"));
                }
            }
            // Keep patrolling until the owner stops it. The pace comes from the
            // 养鱼 interval setting, with a floor so it stays low-frequency.
            let pace = (config.interval_ms / 1_000).clamp(60, 600);
            if !self.active_sleep(pace) {
                break;
            }
        }
        self.active_running.store(false, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                if view.state == "running" {
                    view.state = "cancelled".to_string();
                    view.note = "巡逻已停止".to_string();
                    view.updated_at = now();
                }
            }
        }
        self.active_set_note("巡逻已停止");
        self.publish();
    }

    /// One-shot counterpart to [`FishEngine::active_loop`]: walk the ranking
    /// from rank 1 down, analyse each video, and publish a Markdown report.
    fn active_ranking_loop(
        &self,
        config: EngineConfig,
        session: Arc<Session>,
        rid: i64,
        limit: usize,
        label: String,
    ) {
        let mut entries: Vec<RankingEntry> = Vec::new();
        let mut failures: Vec<(usize, String)> = Vec::new();
        let mut stopped = false;
        self.active_set_note("正在读取排行榜…");
        let videos = match runtime().block_on(session.ranking(rid)) {
            Ok(videos) => videos,
            Err(error) => {
                let reason = clip(&format!("{error:#}"), 160);
                self.active_set_note(format!("读取排行榜失败：{reason}"));
                self.active_running.store(false, Ordering::SeqCst);
                self.set_active_current(None);
                self.publish();
                return;
            }
        };
        let total = videos.len().min(limit);
        if total == 0 {
            self.active_set_note("排行榜没有可分析的视频");
            self.active_running.store(false, Ordering::SeqCst);
            self.publish();
            return;
        }
        let videos: Vec<_> = videos.into_iter().take(total).collect();
        for (index, video) in videos.iter().enumerate() {
            if self.active_cancel.load(Ordering::SeqCst) {
                stopped = true;
                break;
            }
            let rank = index + 1;
            self.set_active_current(Some((video.bvid.clone(), video.title.clone())));
            self.active_set_note(format!(
                "第 {rank}/{total} 个：读取《{}》…",
                clip(&video.title, 24)
            ));
            self.publish();
            let opened = match runtime().block_on(agent_tools::open_video(
                &session,
                &self.conclusion_gate,
                &video.bvid,
                24,
            )) {
                Ok(opened) => opened,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 120);
                    failures.push((rank, format!("{}：{reason}", clip(&video.title, 40))));
                    self.active_skipped.fetch_add(1, Ordering::SeqCst);
                    self.active_set_note(format!("第 {rank}/{total} 个读取失败：{reason}"));
                    self.publish();
                    continue;
                }
            };
            if self.active_cancel.load(Ordering::SeqCst) {
                stopped = true;
                break;
            }
            self.active_set_note(format!("第 {rank}/{total} 个：看弹幕和评论…"));
            self.publish();
            let (peaks, _) = self.active_danmaku_peaks(&session, &opened);
            if self.active_cancel.load(Ordering::SeqCst) {
                stopped = true;
                break;
            }
            let (system, user) = ranking_prompt(&opened, &peaks, rank, total);
            self.active_set_note(format!("第 {rank}/{total} 个：提炼哪里好看…"));
            self.publish();
            let asked =
                match runtime().block_on(self.ask(&config, &config.model, &system, &user, 800)) {
                Ok(asked) => asked,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 120);
                    failures.push((rank, format!("{}：{reason}", clip(&video.title, 40))));
                    self.active_skipped.fetch_add(1, Ordering::SeqCst);
                    self.active_set_note(format!("第 {rank}/{total} 个模型失败：{reason}"));
                    self.publish();
                    continue;
                }
            };
            self.active_usage_add(&asked);
            let Some(finding) = parse_active_finding(&asked.content, &opened) else {
                failures.push((
                    rank,
                    format!("{}：模型没有返回结构化结果", clip(&video.title, 40)),
                ));
                self.active_skipped.fetch_add(1, Ordering::SeqCst);
                self.active_set_note(format!("第 {rank}/{total} 个：模型没有返回结构化结果"));
                self.publish();
                continue;
            };
            entries.push(RankingEntry {
                rank,
                duration_s: opened.duration_s,
                view: opened.view,
                finding,
            });
            self.active_found.store(entries.len() as u64, Ordering::SeqCst);
            let report = self.ranking_report(
                &label,
                total,
                &config.model,
                &self.active_usage_snapshot(),
                &entries,
                &failures,
                false,
            );
            if let Ok(mut slot) = self.active_report.lock() {
                *slot = Some(report);
            }
            self.active_set_note(format!("已完成 {}/{}", entries.len(), total));
            self.publish();
        }
        let usage = self.active_usage_snapshot();
        let report = self.ranking_report(
            &label,
            total,
            &config.model,
            &usage,
            &entries,
            &failures,
            stopped,
        );
        if let Ok(mut slot) = self.active_report.lock() {
            *slot = Some(report);
        }
        self.active_running.store(false, Ordering::SeqCst);
        self.set_active_current(None);
        if let Ok(mut trace) = self.active_trace.lock() {
            if let Some(view) = trace.as_mut() {
                view.state = if stopped { "cancelled" } else { "done" }.to_string();
                view.note = if stopped {
                    format!("已停止，完成 {}/{}", entries.len(), total)
                } else {
                    format!("报告完成：{}/{} 个视频", entries.len(), total)
                };
                view.updated_at = now();
            }
        }
        self.active_set_note(if stopped {
            format!("已停止，完成 {}/{}", entries.len(), total)
        } else {
            format!("报告完成：{}/{} 个视频", entries.len(), total)
        });
        self.publish();
    }

    /// One owner-provided BV: read the video, gather evidence, ask the model,
    /// and keep the whole transcript for the 主动 page.
    fn active_video_fast_loop(&self, config: EngineConfig, session: Arc<Session>, bvid: String) {
        let open_started = Instant::now();
        self.set_active_current(Some((bvid.clone(), String::new())));
        self.active_set_note("快速分析：读取视频信息…");
        self.active_trace_note("快速分析：读取视频信息…");
        self.publish();
        let opened = match runtime().block_on(agent_tools::open_video(
            &session,
            &self.conclusion_gate,
            &bvid,
            30,
        )) {
            Ok(opened) => opened,
            Err(error) => {
                let reason = clip(&format!("{error:#}"), 240);
                let ms = open_started.elapsed().as_millis() as u64;
                self.active_trace_tool(
                    "open_video",
                    "视频信息",
                    "failed",
                    reason.clone(),
                    serde_json::json!({ "bvid": bvid }),
                    serde_json::json!({ "error": reason }),
                    ms,
                    0,
                );
                self.active_trace_mark("error", format!("读取失败：{reason}"));
                self.finish_active_video_error(
                    "fast",
                    &bvid,
                    &format!("读取视频信息失败：{reason}"),
                );
                return;
            }
        };
        let open_ms = open_started.elapsed().as_millis() as u64;
        self.set_active_current(Some((bvid.clone(), opened.title.clone())));
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.set_video(
                    &opened.bvid,
                    &opened.title,
                    &opened.up_name,
                    &opened.cover,
                    opened.duration_s,
                );
                view.note = format!("快速分析《{}》…", clip(&opened.title, 30));
                view.updated_at = now();
            }
        }
        self.active_trace_tool(
            "open_video",
            "视频信息",
            "ok",
            format!(
                "{} · {} · 字幕 {} 句 · 评论 {} 条",
                clip(&opened.title, 60),
                mmss(opened.duration_s),
                opened.cues.len(),
                opened.comments.len()
            ),
            serde_json::json!({ "bvid": opened.bvid }),
            serde_json::json!({
                "bvid": opened.bvid,
                "title": opened.title,
                "up_name": opened.up_name,
                "duration": mmss(opened.duration_s),
                "duration_s": opened.duration_s,
                "view": opened.view,
                "tname": opened.tname,
                "desc": clip(&opened.desc, 600),
                "comments_total": opened.comments_total,
                "subtitle_cues": opened.cues.len(),
            }),
            open_ms,
            0,
        );
        self.active_trace_tool(
            "subtitles",
            "字幕",
            if opened.cues.is_empty() { "skipped" } else { "ok" },
            if opened.cues.is_empty() {
                "无官方字幕".to_string()
            } else {
                format!("{} 句官方字幕", opened.cues.len())
            },
            serde_json::json!({ "bvid": opened.bvid, "window_s": opened.duration_s }),
            serde_json::json!({
                "count": opened.cues.len(),
                "cues": opened.cues.iter().take(8).map(|cue| {
                    serde_json::json!({
                        "at": mmss(cue.start_s.max(0.0) as u64),
                        "text": clip(&cue.text, 200),
                    })
                }).collect::<Vec<_>>(),
            }),
            0,
            0,
        );
        self.active_trace_tool(
            "comments",
            "评论",
            if opened.comments.is_empty() { "skipped" } else { "ok" },
            format!("{} 条热门评论", opened.comments.len()),
            serde_json::json!({ "bvid": opened.bvid, "sort": "hot", "limit": 30 }),
            serde_json::json!({
                "count": opened.comments.len(),
                "total": opened.comments_total,
                "items": opened.comments.iter().take(5).map(|comment| {
                    serde_json::json!({
                        "user": comment.user,
                        "like": comment.like,
                        "text": clip(&comment.text, 300),
                    })
                }).collect::<Vec<_>>(),
            }),
            0,
            0,
        );
        self.active_set_note("快速分析：合并弹幕材料…");
        self.active_trace_note("快速分析：合并弹幕材料…");
        self.publish();
        let danmaku_started = Instant::now();
        let (peaks, peak_items) = self.active_danmaku_peaks(&session, &opened);
        let peak_count = peak_items.len();
        let danmaku_ms = danmaku_started.elapsed().as_millis() as u64;
        self.active_trace_tool(
            "danmaku",
            "弹幕",
            if peak_items.is_empty() { "skipped" } else { "ok" },
            if peak_items.is_empty() {
                "没有弹幕".to_string()
            } else {
                format!("{} 个高能片段", peak_items.len())
            },
            serde_json::json!({ "bvid": opened.bvid, "window_s": 30 }),
            serde_json::json!({
                "count": peak_count,
                "peaks": peak_items,
            }),
            danmaku_ms,
            0,
        );
        let (system, user) = fast_video_prompt(&opened, &peaks);
        self.active_trace_user_prompt(&user);
        self.active_set_note("快速分析：一次模型总结…");
        self.active_trace_note("快速分析：一次模型总结…");
        self.publish();
        let think_id = self.active_trace_think_running(
            &config.model,
            "字幕 + 评论 + 弹幕，一次生成时间推荐",
        );
        let ask_started = Instant::now();
        let asked = match runtime().block_on(self.ask(
            &config,
            &config.model,
            &system,
            &user,
            6_000,
        )) {
            Ok(asked) => asked,
            Err(error) => {
                let reason = clip(&format!("{error:#}"), 240);
                let ask_ms = ask_started.elapsed().as_millis() as u64;
                self.active_trace_think_done(
                    &think_id,
                    "failed",
                    reason.clone(),
                    String::new(),
                    ask_ms,
                    0,
                );
                self.active_trace_tool(
                    "analysis",
                    "模型分析",
                    "failed",
                    reason.clone(),
                    serde_json::json!({ "bvid": opened.bvid }),
                    serde_json::json!({ "error": reason }),
                    ask_ms,
                    0,
                );
                self.active_trace_mark("error", format!("模型失败：{reason}"));
                self.finish_active_video_error("fast", &opened.bvid, &format!("模型调用失败：{reason}"));
                return;
            }
        };
        let ask_ms = ask_started.elapsed().as_millis() as u64;
        self.active_usage_add(&asked);
        let tokens = asked.tokens_in.saturating_add(asked.tokens_out);
        let thought = if asked.reasoning.trim().is_empty() {
            format!(
                "模型没有返回 reasoning，下面是原始结构化输出：\n\n{}",
                clip(&asked.content, 12_000)
            )
        } else {
            asked.reasoning.clone()
        };
        self.active_trace_think_done(
            &think_id,
            "ok",
            format!(
                "输入 {} · 输出 {} · 缓存 {} tok",
                asked.tokens_in, asked.tokens_out, asked.tokens_cached
            ),
            thought,
            ask_ms,
            tokens,
        );
        let Some(mut finding) = parse_active_finding(&asked.content, &opened) else {
            let reason = "模型没有返回结构化结果";
            self.active_trace_tool(
                "analysis",
                "模型分析",
                "failed",
                reason,
                serde_json::json!({ "bvid": opened.bvid }),
                serde_json::json!({ "raw": clip(&asked.content, 4_000) }),
                0,
                0,
            );
            self.active_trace_mark("error", reason);
            self.finish_active_video_error("fast", &opened.bvid, reason);
            return;
        };
        if !material_has_time_anchor(&opened, peak_count, 0) {
            finding.highlights.clear();
            finding.best_segment.clear();
            finding.time_cost_min = 0;
        }
        self.active_trace_finding(&finding);
        let report = format_video_report(&opened.bvid, &opened, &finding, peak_count, 0);
        let state = if finding.highlights.is_empty() {
            "empty"
        } else {
            "done"
        };
        let _ = self.save_active_run(
            "fast",
            &opened.bvid,
            Some(&opened),
            Some(&finding),
            &report,
            state,
        );
        if let Ok(mut slot) = self.active_report.lock() {
            *slot = Some(report);
        }
        self.active_found.store(1, Ordering::SeqCst);
        self.active_running.store(false, Ordering::SeqCst);
        self.set_active_current(None);
        self.active_set_note(if state == "empty" {
            "材料不足，已保存空时间列表"
        } else {
            "快速分析完成"
        });
        self.publish();
    }

    fn active_video_loop(&self, config: EngineConfig, session: Arc<Session>, bvid: String) {
        let system = ACTIVE_AGENT_SYSTEM_PROMPT.to_string();
        let user = format!(
            "## 用户请求\n分析这个视频（{bvid}）。\n\
             按讲解逻辑单元拆分，每段给时间范围、核心内容、0-10 分和理由；\
             时间段可以不连续，跳过寒暄、广告、重复和空镜。\
             材料不足时不要编造时间点，units 返回空数组；完成后必须调用 submit_report。\n\
             建议先调用 open_video 打开视频，再根据看到的材料自己决定用哪些工具。\n"
        );
        self.set_active_current(Some((bvid.clone(), String::new())));
        self.active_set_note("Agent 准备中…");
        self.active_trace_note("Agent 准备中…");
        self.active_trace_user_prompt(&user);
        self.publish();

        let work_dir = std::env::temp_dir().join("o11a1-fish-active");
        let _ = std::fs::remove_dir_all(&work_dir);
        if let Err(error) = std::fs::create_dir_all(&work_dir) {
            let reason = format!("创建 Agent 工作目录失败：{error}");
            self.active_trace_mark("error", reason.clone());
            self.finish_active_video_error("agent", &bvid, &reason);
            return;
        }
        let mut state = AgentRunState {
            opened: None,
            movie: None,
            work_dir,
            clip_count: 0,
            clips: Vec::new(),
            network_bytes: 0,
            system_prompt: system.clone(),
            user_prompt: user.clone(),
            total_in: 0,
            total_out: 0,
            rate: None,
            no_candidates: false,
            // In watch mode open_video also fetches hot comments; the agent can
            // still ask for more with the comments tool.
            chat: false,
        };
        let mut messages: Vec<serde_json::Value> = vec![
            serde_json::json!({ "role": "system", "content": system }),
            serde_json::json!({ "role": "user", "content": user }),
        ];
        let tools = agent_tools::active_tool_definitions();
        let gateway_session = opencode_session("active");
        let max_turns = 16usize;
        let mut finding: Option<ActiveFinding> = None;
        let mut peak_count = 0usize;
        let mut danmaku_windows = 0usize;
        let mut submitted = false;

        for turn in 0..max_turns {
            if self.active_cancel.load(Ordering::SeqCst) {
                self.active_trace_mark("cancelled", "已停止");
                self.active_running.store(false, Ordering::SeqCst);
                self.set_active_current(None);
                self.active_set_note("已停止");
                self.publish();
                return;
            }
            let note = format!("Agent 第 {} 轮思考…", turn + 1);
            self.active_set_note(note.clone());
            self.active_trace_note(note);
            self.publish();

            let think_id = self.active_trace_think_running(
                &config.model,
                &format!("第 {} 轮 · 选择工具", turn + 1),
            );
            let ask_started = Instant::now();
            let asked = match runtime().block_on(self.ask_agent_with_retry(
                &config,
                &messages,
                &tools,
                &gateway_session,
            )) {
                Ok(asked) => asked,
                Err(error) => {
                    let reason = clip(&format!("{error:#}"), 240);
                    let ask_ms = ask_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    self.active_trace_think_done(
                        &think_id,
                        "failed",
                        reason.clone(),
                        String::new(),
                        ask_ms,
                        0,
                    );
                    self.active_trace_tool(
                        "analysis",
                        "模型分析",
                        "failed",
                        reason.clone(),
                        serde_json::json!({ "bvid": bvid }),
                        serde_json::json!({ "error": reason }),
                        ask_ms,
                        0,
                    );
                    self.active_trace_mark("error", format!("模型失败：{reason}"));
                    self.finish_active_video_error(
                        "agent",
                        &bvid,
                        &format!("模型调用失败：{reason}"),
                    );
                    return;
                }
            };
            if self.active_cancel.load(Ordering::SeqCst) {
                self.active_trace_mark("cancelled", "已停止");
                self.active_running.store(false, Ordering::SeqCst);
                self.set_active_current(None);
                self.active_set_note("已停止");
                self.publish();
                return;
            }
            let ask_ms = ask_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            self.active_usage_add_agent(&asked);
            let tokens = asked.tokens_in.saturating_add(asked.tokens_out);
            let thought = match (asked.reasoning.trim(), asked.content.trim()) {
                ("", "") => String::new(),
                (reasoning, "") => reasoning.to_string(),
                ("", content) => content.to_string(),
                (reasoning, content) => format!("{reasoning}\n\n{content}"),
            };
            let call_names = asked
                .tool_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let detail = if call_names.is_empty() {
                let preview = clip(&collapse_ws(&thought), 180);
                if preview.is_empty() {
                    "没有工具调用".to_string()
                } else {
                    preview
                }
            } else {
                format!("第 {} 轮 · 调用 {}", turn + 1, call_names)
            };
            self.active_trace_think_done(
                &think_id,
                "ok",
                detail,
                clip(&thought, 12_000),
                ask_ms,
                tokens,
            );

            let mut assistant = serde_json::json!({
                "role": "assistant",
                "content": asked.content,
            });
            if !asked.tool_calls.is_empty() {
                assistant["tool_calls"] = serde_json::Value::Array(
                    asked
                        .tool_calls
                        .iter()
                        .map(|call| {
                            serde_json::json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments,
                                }
                            })
                        })
                        .collect(),
                );
            }
            messages.push(assistant);

            if asked.tool_calls.is_empty() {
                // A plain-text turn is not the finish line. Accept a full JSON
                // object as a fallback, otherwise ask for the tool.
                let parsed = state
                    .opened
                    .as_ref()
                    .and_then(|opened| parse_active_finding(&asked.content, opened));
                if let Some(parsed) = parsed {
                    finding = Some(parsed);
                    break;
                }
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": "还没有提交报告。请继续用工具补齐证据，完成后调用 submit_report；不要用普通文本结束。"
                }));
                continue;
            }

            let mut image_messages: Vec<serde_json::Value> = Vec::new();
            for call in &asked.tool_calls {
                if self.active_cancel.load(Ordering::SeqCst) {
                    self.active_trace_mark("cancelled", "已停止");
                    self.active_running.store(false, Ordering::SeqCst);
                    self.set_active_current(None);
                    self.active_set_note("已停止");
                    self.publish();
                    return;
                }
                let args_value = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .unwrap_or_else(|_| serde_json::json!({ "raw": call.arguments }));
                if call.name == "submit_report" {
                    let parsed = state.opened.as_ref().and_then(|opened| {
                        let raw = serde_json::to_string(&args_value).unwrap_or_default();
                        parse_active_finding(&raw, opened)
                    });
                    match parsed {
                        Some(parsed) => {
                            self.active_trace_tool(
                                "submit_report",
                                "提交报告",
                                "ok",
                                format!("{} 段 · {:.1} 分", parsed.highlights.len(), parsed.score),
                                args_value.clone(),
                                args_value,
                                0,
                                0,
                            );
                            finding = Some(parsed);
                            submitted = true;
                            break;
                        }
                        None => {
                            let reason = if state.opened.is_none() {
                                "先调用 open_video 打开视频，再提交报告"
                            } else {
                                "submit_report 缺少 one_line 或 JSON 格式不正确"
                            };
                            self.active_trace_tool(
                                "submit_report",
                                "提交报告",
                                "failed",
                                reason,
                                args_value,
                                serde_json::json!({ "error": reason }),
                                0,
                                0,
                            );
                            messages.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": call.id,
                                "content": serde_json::json!({ "error": reason }).to_string(),
                            }));
                            continue;
                        }
                    }
                }
                let label = agent_tools::tool_label(&call.name);
                let tool_started = Instant::now();
                let outcome = self.execute_agent_tool(&config, &session, &mut state, call, "");
                let tool_ms = tool_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match outcome {
                    Ok(out) => {
                        state.network_bytes = state.network_bytes.saturating_add(out.bytes);
                        if call.name == "video_peaks" {
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&out.output)
                            {
                                let count = value
                                    .get("peaks")
                                    .and_then(|value| value.as_array())
                                    .map(|items| items.len())
                                    .unwrap_or(0);
                                peak_count = peak_count.max(count);
                            }
                        } else if call.name == "danmaku" {
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&out.output)
                            {
                                let count = value
                                    .get("count")
                                    .and_then(|value| value.as_u64())
                                    .unwrap_or(0);
                                if count > 0 {
                                    danmaku_windows += 1;
                                }
                            }
                        }
                        if call.name == "open_video" {
                            if let Some(opened) = state.opened.as_ref() {
                                self.set_active_current(Some((
                                    opened.bvid.clone(),
                                    opened.title.clone(),
                                )));
                                if let Ok(mut guard) = self.active_trace.lock() {
                                    if let Some(view) = guard.as_mut() {
                                        view.set_video(
                                            &opened.bvid,
                                            &opened.title,
                                            &opened.up_name,
                                            &opened.cover,
                                            opened.duration_s,
                                        );
                                        view.note =
                                            format!("正在分析《{}》…", clip(&opened.title, 30));
                                        view.updated_at = now();
                                    }
                                }
                            }
                        }
                        let output_value = serde_json::from_str::<serde_json::Value>(&out.output)
                            .unwrap_or_else(|_| serde_json::json!({ "raw": out.output }));
                        self.active_trace_tool(
                            &call.name,
                            label,
                            "ok",
                            out.summary.clone(),
                            args_value,
                            output_value,
                            tool_ms,
                            0,
                        );
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": clip(&out.content, 20_000),
                        }));
                        if !out.images.is_empty() {
                            let mut parts = vec![serde_json::json!({
                                "type": "text",
                                "text": format!(
                                    "{} 的画面拼图（{} 张，按时间顺序，左上角是时间戳）。",
                                    label,
                                    out.images.len()
                                ),
                            })];
                            for image in &out.images {
                                if let Ok(data) = self.agent_image_data_url(&image.key) {
                                    parts.push(serde_json::json!({
                                        "type": "image_url",
                                        "image_url": { "url": data, "detail": "high" }
                                    }));
                                }
                            }
                            image_messages
                                .push(serde_json::json!({ "role": "user", "content": parts }));
                        }
                    }
                    Err(error) => {
                        let mut message = format!("{error:#}");
                        if call.name == "watch_clip" && message.contains("403") {
                            message.push_str(
                                "\n\n提示：这个视频的 CDN 拒绝抽帧（403）。不要重复调用 watch_clip；改用字幕、评论、弹幕，或直接 submit_report 说明材料不足。",
                            );
                        }
                        self.active_trace_tool(
                            &call.name,
                            label,
                            "failed",
                            clip(&message, 240),
                            args_value,
                            serde_json::json!({ "error": message }),
                            tool_ms,
                            0,
                        );
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": serde_json::json!({ "error": message }).to_string(),
                        }));
                    }
                }
            }
            messages.extend(image_messages);
            compact_image_messages(&mut messages);
            if submitted {
                break;
            }
        }

        let Some(mut finding) = finding else {
            let reason = format!("Agent 没有在 {max_turns} 轮内提交报告");
            self.active_trace_tool(
                "analysis",
                "模型分析",
                "failed",
                reason.clone(),
                serde_json::json!({ "bvid": bvid }),
                serde_json::json!({ "error": reason }),
                0,
                0,
            );
            self.active_trace_mark("error", reason.clone());
            self.finish_active_video_error("agent", &bvid, &reason);
            return;
        };
        let Some(opened) = state.opened.as_ref() else {
            let reason = "Agent 没有打开视频";
            self.active_trace_mark("error", reason);
            self.finish_active_video_error("agent", &bvid, reason);
            return;
        };
        let effective_peak_count = peak_count.max(danmaku_windows);
        let clip_count = state.clips.len();
        if !material_has_time_anchor(opened, effective_peak_count, clip_count) {
            finding.highlights.clear();
            finding.best_segment.clear();
            finding.time_cost_min = 0;
        }
        self.active_trace_finding(&finding);
        let report = format_video_report(
            &opened.bvid,
            opened,
            &finding,
            effective_peak_count,
            clip_count,
        );
        let state = if finding.highlights.is_empty() {
            "empty"
        } else {
            "done"
        };
        let _ = self.save_active_run(
            "agent",
            &opened.bvid,
            Some(opened),
            Some(&finding),
            &report,
            state,
        );
        if let Ok(mut slot) = self.active_report.lock() {
            *slot = Some(report);
        }
        self.active_found.store(1, Ordering::SeqCst);
        self.active_running.store(false, Ordering::SeqCst);
        self.set_active_current(None);
        self.active_set_note(if state == "empty" {
            "材料不足，已保存空时间列表"
        } else {
            "进阶分析完成"
        });
        self.publish();
    }

    fn finish_active_video_error(&self, mode: &str, bvid: &str, reason: &str) {
        let report = format!(
            "# {} · 分析失败\n\n- 错误：{}\n",
            bvid.trim(),
            reason.trim()
        );
        let _ = self.save_active_run(mode, bvid, None, None, &report, "error");
        if let Ok(mut slot) = self.active_report.lock() {
            *slot = Some(report);
        }
        self.active_running.store(false, Ordering::SeqCst);
        self.set_active_current(None);
        self.active_set_note(format!("分析失败：{}", clip(reason, 60)));
        self.publish();
    }

    fn active_usage_snapshot(&self) -> ActiveUsage {
        self.active_usage
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Format the one-shot 热门分析 report. The per-video JSON is already
    /// structured; this only lays it out, so no second model call is needed.
    fn ranking_report(
        &self,
        label: &str,
        total: usize,
        model: &str,
        usage: &ActiveUsage,
        entries: &[RankingEntry],
        failures: &[(usize, String)],
        stopped: bool,
    ) -> String {
        let mut out = String::new();
        let framed = |title: &str| -> String {
            let title = title.trim();
            if title.is_empty() {
                "未命名视频".to_string()
            } else if title.starts_with('《') {
                title.to_string()
            } else {
                format!("《{title}》")
            }
        };
        let (year, month, day) = civil_from_day((now() + local_offset()).div_euclid(86_400));
        out.push_str(&format!("# {label} · 前 {total} 个视频分析\n\n"));
        out.push_str(&format!("- 生成：{year:04}-{month:02}-{day:02}\n"));
        out.push_str(&format!("- 模型：{model}\n"));
        out.push_str(&format!(
            "- 用量：输入 {} · 输出 {} · 缓存 {} tokens · 约 ¥{:.2}\n",
            usage.tokens_in, usage.tokens_out, usage.tokens_cached, usage.cost_cny
        ));
        if stopped {
            out.push_str("- 状态：已手动停止，以下为已完成部分\n");
        }
        out.push_str("\n## 总览\n");
        if entries.is_empty() {
            out.push_str("暂无完成的视频。\n");
        }
        for entry in entries {
            out.push_str(&format!(
                "{}. {} · {:.1}/10 · {}\n",
                entry.rank,
                framed(&entry.finding.title),
                entry.finding.score,
                entry.finding.one_line
            ));
        }
        out.push('\n');
        for entry in entries {
            let finding = &entry.finding;
            let view = entry.view;
            let view_text = if view >= 100_000_000 {
                format!("{:.1}亿", view as f64 / 100_000_000.0)
            } else if view >= 10_000 {
                format!("{:.1}万", view as f64 / 10_000.0)
            } else {
                view.to_string()
            };
            out.push_str(&format!("## {} · {}\n", entry.rank, framed(&finding.title)));
            out.push_str(&format!(
                "- UP：{} · 时长：{} · 播放：{}\n",
                finding.up_name,
                mmss(entry.duration_s),
                view_text
            ));
            out.push_str(&format!(
                "- 结论：{}（{:.1}/10 · {}）\n",
                finding.one_line, finding.score, finding.verdict
            ));
            if !finding.why_you.trim().is_empty() {
                out.push_str(&format!("- 适合：{}\n", finding.why_you.trim()));
            }
            if !finding.highlights.is_empty() {
                out.push_str("- 哪里好看：\n");
                for highlight in &finding.highlights {
                    let at = if highlight.at.trim().is_empty() {
                        String::new()
                    } else {
                        format!("{} · ", highlight.at.trim())
                    };
                    out.push_str(&format!(
                        "  - {}{} —— {}\n",
                        at, highlight.title, highlight.why
                    ));
                }
            }
            if !finding.best_segment.trim().is_empty() {
                out.push_str(&format!("- 最佳片段：{}\n", finding.best_segment.trim()));
            }
            if !finding.tags.is_empty() {
                out.push_str(&format!("- 标签：{}\n", finding.tags.join(" / ")));
            }
            if !finding.risks.is_empty() {
                out.push_str(&format!("- 风险：{}\n", finding.risks.join("；")));
            }
            out.push('\n');
        }
        if !failures.is_empty() {
            out.push_str("## 未完成\n");
            for (rank, reason) in failures {
                out.push_str(&format!("- 第 {rank} 个：{reason}\n"));
            }
        }
        out
    }

    /// Top danmaku bursts across the whole video: prompt-ready text plus the
    /// structured rows the trace panel shows. These give the patrol audience
    /// evidence the uploader's own metadata cannot.
    fn active_danmaku_peaks(
        &self,
        session: &Session,
        opened: &OpenedVideo,
    ) -> (String, Vec<serde_json::Value>) {
        if opened.cid == 0 || opened.duration_s == 0 {
            return (String::new(), Vec::new());
        }
        let rows = runtime().block_on(session.danmaku_range(
            opened.cid,
            0,
            opened.duration_s,
        ));
        if rows.is_empty() {
            return (String::new(), Vec::new());
        }
        let window_s = 30u64;
        let mut buckets: HashMap<u64, (usize, Vec<String>)> = HashMap::new();
        for item in rows {
            let bucket = (item.progress_ms as u64 / 1000) / window_s;
            let entry = buckets.entry(bucket).or_insert((0, Vec::new()));
            entry.0 += 1;
            if entry.1.len() < 4 {
                let text = clip(item.text.trim(), 60);
                if !text.is_empty() && !entry.1.iter().any(|existing| existing == &text) {
                    entry.1.push(text);
                }
            }
        }
        let mut peaks: Vec<(u64, usize, Vec<String>)> = buckets
            .into_iter()
            .map(|(bucket, (count, samples))| (bucket, count, samples))
            .collect();
        peaks.sort_by(|a, b| b.1.cmp(&a.1));
        let peaks: Vec<_> = peaks.into_iter().take(6).collect();
        let text = peaks
            .iter()
            .map(|(bucket, count, samples)| {
                let start = bucket * window_s;
                format!(
                    "- {}–{}（{} 条）：{}\n",
                    mmss(start),
                    mmss((start + window_s).min(opened.duration_s)),
                    count,
                    samples.join("；")
                )
            })
            .collect();
        let items = peaks
            .iter()
            .map(|(bucket, count, samples)| {
                let start = bucket * window_s;
                serde_json::json!({
                    "at": format!("{}–{}", mmss(start), mmss((start + window_s).min(opened.duration_s))),
                    "start_s": start,
                    "danmaku_count": count,
                    "samples": samples,
                })
            })
            .collect();
        (text, items)
    }

    fn active_sleep(&self, secs: u64) -> bool {
        for _ in 0..secs.saturating_mul(10) {
            if self.active_cancel.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    fn active_set_note(&self, note: impl Into<String>) {
        if let Ok(mut slot) = self.active_note.lock() {
            *slot = note.into();
        }
        self.publish();
    }

    fn set_active_current(&self, value: Option<(String, String)>) {
        if let Ok(mut slot) = self.active_current.lock() {
            *slot = value;
        }
    }

    /// Start a fresh transcript for the next candidate, keeping the run's
    /// system prompt and model. Candidate rows are part of the transcript so
    /// the panel shows what the patrol chose from before it opened anything.
    fn active_trace_begin_video(
        &self,
        video: &Candidate,
        candidates: &[Candidate],
        candidates_ms: u64,
    ) {
        if let Ok(mut guard) = self.active_trace.lock() {
            let Some(view) = guard.as_mut() else {
                return;
            };
            view.state = "running".to_string();
            view.steps.clear();
            view.reply = None;
            view.user_prompt.clear();
            view.note = format!("正在看《{}》…", clip(&video.title, 30));
            view.set_video(
                &video.bvid,
                &video.title,
                &video.up_name,
                "",
                video.duration_s,
            );
            view.updated_at = now();
        }
        let items: Vec<serde_json::Value> = candidates
            .iter()
            .take(20)
            .map(|item| {
                serde_json::json!({
                    "bvid": item.bvid,
                    "title": clip(&item.title, 120),
                    "up_name": item.up_name,
                    "duration_s": item.duration_s,
                    "view": item.view,
                })
            })
            .collect();
        self.active_trace_tool(
            "list_videos",
            "推荐视频",
            "ok",
            format!("首页推荐 · {} 条候选", items.len()),
            serde_json::json!({ "source": "home", "limit": 12 }),
            serde_json::json!({
                "label": "首页推荐",
                "count": items.len(),
                "videos": items,
            }),
            candidates_ms,
            0,
        );
    }

    /// Append one tool row to the patrol transcript.
    #[allow(clippy::too_many_arguments)]
    fn active_trace_tool(
        &self,
        tool: &str,
        title: &str,
        state: &str,
        detail: impl Into<String>,
        arguments: serde_json::Value,
        output: serde_json::Value,
        ms: u64,
        tokens: u64,
    ) {
        let Ok(mut guard) = self.active_trace.lock() else {
            return;
        };
        let Some(view) = guard.as_mut() else {
            return;
        };
        let id = view.next_step_id(tool);
        view.push_step(AgentStepView {
            id,
            kind: "tool".to_string(),
            title: title.to_string(),
            meta: match state {
                "ok" => "完成".to_string(),
                "skipped" => "跳过".to_string(),
                "failed" => "失败".to_string(),
                _ => "运行中".to_string(),
            },
            state: state.to_string(),
            detail: detail.into(),
            arguments: serde_json::to_string_pretty(&arguments).unwrap_or_default(),
            output: serde_json::to_string_pretty(&output).unwrap_or_default(),
            tool: tool.to_string(),
            ms,
            tokens,
            ..AgentStepView::default()
        });
    }

    /// Push the model row before the call so the panel can show it running;
    /// [`Self::active_trace_think_done`] fills in tokens and duration.
    fn active_trace_think_running(&self, model: &str, detail: &str) -> String {
        let Ok(mut guard) = self.active_trace.lock() else {
            return String::new();
        };
        let Some(view) = guard.as_mut() else {
            return String::new();
        };
        let id = view.next_step_id("think");
        view.push_step(AgentStepView {
            id: id.clone(),
            kind: "thinking".to_string(),
            title: "模型判断".to_string(),
            meta: model.to_string(),
            state: "running".to_string(),
            detail: detail.to_string(),
            tool: "deepseek".to_string(),
            ..AgentStepView::default()
        });
        id
    }

    fn active_trace_think_done(
        &self,
        id: &str,
        state: &str,
        detail: impl Into<String>,
        thinking: impl Into<String>,
        ms: u64,
        tokens: u64,
    ) {
        let Ok(mut guard) = self.active_trace.lock() else {
            return;
        };
        let Some(view) = guard.as_mut() else {
            return;
        };
        if let Some(step) = view.steps.iter_mut().find(|step| step.id == id) {
            step.state = state.to_string();
            step.meta = view.model.clone();
            step.detail = detail.into();
            step.thinking = thinking.into();
            step.ms = ms;
            step.tokens = tokens;
        }
        view.updated_at = now();
    }

    fn active_trace_note(&self, note: impl Into<String>) {
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.note = note.into();
                view.updated_at = now();
            }
        }
    }

    fn active_trace_user_prompt(&self, text: &str) {
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.user_prompt = text.to_string();
                view.updated_at = now();
            }
        }
    }

    /// Close the current transcript with the parsed finding as a chat reply.
    fn active_trace_finding(&self, finding: &ActiveFinding) {
        let mut reply = format!("**{}**\n\n{}", finding.verdict, finding.one_line);
        if !finding.dimensions.is_empty() {
            let dimensions = finding
                .dimensions
                .iter()
                .map(|dimension| {
                    format!("{} {:.1}/10", dimension.name.trim(), dimension.score)
                })
                .collect::<Vec<_>>()
                .join(" · ");
            reply.push_str(&format!("\n\n维度：{dimensions}"));
        }
        if !finding.why_you.trim().is_empty() {
            reply.push_str("\n\n");
            reply.push_str(finding.why_you.trim());
        }
        let has_units = finding
            .highlights
            .iter()
            .any(|point| !point.summary.trim().is_empty() || point.score > 0.0);
        if has_units {
            reply.push_str("\n\n**分段**\n");
            for point in &finding.highlights {
                let at = if point.at.trim().is_empty() {
                    String::new()
                } else {
                    format!("`{}` ", point.at.trim())
                };
                let score = if point.score > 0.0 {
                    format!(" · {:.1}/10 {}", point.score, worth_label(point.score))
                } else {
                    String::new()
                };
                reply.push_str(&format!("- {at}**{}**{score}\n", point.title.trim()));
                if !point.summary.trim().is_empty() {
                    reply.push_str(&format!("  {}\n", point.summary.trim()));
                }
                if !point.why.trim().is_empty() && point.why.trim() != point.summary.trim() {
                    reply.push_str(&format!("  理由：{}\n", point.why.trim()));
                }
            }
        } else if !finding.highlights.is_empty() {
            reply.push_str("\n\n**重点**\n");
            for point in &finding.highlights {
                let at = if point.at.trim().is_empty() {
                    String::new()
                } else {
                    format!("`{}` ", point.at.trim())
                };
                reply.push_str(&format!(
                    "- {at}**{}**：{}\n",
                    point.title.trim(),
                    point.why.trim()
                ));
            }
        }
        if !has_units && !finding.best_segment.trim().is_empty() {
            reply.push_str(&format!(
                "\n建议片段：`{}`",
                finding.best_segment.trim()
            ));
        }
        if !finding.risks.is_empty() {
            reply.push_str("\n\n**风险**\n");
            for risk in &finding.risks {
                reply.push_str(&format!("- {}\n", risk.trim()));
            }
        }
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.state = "done".to_string();
                view.note = finding.one_line.clone();
                view.reply = Some(AgentReplyView {
                    score: finding.score,
                    verdict: finding.verdict.clone(),
                    one_line: finding.one_line.clone(),
                    reasons: finding
                        .highlights
                        .iter()
                        .map(|point| point.title.clone())
                        .collect(),
                    tags: finding.tags.clone(),
                    quote: finding.why_you.clone(),
                    ..AgentReplyView::default()
                });
                let id = view.next_step_id("reply");
                view.push_step(AgentStepView {
                    id,
                    kind: "assistant".to_string(),
                    title: "判断".to_string(),
                    meta: format!("{:.1} 分", finding.score),
                    state: "ok".to_string(),
                    detail: finding.one_line.clone(),
                    thinking: reply,
                    tool: "deepseek".to_string(),
                    tokens: 0,
                    ..AgentStepView::default()
                });
                view.updated_at = now();
            }
        }
    }

    fn active_trace_mark(&self, state: &str, note: impl Into<String>) {
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.state = state.to_string();
                view.note = note.into();
                view.updated_at = now();
            }
        }
    }

    /// Add one model call to the run totals.
    fn active_usage_add(&self, asked: &Asked) {
        self.active_usage_add_parts(
            asked.tokens_in,
            asked.tokens_out,
            asked.tokens_cached,
            asked.cost_cny,
        );
    }

    /// Add one tool-calling model turn to the run totals.
    fn active_usage_add_agent(&self, asked: &AgentAsk) {
        self.active_usage_add_parts(
            asked.tokens_in,
            asked.tokens_out,
            asked.tokens_cached,
            asked.cost_cny,
        );
    }

    fn active_usage_add_parts(
        &self,
        tokens_in: u64,
        tokens_out: u64,
        tokens_cached: u64,
        cost_cny: f64,
    ) {
        let usage = {
            let Ok(mut guard) = self.active_usage.lock() else {
                return;
            };
            guard.tokens_in = guard.tokens_in.saturating_add(tokens_in);
            guard.tokens_out = guard.tokens_out.saturating_add(tokens_out);
            guard.tokens_cached = guard.tokens_cached.saturating_add(tokens_cached);
            guard.cost_cny += cost_cny;
            guard.clone()
        };
        if let Ok(mut guard) = self.active_trace.lock() {
            if let Some(view) = guard.as_mut() {
                view.tokens_in = usage.tokens_in;
                view.tokens_out = usage.tokens_out;
                view.tokens_cached = usage.tokens_cached;
                view.cost_cny = usage.cost_cny;
                view.updated_at = now();
            }
        }
        self.publish();
    }

    /// Persist one 主动 run so the history panel can reload its report and
    /// transcript later.
    fn save_active_run(
        &self,
        mode: &str,
        bvid: &str,
        opened: Option<&OpenedVideo>,
        finding: Option<&ActiveFinding>,
        report: &str,
        state: &str,
    ) -> Result<i64> {
        let trace = self.active_trace.lock().ok().and_then(|guard| guard.clone());
        let trace_json = serde_json::to_string(&trace.unwrap_or_default())
            .unwrap_or_else(|_| "{}".to_string());
        let usage = self.active_usage_snapshot();
        let title = opened.map(|value| value.title.clone()).unwrap_or_default();
        let up_name = opened.map(|value| value.up_name.clone()).unwrap_or_default();
        let cover = opened.map(|value| value.cover.clone()).unwrap_or_default();
        let score = finding.map(|value| value.score).unwrap_or(0.0);
        let verdict = finding.map(|value| value.verdict.clone()).unwrap_or_default();
        let one_line = finding.map(|value| value.one_line.clone()).unwrap_or_default();
        let db = self.lock_db()?;
        db.execute(
            "INSERT INTO active_runs (mode, bvid, title, up_name, cover, score, verdict, \
             one_line, report, trace_json, state, tokens_in, tokens_out, cost_cny, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                mode,
                bvid,
                title,
                up_name,
                cover,
                score,
                verdict,
                one_line,
                report,
                trace_json,
                state,
                usage.tokens_in as i64,
                usage.tokens_out as i64,
                usage.cost_cny,
                now(),
            ],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Newest first; the trace/report payload is loaded separately.
    pub fn active_history(&self, limit: usize) -> Result<Vec<ActiveRunSummary>> {
        let db = self.lock_db()?;
        let mut stmt = db.prepare(
            "SELECT id, mode, bvid, title, up_name, cover, score, verdict, one_line, \
             state, created_at FROM active_runs ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.clamp(1, 1000) as i64], |row| {
            Ok(ActiveRunSummary {
                id: row.get(0)?,
                mode: row.get(1)?,
                bvid: row.get(2)?,
                title: row.get(3)?,
                up_name: row.get(4)?,
                cover: row.get(5)?,
                score: row.get(6)?,
                verdict: row.get(7)?,
                one_line: row.get(8)?,
                state: row.get(9)?,
                created_at: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Restore one persisted run into the live 主动 snapshot.
    pub fn active_history_load(&self, id: i64) -> Result<Option<serde_json::Value>> {
        let row = {
            let db = self.lock_db()?;
            db.query_row(
                "SELECT mode, bvid, title, report, trace_json FROM active_runs WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?
        };
        let Some((mode, bvid, title, report, trace_json)) = row else {
            return Ok(None);
        };
        let trace: AgentView = serde_json::from_str(&trace_json).unwrap_or_default();
        if let Ok(mut slot) = self.active_report.lock() {
            *slot = Some(report);
        }
        if let Ok(mut slot) = self.active_trace.lock() {
            *slot = Some(trace.clone());
        }
        if let Ok(mut slot) = self.active_mode.lock() {
            *slot = mode;
        }
        if let Ok(mut slot) = self.active_current.lock() {
            *slot = Some((bvid, title));
        }
        if let Ok(mut slot) = self.active_usage.lock() {
            *slot = ActiveUsage {
                tokens_in: trace.tokens_in,
                tokens_out: trace.tokens_out,
                tokens_cached: trace.tokens_cached,
                cost_cny: trace.cost_cny,
            };
        }
        self.active_running.store(false, Ordering::SeqCst);
        self.active_set_note("已加载历史分析");
        self.publish();
        Ok(Some(serde_json::json!({ "snapshot": self.snapshot() })))
    }

    fn active_seen(&self, bvid: &str) -> bool {
        self.lock_db()
            .ok()
            .and_then(|db| {
                db.query_row(
                    "SELECT 1 FROM active_seen WHERE bvid = ?1",
                    params![bvid],
                    |_| Ok(()),
                )
                .optional()
                .ok()
                .flatten()
            })
            .is_some()
    }

    fn mark_active_seen(&self, bvid: &str) {
        if let Ok(db) = self.lock_db() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO active_seen (bvid, at) VALUES (?1, ?2)",
                params![bvid, now()],
            );
        }
    }

    fn save_active_finding(&self, finding: &ActiveFinding) -> Result<()> {
        let highlights = serde_json::to_string(&finding.highlights)?;
        let risks = serde_json::to_string(&finding.risks)?;
        let tags = serde_json::to_string(&finding.tags)?;
        let db = self.lock_db()?;
        db.execute(
            "INSERT INTO active_findings (bvid, title, up_name, cover, score, verdict, \
             one_line, why_you, highlights_json, best_segment, time_cost_min, risks_json, \
             tags_json, confidence, created_at, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                finding.bvid,
                finding.title,
                finding.up_name,
                finding.cover,
                finding.score,
                finding.verdict,
                finding.one_line,
                finding.why_you,
                highlights,
                finding.best_segment,
                finding.time_cost_min as i64,
                risks,
                tags,
                finding.confidence,
                finding.created_at,
                finding.status,
            ],
        )?;
        Ok(())
    }

    /// True while a `fish-worker` thread exists (it may be paused).
    pub fn worker_alive(&self) -> bool {
        self.worker.load(Ordering::SeqCst)
    }

    fn spawn_with(&self, signals: Signals) {
        if let Ok(mut slot) = self.signals.lock() {
            *slot = Some(signals);
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.stop_requested.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        self.cancel_current.store(false, Ordering::SeqCst);
        if self.worker.load(Ordering::SeqCst) {
            // The existing worker sees the new generation and exits at its next
            // safe point; its thread tail starts the new generation.
            self.restart.store(true, Ordering::SeqCst);
            return;
        }
        self.spawn_worker(generation);
    }

    /// Spawn one `fish-worker` for `generation`, or mark a restart request when
    /// another thread is still winding down.
    fn spawn_worker(&self, generation: u64) {
        if self
            .worker
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.restart.store(true, Ordering::SeqCst);
            return;
        }
        self.worker_generation.store(generation, Ordering::SeqCst);
        let Some(engine) = self.self_ref.lock().ok().and_then(|slot| slot.upgrade()) else {
            self.worker.store(false, Ordering::SeqCst);
            self.worker_generation.store(0, Ordering::SeqCst);
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("fish-worker".to_string())
            .spawn(move || {
                engine.worker_loop(generation);
                engine.worker_generation.store(0, Ordering::SeqCst);
                engine.worker.store(false, Ordering::SeqCst);
                let wanted = engine.generation.load(Ordering::SeqCst);
                let restart = engine.restart.swap(false, Ordering::SeqCst);
                if restart && !engine.stop_requested.load(Ordering::SeqCst) && wanted != generation
                {
                    engine.spawn_worker(wanted);
                }
            });
        if spawned.is_err() {
            self.worker.store(false, Ordering::SeqCst);
            self.worker_generation.store(0, Ordering::SeqCst);
            self.set_state(FishState::Error("无法启动养鱼线程".to_string()));
        }
    }

    // -- worker ------------------------------------------------------------

    fn worker_loop(&self, generation: u64) {
        #[cfg(test)]
        {
            let stub = matches!(
                self.signals.lock().ok().and_then(|slot| slot.clone()),
                Some(Signals::Stub)
            );
            if stub {
                self.legacy_worker_loop(generation);
                return;
            }
        }
        loop {
            if self.stop_requested.load(Ordering::SeqCst)
                || generation != self.generation.load(Ordering::SeqCst)
            {
                self.set_current(None);
                return;
            }
            if self.paused.load(Ordering::SeqCst) {
                self.set_state_if_current(generation, FishState::Paused);
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let Ok(config) = self.config() else {
                self.set_state_if_current(
                    generation,
                    FishState::Error("养鱼配置不可用".to_string()),
                );
                return;
            };
            if config.key.trim().is_empty() {
                self.set_state_if_current(generation, FishState::NeedsKey);
                return;
            }
            self.set_state_if_current(generation, FishState::Running);
            let started = Instant::now();
            crate::player::tag_here("fish:agent");
            crate::player::note_fish_step(true);
            let outcome = self.run_agent_session(&config, generation, started);
            crate::player::note_fish_step(false);
            let stale = generation != self.generation.load(Ordering::SeqCst)
                || self.stop_requested.load(Ordering::SeqCst);
            let current = self.current.lock().ok().and_then(|guard| guard.clone());
            match outcome {
                Ok(Some(view)) => {
                    if stale {
                        return;
                    }
                    crate::debug_log(&format!(
                        "fish agent done bvid={} verdict={} score={:.1} ms={} tokens={}+{}",
                        view.bvid,
                        view.verdict,
                        view.score,
                        started.elapsed().as_millis(),
                        view.tokens_in,
                        view.tokens_out
                    ));
                    self.set_current(None);
                    self.finish_progress(
                        "done",
                        format!(
                            "完成 · {} · {:.1} 分 · 覆盖 {}%",
                            view.verdict,
                            view.score,
                            (view.evidence.coverage * 100.0).round() as u32
                        ),
                    );
                    self.publish();
                    // Single-step: stop here and keep the finished transcript
                    // on screen until 下一步 is clicked again.
                    if self.debug_steps.load(Ordering::SeqCst) {
                        self.set_state_if_current(generation, FishState::Idle);
                        self.publish();
                        return;
                    }
                }
                Ok(None) => {
                    // No candidate came back (offline feed / empty folder).
                    self.set_current(None);
                    self.set_state_if_current(generation, FishState::Waiting);
                    self.finish_progress("cancelled", "候选列表为空，等待补充");
                    self.publish();
                    if self.debug_steps.load(Ordering::SeqCst) {
                        self.set_state_if_current(generation, FishState::Idle);
                        self.publish();
                        return;
                    }
                }
                Err(_) if stale || self.cancel_current.load(Ordering::SeqCst) => {
                    if let Some((bvid, _)) = current.as_ref() {
                        self.requeue_bvid(bvid);
                    }
                    self.set_current(None);
                    self.finish_progress("cancelled", "已取消；当前视频已放回候选");
                    self.agent_with(|agent| {
                        agent.finish("cancelled", "已取消；当前视频已放回候选");
                    });
                    self.publish();
                    if stale {
                        return;
                    }
                }
                Err(err) => {
                    let message = format!("{err:#}");
                    if let Some((bvid, _)) = current.as_ref() {
                        self.fail_queue_bvid(bvid, &message);
                    }
                    self.set_current(None);
                    self.finish_progress("error", message.clone());
                    // Keep the failed turn and its error on screen. The next
                    // 下一步 starts a fresh attempt; nothing clears it first.
                    self.agent_fail(&message);
                    self.set_state_if_current(generation, FishState::Error(message));
                    self.publish();
                    return;
                }
            }
            if self.sleep_interval(config.interval_ms) {
                return;
            }
        }
    }

    /// The legacy queue worker, kept only for the deterministic mock-server
    /// tests (`Signals::Stub`). Production always runs the continuous agent.
    #[cfg(test)]
    fn legacy_worker_loop(&self, generation: u64) {
        let mut looked: u32 = 0;
        loop {
            if self.stop_requested.load(Ordering::SeqCst)
                || generation != self.generation.load(Ordering::SeqCst)
            {
                self.set_current(None);
                return;
            }
            if self.paused.load(Ordering::SeqCst) {
                self.set_state_if_current(generation, FishState::Paused);
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let Ok(config) = self.config() else {
                return;
            };
            if config.key.trim().is_empty() {
                self.set_state_if_current(generation, FishState::NeedsKey);
                return;
            }
            if !config.autofill && looked >= config.budget_videos.max(1) {
                self.set_state_if_current(generation, FishState::Idle);
                return;
            }
            let Some(job) = self.pop_next() else {
                self.set_state_if_current(generation, FishState::Idle);
                return;
            };
            self.set_current(Some((job.bvid.clone(), job.title.clone())));
            self.set_state_if_current(generation, FishState::Running);
            let started = Instant::now();
            crate::player::tag_here("fish:step");
            crate::player::note_fish_step(true);
            let outcome = self.process(&job, &config, started, generation);
            crate::player::note_fish_step(false);
            let stale = generation != self.generation.load(Ordering::SeqCst)
                || self.stop_requested.load(Ordering::SeqCst);
            match outcome {
                Ok(view) => {
                    if stale || self.cancel_current.load(Ordering::SeqCst) {
                        let _ = self.requeue(&job);
                        self.set_current(None);
                        self.finish_progress("cancelled", "已取消；视频已放回队列");
                        self.publish();
                        if stale {
                            return;
                        }
                    } else {
                        looked += 1;
                        crate::debug_log(&format!(
                            "fish done bvid={} verdict={} score={:.1} ms={} tokens={}+{}",
                            job.bvid,
                            view.verdict,
                            view.score,
                            started.elapsed().as_millis(),
                            view.tokens_in,
                            view.tokens_out
                        ));
                        self.set_current(None);
                        self.finish_progress(
                            "done",
                            format!(
                                "完成 · {} · {:.1} 分 · 覆盖 {}%",
                                view.verdict,
                                view.score,
                                (view.evidence.coverage * 100.0).round() as u32
                            ),
                        );
                        self.publish();
                    }
                }
                Err(_) if stale || self.cancel_current.load(Ordering::SeqCst) => {
                    let _ = self.requeue(&job);
                    self.set_current(None);
                    self.finish_progress("cancelled", "已取消；视频已放回队列");
                    self.publish();
                    if stale {
                        return;
                    }
                }
                Err(err) => {
                    looked += 1;
                    self.set_current(None);
                    self.finish_progress("error", format!("{err:#}"));
                    if let Err(write_err) = self.store_error(&job, &err, started.elapsed()) {
                        self.set_state(FishState::Error(format!(
                            "写入 fish.db 失败：{write_err:#}"
                        )));
                        return;
                    }
                    self.publish();
                }
            }
            if self.sleep_interval(config.interval_ms) {
                return;
            }
        }
    }

    /// Sleep between videos, waking early for pause/stop/generation changes.
    /// Returns true when the worker should exit.
    fn sleep_interval(&self, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms.max(1));
        loop {
            if self.stop_requested.load(Ordering::SeqCst) {
                return true;
            }
            if self.paused.load(Ordering::SeqCst) {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    /// Put a cancelled current row back to `pending` (attempts unchanged).
    fn requeue(&self, job: &Job) -> Result<()> {
        let db = self.lock_db()?;
        db.execute(
            "UPDATE queue SET state = 'pending', updated_at = ?2 \
             WHERE bvid = ?1 AND state = 'running'",
            params![job.bvid, now()],
        )?;
        crate::debug_log(&format!("fish requeue bvid={}", job.bvid));
        Ok(())
    }

    fn requeue_bvid(&self, bvid: &str) {
        if let Ok(db) = self.lock_db() {
            let _ = db.execute(
                "UPDATE queue SET state = 'pending', updated_at = ?2 \
                 WHERE bvid = ?1 AND state = 'running'",
                params![bvid, now()],
            );
        }
        crate::debug_log(&format!("fish agent requeue bvid={bvid}"));
    }

    fn fail_queue_bvid(&self, bvid: &str, message: &str) {
        if let Ok(db) = self.lock_db() {
            let _ = db.execute(
                "UPDATE queue SET state = 'error', attempts = attempts + 1, \
                 last_error = ?2, updated_at = ?3 WHERE bvid = ?1 AND state = 'running'",
                params![bvid, clip(message, 800), now()],
            );
        }
        crate::debug_log(&format!("fish agent queue error bvid={bvid}"));
    }

    /// Claim the highest-priority pending row (and mark it `running`).
    fn pop_next(&self) -> Option<Job> {
        for _ in 0..8 {
            let at = now();
            let db = self.db.lock().ok()?;
            let job = db
                .query_row(
                    "SELECT q.bvid, COALESCE(v.title, ''), q.attempts FROM queue q \
                     LEFT JOIN videos v ON v.bvid = q.bvid \
                     WHERE q.state = 'pending' \
                     ORDER BY q.priority DESC, q.updated_at ASC, q.bvid ASC LIMIT 1",
                    [],
                    |row| {
                        Ok(Job {
                            bvid: row.get(0)?,
                            title: row.get(1)?,
                            attempts: row.get(2)?,
                        })
                    },
                )
                .optional()
                .ok()??;
            let changed = db
                .execute(
                    "UPDATE queue SET state = 'running', updated_at = ?2 \
                     WHERE bvid = ?1 AND state = 'pending'",
                    params![job.bvid, at],
                )
                .ok()?;
            drop(db);
            if changed > 0 {
                return Some(job);
            }
        }
        None
    }

    /// Gather signals (through the watch plan) → ask DeepSeek → parse → store.
    fn process(
        &self,
        job: &Job,
        config: &EngineConfig,
        started: Instant,
        generation: u64,
    ) -> Result<VerdictView> {
        let base = self.materials_from_db(&job.bvid)?;
        self.begin_progress(&base.bvid, &base.title);
        self.begin_agent(&base, config);
        if self.stale_or_cancelled(generation) {
            return Err(anyhow!("已取消"));
        }
        let signals = self.signals.lock().ok().and_then(|slot| slot.clone());
        let (materials, mut evidence) = match signals {
            Some(Signals::Live(session)) => {
                let watch = config.watch_config(true);
                let mut ctx = WatchCtx::new(watch, meta_of(&base))
                    .with_session(session)
                    .with_gate(self.conclusion_gate.clone())
                    .with_cancel(self.cancel_current.clone());
                if let Some(hook) = self.watch_progress_hook() {
                    ctx = ctx.with_progress(hook);
                }
                if let Some(gate) = playback_gate() {
                    ctx = ctx.with_playback_gate(gate);
                }
                let run = WatchRun::new(ctx);
                let timeout = run.timeout();
                let outcome = runtime().block_on(async {
                    let execute = tokio::time::timeout(timeout, run.execute());
                    let cancel = wait_cancel(self.cancel_current.clone());
                    tokio::pin!(execute);
                    tokio::pin!(cancel);
                    match futures::future::select(execute, cancel).await {
                        futures::future::Either::Left((result, _)) => result.map_err(|err| {
                            if self.cancel_current.load(Ordering::SeqCst) {
                                anyhow!("已取消")
                            } else {
                                anyhow!("看片超时（{}s）：{err}", timeout.as_secs())
                            }
                        }),
                        futures::future::Either::Right((_, _)) => Err(anyhow!("已取消")),
                    }
                })?;
                if self.stale_or_cancelled(generation) {
                    return Err(anyhow!("已取消"));
                }
                let materials =
                    materials_from_gathered(&base, &outcome.gathered, &outcome.evidence);
                (materials, outcome.evidence)
            }
            #[cfg(test)]
            Some(Signals::Stub) => {
                let mut materials = base.clone();
                stub_materials(&mut materials);
                (materials, stub_evidence())
            }
            None => return Err(anyhow!("养鱼引擎没有可用的 Bilibili 会话")),
        };

        if self.stale_or_cancelled(generation) {
            return Err(anyhow!("已取消"));
        }
        self.progress_note("材料已齐 · 正在请求 DeepSeek 判定…");
        let (system, user) = build_prompt(&materials, &config.instruction);
        let model = config.model.trim();
        let request = deepseek_request(model, &system, &user, 800);
        let request_json = clip(
            &serde_json::to_string_pretty(&request).unwrap_or_default(),
            24_000,
        );
        self.agent_begin_thinking(model, &system, &user, &request_json);
        let ask_started = Instant::now();
        let asked = runtime().block_on(async {
            let ask = self.ask(config, model, &system, &user, 800);
            let cancel = wait_cancel(self.cancel_current.clone());
            tokio::pin!(ask);
            tokio::pin!(cancel);
            match futures::future::select(ask, cancel).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right((_, _)) => Err(anyhow!("已取消")),
            }
        })?;
        if self.stale_or_cancelled(generation) {
            return Err(anyhow!("已取消"));
        }
        let ask_ms = ask_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.agent_finish_thinking(
            ask_ms,
            asked.tokens_in,
            asked.tokens_out,
            asked.content.chars().count(),
            &asked.response,
        );
        let parsed = parse_verdict(&asked.content);
        if parsed.verdict == "也许" && parsed.reasons.is_empty() {
            crate::debug_log(&format!(
                "fish verdict parse fallback raw={}",
                clip(&collapse_ws(&asked.content), 400)
            ));
        }
        let total_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        // `cost_ms` already contains every watch step; only the verdict call's
        // own milliseconds are added, so the evidence line is not double-counted.
        let verdict_ms = total_ms.saturating_sub(evidence.cost_ms);
        evidence.append_verdict(verdict_ms, asked.tokens_in, asked.tokens_out);
        let view = VerdictView {
            bvid: materials.bvid.clone(),
            title: materials.title.clone(),
            up_name: materials.up_name.clone(),
            cover: materials.cover.clone(),
            score: parsed.score,
            verdict: parsed.verdict.clone(),
            one_line: parsed.one_line.clone(),
            reasons: parsed.reasons.clone(),
            tags: parsed.tags.clone(),
            quote: parsed.quote.clone(),
            at: now(),
            tokens_in: asked.tokens_in,
            tokens_out: asked.tokens_out,
            evidence: evidence.clone(),
        };
        if self.stale_or_cancelled(generation) {
            return Err(anyhow!("已取消"));
        }
        let hash = prompt_hash(model, &system, &user);
        self.store_success(
            job,
            &materials,
            &view,
            model,
            &hash,
            &evidence,
            started.elapsed(),
        )?;
        self.agent_finish_reply(AgentReplyView {
            score: view.score,
            verdict: view.verdict.clone(),
            one_line: view.one_line.clone(),
            reasons: view.reasons.clone(),
            tags: view.tags.clone(),
            quote: view.quote.clone(),
            ms: ask_ms,
            tokens_in: view.tokens_in,
            tokens_out: view.tokens_out,
        });
        Ok(view)
    }

    // -- continuous agent --------------------------------------------------

    fn begin_agent_waiting(&self, config: &EngineConfig) {
        let agent = AgentView::begin(&config.instruction, &config.model);
        if let Ok(mut slot) = self.agent.lock() {
            *slot = Some(agent);
        }
        self.publish();
    }

    fn agent_with<F>(&self, f: F)
    where
        F: FnOnce(&mut AgentView),
    {
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                f(agent);
            }
        }
        self.publish();
    }

    fn agent_next_id(&self, prefix: &str) -> String {
        self.agent
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|agent| agent.next_step_id(prefix)))
            .unwrap_or_else(|| format!("{prefix}-1"))
    }

    fn agent_push(&self, step: AgentStepView) {
        self.agent_with(|agent| agent.push_step(step));
    }

    fn agent_update(&self, step: AgentStepView) {
        self.agent_with(|agent| agent.update_step(step));
    }

    fn agent_set_video(&self, opened: &OpenedVideo) {
        self.agent_with(|agent| {
            agent.set_video(
                &opened.bvid,
                &opened.title,
                &opened.up_name,
                &opened.cover,
                opened.duration_s,
            );
        });
    }

    /// Keep a terminal failure visible in the transcript. The page is a
    /// single-step debug surface: an error must stay readable until the owner
    /// deliberately starts the next attempt, never be wiped by an automatic
    /// retry.
    fn agent_fail(&self, message: &str) {
        let note = if message.trim().is_empty() {
            "未知错误".to_string()
        } else {
            message.to_string()
        };
        self.agent_with(|agent| {
            agent.finish("error", &note);
            // `finish` already turns the running turn/tool row into a failed
            // row carrying this message. Only add a standalone error card when
            // there was no row that could show it (e.g. a setup failure).
            if agent
                .steps
                .iter()
                .any(|step| step.state == "failed" && step.detail == note)
            {
                return;
            }
            let id = format!("error-{}", agent.steps.len() + 1);
            agent.push_step(AgentStepView {
                id,
                kind: "error".to_string(),
                title: "运行出错".to_string(),
                state: "failed".to_string(),
                detail: note.clone(),
                thinking: note,
                ..AgentStepView::default()
            });
        });
    }

    fn agent_add_usage(&self, tokens_in: u64, tokens_cached: u64, tokens_out: u64, cost_cny: f64) {
        self.agent_with(|agent| {
            agent.tokens_in = agent.tokens_in.saturating_add(tokens_in);
            agent.tokens_cached = agent
                .tokens_cached
                .saturating_add(tokens_cached.min(tokens_in));
            agent.tokens_out = agent.tokens_out.saturating_add(tokens_out);
            agent.cost_tokens = agent
                .cost_tokens
                .saturating_add(tokens_in)
                .saturating_add(tokens_out);
            agent.cost_cny += cost_cny;
        });
    }

    /// The whole continuous loop for one video. `Ok(None)` means the candidate
    /// source was empty; the caller puts the worker into `Waiting` and retries.
    fn run_agent_session(
        &self,
        config: &EngineConfig,
        generation: u64,
        started: Instant,
    ) -> Result<Option<VerdictView>> {
        let Some(Signals::Live(session)) = self.signals.lock().ok().and_then(|slot| slot.clone())
        else {
            return Err(anyhow!("养鱼引擎没有可用的 Bilibili 会话"));
        };
        if let Some(previous) = self.agent_work_dir.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = std::fs::remove_dir_all(previous);
        }
        self.clear_agent_images();
        self.set_current(None);
        self.clear_progress();
        self.begin_agent_waiting(config);
        self.begin_progress("", "");
        self.progress_note("正在挑选候选视频…");

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let work_dir = std::env::temp_dir()
            .join("o11a1-fish-agent")
            .join(format!("run-{stamp}"));
        std::fs::create_dir_all(&work_dir)
            .with_context(|| format!("创建 Agent 工作目录失败：{}", work_dir.display()))?;
        if let Ok(mut slot) = self.agent_work_dir.lock() {
            *slot = Some(work_dir.clone());
        }

        let (system, user) = agent_initial_prompt(config);
        let mut state = AgentRunState {
            opened: None,
            movie: None,
            work_dir: work_dir.clone(),
            clip_count: 0,
            clips: Vec::new(),
            network_bytes: 0,
            system_prompt: system.clone(),
            user_prompt: user.clone(),
            total_in: 0,
            total_out: 0,
            rate: None,
            no_candidates: false,
            chat: false,
        };
        self.agent_with(|agent| {
            agent.system_prompt = system.clone();
            agent.user_prompt = user.clone();
        });

        let mut messages: Vec<serde_json::Value> = vec![
            serde_json::json!({ "role": "system", "content": system }),
            serde_json::json!({ "role": "user", "content": user }),
        ];
        let tools = agent_tools::tool_definitions();
        let gateway_session = opencode_session("watch");
        let max_turns = 10usize;

        for turn in 0..max_turns {
            if !self.wait_for_agent_step(generation) {
                return Err(anyhow!("已取消"));
            }
            if self.stale_or_cancelled(generation) {
                return Err(anyhow!("已取消"));
            }
            let request = agent_request(
                config,
                &messages_for_display(&messages),
                &tools,
            );
            let request_json = clip(&pretty_json(&request), 24_000);
            let think_id = self.agent_next_id("think");
            self.agent_push(AgentStepView {
                id: think_id.clone(),
                kind: "thinking".to_string(),
                title: "思考".to_string(),
                meta: config.model.clone(),
                state: "running".to_string(),
                detail: format!("第 {} 轮 · 等待 DeepSeek…", turn + 1),
                arguments: request_json,
                tool: "deepseek".to_string(),
                ..AgentStepView::default()
            });
            self.progress_note(format!("Agent 第 {} 轮思考…", turn + 1));

            let ask_started = Instant::now();
            let asked = runtime().block_on(async {
                let ask = self.ask_agent_with_retry(config, &messages, &tools, &gateway_session);
                let cancel = wait_cancel(self.cancel_current.clone());
                tokio::pin!(ask);
                tokio::pin!(cancel);
                match futures::future::select(ask, cancel).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => Err(anyhow!("已取消")),
                }
            })?;
            if self.stale_or_cancelled(generation) {
                return Err(anyhow!("已取消"));
            }
            let ask_ms = ask_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            state.total_in = state.total_in.saturating_add(asked.tokens_in);
            state.total_out = state.total_out.saturating_add(asked.tokens_out);
            self.agent_add_usage(
                asked.tokens_in,
                asked.tokens_cached,
                asked.tokens_out,
                asked.cost_cny,
            );

            // Keep both the reasoning and the visible reply when the model
            // writes both; the transcript renders this as one readable turn.
            let thought = match (asked.reasoning.trim(), asked.content.trim()) {
                ("", "") => String::new(),
                (reasoning, "") => reasoning.to_string(),
                ("", content) => content.to_string(),
                (reasoning, content) => format!("{reasoning}\n\n{content}"),
            };
            let call_names = asked
                .tool_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let preview = if !thought.trim().is_empty() {
                clip(&collapse_ws(&thought), 180)
            } else if !call_names.is_empty() {
                format!("决定调用：{call_names}")
            } else {
                "没有文字，也没有工具调用".to_string()
            };
            self.agent_update(AgentStepView {
                id: think_id,
                kind: "thinking".to_string(),
                title: "思考".to_string(),
                meta: config.model.clone(),
                state: "ok".to_string(),
                detail: preview,
                arguments: clip(&pretty_json(&request), 24_000),
                output: asked.response.clone(),
                tool: "deepseek".to_string(),
                thinking: clip(&thought, 12_000),
                ms: ask_ms,
                tokens: asked.tokens_in.saturating_add(asked.tokens_out),
                ..AgentStepView::default()
            });

            let mut assistant = serde_json::json!({
                "role": "assistant",
                "content": asked.content,
            });
            if !asked.tool_calls.is_empty() {
                assistant["tool_calls"] = serde_json::Value::Array(
                    asked
                        .tool_calls
                        .iter()
                        .map(|call| {
                            serde_json::json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments,
                                }
                            })
                        })
                        .collect(),
                );
            }
            messages.push(assistant);

            if asked.tool_calls.is_empty() {
                if state.rate.is_some() {
                    break;
                }
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": "请完成这个视频的最终评分和结论，并给出评分卡。只完成评分才算结束，不要用普通文本回答。"
                }));
                continue;
            }

            let mut image_messages: Vec<serde_json::Value> = Vec::new();
            for call in &asked.tool_calls {
                if self.stale_or_cancelled(generation) {
                        return Err(anyhow!("已取消"));
                }
                let tool_step_id = self.agent_next_id("tool");
                let label = agent_tools::tool_label(&call.name);
                let args_pretty = clip(
                    &pretty_json(
                        &serde_json::from_str::<serde_json::Value>(&call.arguments)
                            .unwrap_or_else(|_| serde_json::json!({ "raw": call.arguments })),
                    ),
                    12_000,
                );
                self.agent_push(AgentStepView {
                    id: tool_step_id.clone(),
                    kind: "tool".to_string(),
                    title: label.to_string(),
                    meta: call.name.clone(),
                    state: "running".to_string(),
                    detail: format!("调用 {}", call.name),
                    arguments: args_pretty.clone(),
                    tool: call.name.clone(),
                    ..AgentStepView::default()
                });
                let tool_started = Instant::now();
                let outcome =
                    self.execute_agent_tool_with_retry(config, &session, &mut state, call, &tool_step_id);
                let tool_ms = tool_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match outcome {
                    Ok(out) => {
                        state.network_bytes = state.network_bytes.saturating_add(out.bytes);
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": clip(&out.content, 20_000),
                        }));
                        if !out.images.is_empty() {
                            let mut parts = vec![serde_json::json!({
                                "type": "text",
                                "text": format!(
                                    "{} 的画面拼图（{} 张，按时间顺序，左上角是时间戳）。请结合这一段的字幕和弹幕判断。",
                                    label,
                                    out.images.len()
                                ),
                            })];
                            for image in &out.images {
                                if let Ok(data) = self.agent_image_data_url(&image.key) {
                                    parts.push(serde_json::json!({
                                        "type": "image_url",
                                        "image_url": { "url": data, "detail": "high" }
                                    }));
                                }
                            }
                            image_messages.push(serde_json::json!({ "role": "user", "content": parts }));
                        }
                        self.agent_update(AgentStepView {
                            id: tool_step_id,
                            kind: "tool".to_string(),
                            title: label.to_string(),
                            meta: call.name.clone(),
                            state: "ok".to_string(),
                            detail: out.summary.clone(),
                            arguments: args_pretty,
                            output: clip(&out.output, 20_000),
                            tool: call.name.clone(),
                            images: out.images.clone(),
                            ms: tool_ms,
                            bytes: out.bytes,
                            ..AgentStepView::default()
                        });
                        if let Some(rate) = out.rate {
                            state.rate = Some(rate);
                        }
                    }
                    Err(err) => {
                        let message = format!("{err:#}");
                        let error_json = pretty_json(&serde_json::json!({ "error": message }));
                        self.agent_update(AgentStepView {
                            id: tool_step_id,
                            kind: "tool".to_string(),
                            title: label.to_string(),
                            meta: call.name.clone(),
                            state: "failed".to_string(),
                            detail: clip(&message, 240),
                            arguments: args_pretty,
                            output: clip(&error_json, 8_000),
                            tool: call.name.clone(),
                            ms: tool_ms,
                            ..AgentStepView::default()
                        });
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": error_json,
                        }));
                    }
                }
                // Do not stop the batch early: every tool_call in the
                // assistant message must get its matching tool message before
                // the next request, even if rate_video already ran.
            }
            // DeepSeek requires every tool_call to be answered before the
            // next non-tool message. Queue image follow-ups until all tool
            // messages for this assistant turn are in place.
            messages.extend(image_messages);
            if state.rate.is_some() {
                break;
            }
        }

        if state.opened.is_none() && state.no_candidates && state.rate.is_none() {
            self.agent_with(|agent| {
                agent.finish("cancelled", "候选列表为空，等待补充");
            });
            return Ok(None);
        }

        if state.rate.is_none() {
            self.agent_with(|agent| {
                agent.finish(
                    "error",
                    &format!("Agent 在 {max_turns} 轮内没有调用 rate_video"),
                );
            });
            return Err(anyhow!("Agent 没有在 {max_turns} 轮内给出结论"));
        }

        let verdict = self.save_agent_verdict(config, &mut state, started)?;
        Ok(Some(verdict))
    }

    fn run_chat_turn(
        &self,
        config: &EngineConfig,
        generation: u64,
        mut chat: ChatSession,
        session: Arc<Session>,
    ) -> (ChatSession, Result<()>) {
        let result = self.chat_loop(config, generation, &mut chat, &session);
        (chat, result)
    }

    /// One user message, one model turn at a time until the model answers
    /// without asking for a tool. No mandatory `rate_video`, no automatic next
    /// video: the thread returns to the owner after each answer.
    fn chat_loop(
        &self,
        config: &EngineConfig,
        generation: u64,
        chat: &mut ChatSession,
        session: &Arc<Session>,
    ) -> Result<()> {
        let tools = agent_tools::chat_tool_definitions();
        let max_turns = 64usize;
        for turn in 0..max_turns {
            if self.stale_or_cancelled(generation) {
                bail!("已取消");
            }
            // Single-step chat: park before every model turn so the owner can
            // inspect the transcript and the tool results first. The first
            // click of Next runs the first request, later clicks continue the
            // loop after each tool batch.
            if !self.wait_for_agent_step(generation) {
                bail!("已取消");
            }
            self.progress_note(format!("Agent 第 {} 轮思考…", turn + 1));
            self.agent_with(|agent| {
                agent.note = format!("第 {} 轮 · 正在思考…", turn + 1);
            });

            let ask_started = Instant::now();
            let asked = runtime().block_on(async {
                let ask = self.ask_agent_with_retry(config, &chat.messages, &tools, &chat.session);
                let cancel = wait_cancel(self.cancel_current.clone());
                tokio::pin!(ask);
                tokio::pin!(cancel);
                match futures::future::select(ask, cancel).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => Err(anyhow!("已取消")),
                }
            })?;
            if self.stale_or_cancelled(generation) {
                bail!("已取消");
            }
            let ask_ms = ask_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            chat.tools.total_in = chat.tools.total_in.saturating_add(asked.tokens_in);
            chat.tools.total_out = chat.tools.total_out.saturating_add(asked.tokens_out);
            chat.tokens_cached = chat.tokens_cached.saturating_add(asked.tokens_cached);
            chat.cost_cny += asked.cost_cny;
            chat.model_ms = chat.model_ms.saturating_add(ask_ms);
            self.agent_add_usage(
                asked.tokens_in,
                asked.tokens_cached,
                asked.tokens_out,
                asked.cost_cny,
            );

            if !asked.reasoning.trim().is_empty() {
                self.agent_push(AgentStepView {
                    id: self.agent_next_id("think"),
                    kind: "thinking".to_string(),
                    title: "思考".to_string(),
                    meta: config.model.clone(),
                    state: "ok".to_string(),
                    detail: clip(&collapse_ws(&asked.reasoning), 180),
                    thinking: clip(&asked.reasoning, 12_000),
                    tool: "deepseek".to_string(),
                    ms: ask_ms,
                    tokens: asked.tokens_in.saturating_add(asked.tokens_out),
                    ..AgentStepView::default()
                });
            }

            let mut assistant = serde_json::json!({
                "role": "assistant",
                "content": asked.content,
            });
            if !asked.tool_calls.is_empty() {
                assistant["tool_calls"] = serde_json::Value::Array(
                    asked
                        .tool_calls
                        .iter()
                        .map(|call| {
                            serde_json::json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments,
                                }
                            })
                        })
                        .collect(),
                );
            }
            chat.messages.push(assistant);
            // Contact sheets are large data URLs. The model has already seen
            // them in this turn; keep a short marker in history so a long
            // conversation does not resend every image on every message.
            compact_image_messages(&mut chat.messages);

            if !asked.content.trim().is_empty() {
                self.agent_push(AgentStepView {
                    id: self.agent_next_id("reply"),
                    kind: "assistant".to_string(),
                    title: "Agent".to_string(),
                    state: "ok".to_string(),
                    detail: clip(&collapse_ws(&asked.content), 180),
                    thinking: clip(&asked.content, 12_000),
                    tool: "assistant".to_string(),
                    ms: ask_ms,
                    ..AgentStepView::default()
                });
            }

            if asked.tool_calls.is_empty() {
                return Ok(());
            }

            let mut image_messages: Vec<serde_json::Value> = Vec::new();
            for call in &asked.tool_calls {
                if self.stale_or_cancelled(generation) {
                    bail!("已取消");
                }
                let tool_step_id = self.agent_next_id("tool");
                let label = agent_tools::tool_label(&call.name);
                let args_pretty = clip(
                    &pretty_json(
                        &serde_json::from_str::<serde_json::Value>(&call.arguments)
                            .unwrap_or_else(|_| serde_json::json!({ "raw": call.arguments })),
                    ),
                    12_000,
                );
                self.agent_push(AgentStepView {
                    id: tool_step_id.clone(),
                    kind: "tool".to_string(),
                    title: label.to_string(),
                    meta: call.name.clone(),
                    state: "running".to_string(),
                    detail: format!("调用 {}", call.name),
                    arguments: args_pretty.clone(),
                    tool: call.name.clone(),
                    ..AgentStepView::default()
                });
                let tool_started = Instant::now();
                let outcome = self.execute_agent_tool_with_retry(
                    config,
                    session,
                    &mut chat.tools,
                    call,
                    &tool_step_id,
                );
                let tool_ms = tool_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match outcome {
                    Ok(out) => {
                        chat.tools.network_bytes = chat.tools.network_bytes.saturating_add(out.bytes);
                        chat.messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": clip(&out.content, 20_000),
                        }));
                        if !out.images.is_empty() {
                            let mut parts = vec![serde_json::json!({
                                "type": "text",
                                "text": format!(
                                    "{} 的画面拼图（{} 张，按时间顺序，左上角是时间戳）。",
                                    label,
                                    out.images.len()
                                ),
                            })];
                            for image in &out.images {
                                if let Ok(data) = self.agent_image_data_url(&image.key) {
                                    parts.push(serde_json::json!({
                                        "type": "image_url",
                                        "image_url": { "url": data, "detail": "high" }
                                    }));
                                }
                            }
                            image_messages.push(serde_json::json!({ "role": "user", "content": parts }));
                        }
                        self.agent_update(AgentStepView {
                            id: tool_step_id,
                            kind: "tool".to_string(),
                            title: label.to_string(),
                            meta: call.name.clone(),
                            state: "ok".to_string(),
                            detail: out.summary.clone(),
                            arguments: args_pretty,
                            output: clip(&out.output, 20_000),
                            tool: call.name.clone(),
                            images: out.images.clone(),
                            ms: tool_ms,
                            bytes: out.bytes,
                            ..AgentStepView::default()
                        });
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        let error_json = pretty_json(&serde_json::json!({ "error": message }));
                        self.agent_update(AgentStepView {
                            id: tool_step_id,
                            kind: "tool".to_string(),
                            title: label.to_string(),
                            meta: call.name.clone(),
                            state: "failed".to_string(),
                            detail: clip(&message, 240),
                            arguments: args_pretty,
                            output: clip(&error_json, 8_000),
                            tool: call.name.clone(),
                            ms: tool_ms,
                            ..AgentStepView::default()
                        });
                        chat.messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": error_json,
                        }));
                    }
                }
            }
            // The API requires every tool_call to have its tool message before
            // the next user/image message. Append the image follow-ups only
            // after the whole batch of tool results exists.
            chat.messages.extend(image_messages);
        }
        let message = format!(
            "本轮工具调用超过 {max_turns} 轮，已停止；请拆小任务或再发一条消息继续。"
        );
        self.agent_with(|agent| {
            agent.note = message.clone();
        });
        Err(anyhow!(message))
    }

    /// Read-only tools are safe to retry. Account writes are not: a lost
    /// response must never become a second like / DM / collection.
    fn execute_agent_tool_with_retry(
        &self,
        config: &EngineConfig,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        call: &AgentToolCall,
        step_id: &str,
    ) -> Result<AgentToolOutcome> {
        let attempts = if tool_retryable(&call.name) { 3 } else { 1 };
        let mut last_error = None;
        let mut retried = 0u32;
        for attempt in 0..attempts {
            match self.execute_agent_tool(config, session, state, call, step_id) {
                Ok(outcome) => return Ok(outcome),
                Err(error) => {
                    if attempt + 1 >= attempts || self.cancel_current.load(Ordering::SeqCst) {
                        return Err(if retried > 0 {
                            anyhow!("{error:#}（已自动重试 {retried} 次）")
                        } else {
                            error
                        });
                    }
                    retried += 1;
                    let detail = clip(&format!("{error:#}"), 220);
                    self.agent_with(|agent| {
                        agent.note = format!(
                            "工具 {} 调用失败，正在重试（{}/{}）…",
                            agent_tools::tool_label(&call.name),
                            retried,
                            attempts - 1
                        );
                    });
                    self.agent_push(AgentStepView {
                        id: self.agent_next_id("retry"),
                        kind: "thinking".to_string(),
                        title: "工具重试".to_string(),
                        meta: call.name.clone(),
                        state: "ok".to_string(),
                        detail,
                        thinking: clip(&format!("{error:#}"), 2_000),
                        tool: "retry".to_string(),
                        ..AgentStepView::default()
                    });
                    std::thread::sleep(Duration::from_millis(450 * (attempt as u64 + 1)));
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("工具调用失败")))
    }

    fn execute_agent_tool(
        &self,
        config: &EngineConfig,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        call: &AgentToolCall,
        _step_id: &str,
    ) -> Result<AgentToolOutcome> {
        let args = parse_tool_arguments(&call.arguments)?;
        let outcome = match call.name.as_str() {
            "list_videos" => self.tool_list_videos(config, session, state, &args),
            "open_video" => self.tool_open_video(session, state, &args),
            "subtitles" => self.tool_subtitles(session, state, &args),
            "danmaku" => self.tool_danmaku(session, state, &args),
            "comments" => self.tool_comments(session, state, &args),
            "watch_clip" => self.tool_watch_clip(config, session, state, &args),
            "make_poster" => self.tool_make_poster(session, state, &args),
            "knowledge_add" => self.tool_knowledge_add(&args),
            "knowledge_update" => self.tool_knowledge_update(&args),
            "knowledge_delete" => self.tool_knowledge_delete(&args),
            "rate_video" => self.tool_rate_video(state, &args),
            "search_videos" => self.tool_search_videos(session, &args),
            "search_users" => self.tool_search_users(session, &args),
            "browse" => self.tool_browse(session, &args),
            "up_info" => self.tool_up_info(session, state, &args),
            "up_videos" => self.tool_up_videos(session, state, &args),
            "related_videos" => self.tool_related_videos(session, state, &args),
            "search_in_video" => self.tool_search_in_video(session, state, &args),
            "video_peaks" => self.tool_video_peaks(session, state, &args),
            "history" => self.tool_history(session, &args),
            "favorites" => self.tool_favorites(session, &args),
            "favorites_manage" => self.tool_favorites_manage(session, &args),
            "favorites_assign" => self.tool_favorites_assign(session, state, &args),
            "favorite" => self.tool_favorite(session, state, &args),
            "favorites_audit" => self.tool_favorites_audit(session, &args),
            "dynamic" => self.tool_dynamic(session, &args),
            "messages" => self.tool_messages(session),
            "dm_sessions" => self.tool_dm_sessions(session, &args),
            "dm_thread" => self.tool_dm_thread(session, &args),
            "dm_send" => self.tool_dm_send(session, &args),
            "player_now" => self.tool_player_now(),
            "watch_bootstrap" => self.tool_watch_bootstrap(config, session, state, &args),
            "cue_plan" => self.tool_cue_plan(&args),
            "cue_clear" => self.tool_cue_clear(&args),
            "my_followings" => self.tool_my_followings(session, &args),
            "collect" => self.tool_collect(session, state, &args),
            "follow" => self.tool_follow(session, state, &args),
            "wait" => self.tool_wait(&args),
            "web_search" => self.tool_web_search(&args),
            other => Err(anyhow!("未知工具：{other}")),
        }?;
        if outcome.content.trim().is_empty() {
            return Err(anyhow!(
                "{} 返回了空内容（工具返回出错）",
                agent_tools::tool_label(&call.name)
            ));
        }
        Ok(outcome)
    }

    fn tool_list_videos(
        &self,
        _config: &EngineConfig,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(4, 20) as usize;
        let mut label = "首页推荐".to_string();
        let mut note = String::new();
        // The page is home-only now. Read a fresh homepage batch instead of
        // trusting old queue rows from the removed favorites source.
        let mut list: Vec<Candidate> = Vec::new();
        match runtime().block_on(agent_tools::fetch_candidates(
            session,
            "home",
            0,
            limit * 2,
        )) {
            Ok(fresh) => {
                label = fresh.label;
                list = fresh
                    .videos
                    .into_iter()
                    .filter(|video| !self.is_watched(&video.bvid).unwrap_or(false))
                    .take(limit)
                    .collect();
                if !state.chat {
                    if let Err(err) = self.enqueue_candidates(&list) {
                        note = format!("候选写入失败：{err:#}");
                    }
                }
            }
            Err(err) => {
                note = format!("读取首页推荐失败：{err:#}");
            }
        }
        state.no_candidates = list.is_empty();
        let videos: Vec<serde_json::Value> = list
            .iter()
            .map(|video| {
                serde_json::json!({
                    "bvid": video.bvid,
                    "title": clip(&video.title, 120),
                    "up_name": video.up_name,
                    "duration": mmss(video.duration_s),
                    "duration_s": video.duration_s,
                    "view": video.view,
                })
            })
            .collect();
        let output = serde_json::json!({
            "source": "home",
            "label": label,
            "count": videos.len(),
            "videos": videos,
            "note": if note.is_empty() {
                "按标题挑一个，然后调用 open_video。".to_string()
            } else {
                note
            },
        });
        Ok(AgentToolOutcome {
            content: pretty_json(&output),
            output: pretty_json(&output),
            summary: if list.is_empty() {
                "没有拿到候选视频".to_string()
            } else {
                format!("{} 条候选 · {}", list.len(), label)
            },
            images: Vec::new(),
            bytes: 0,
            rate: None,
        })
    }

    fn tool_open_video(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            bail!("open_video 需要 bvid");
        }
        if let Some(opened) = &state.opened {
            if opened.bvid == bvid {
                let output = if state.chat {
                    video_info_json(opened)
                } else {
                    open_video_json(opened)
                };
                return Ok(AgentToolOutcome {
                    content: pretty_json(&output),
                    output: pretty_json(&output),
                    summary: format!("{} · 已经打开", opened.title),
                    images: Vec::new(),
                    bytes: 0,
                    rate: None,
                });
            }
            // Chat mode may switch videos freely. Drop the per-video cache so
            // clips and scores from the previous video never leak into this one.
            state.opened = None;
            state.movie = None;
            state.clip_count = 0;
            state.clips.clear();
            state.rate = None;
        }
        self.progress_note(format!("打开视频 {bvid} · 读取信息与字幕…"));
        let comment_limit = if state.chat { 0 } else { 100 };
        let opened = runtime().block_on(agent_tools::open_video(
            session,
            &self.conclusion_gate,
            &bvid,
            comment_limit,
        ))?;
        self.agent_set_video(&opened);
        self.set_current(Some((opened.bvid.clone(), opened.title.clone())));
        if !state.chat {
            self.mark_queue_running(&opened.bvid);
        }
        let opened_bytes = opened.bytes;
        let output = if state.chat {
            video_info_json(&opened)
        } else {
            open_video_json(&opened)
        };
        let summary = if state.chat {
            format!("{} · {}", clip(&opened.title, 40), mmss(opened.duration_s))
        } else {
            format!(
                "{} · {} · 评论 {} 条 · 字幕 {} 句",
                clip(&opened.title, 40),
                mmss(opened.duration_s),
                opened.comments.len(),
                opened.cues.len()
            )
        };
        state.opened = Some(opened);
        Ok(AgentToolOutcome {
            content: pretty_json(&output),
            output: pretty_json(&output),
            summary,
            images: Vec::new(),
            bytes: opened_bytes,
            rate: None,
        })
    }

    fn tool_subtitles(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if bvid.is_empty() {
            bail!("subtitles 需要 bvid 或当前打开的视频");
        }
        let (duration_s, cues) = match state.opened.as_ref() {
            Some(opened) if opened.bvid == bvid => {
                (opened.duration_s, opened.cues.clone())
            }
            _ => {
                let opened = runtime().block_on(agent_tools::open_video(
                    session,
                    &self.conclusion_gate,
                    &bvid,
                    0,
                ))?;
                (opened.duration_s, opened.cues)
            }
        };
        let start_s = args
            .get("start_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(0)
            .min(duration_s);
        let window_s = args
            .get("window_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(120)
            .clamp(10, 600);
        let end_s = start_s.saturating_add(window_s).min(duration_s);
        let items: Vec<serde_json::Value> = cues
            .iter()
            .filter(|cue| cue.end_s > start_s as f64 && cue.start_s < end_s as f64)
            .map(|cue| {
                serde_json::json!({
                    "at": mmss(cue.start_s.max(0.0) as u64),
                    "start_s": (cue.start_s * 10.0).round() / 10.0,
                    "end_s": (cue.end_s * 10.0).round() / 10.0,
                    "text": clip(&cue.text, 300),
                })
            })
            .collect();
        let count = items.len();
        let has_more = end_s < duration_s;
        let output = serde_json::json!({
            "bvid": bvid,
            "subtitle_source": if cues.is_empty() { "none" } else { "official" },
            "start_s": start_s,
            "end_s": end_s,
            "window_s": window_s,
            "count": count,
            "has_more": has_more,
            "next_start_s": if has_more { end_s } else { duration_s },
            "cues": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!(
                "字幕 {}–{} · {} 句{}",
                mmss(start_s),
                mmss(end_s),
                count,
                if has_more { " · 还有下一段" } else { "" }
            ),
        ))
    }

    fn tool_danmaku(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if bvid.is_empty() {
            bail!("danmaku 需要 bvid 或当前打开的视频");
        }
        let (cid, duration_s) = match state.opened.as_ref() {
            Some(opened) if opened.bvid == bvid => (opened.cid, opened.duration_s),
            _ => {
                let meta = runtime().block_on(session.fish_meta(&bvid))?;
                (meta.cid, meta.duration_s)
            }
        };
        let start_s = args
            .get("start_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(0)
            .min(duration_s);
        let window_s = args
            .get("window_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(120)
            .clamp(10, 600);
        let end_s = start_s.saturating_add(window_s).min(duration_s);
        let rows = runtime().block_on(session.danmaku_range(cid, start_s, end_s));
        let total = rows.len();
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(160)
            .clamp(1, 300) as usize;
        let items: Vec<serde_json::Value> = agent_tools::sample_danmaku(&rows, limit)
            .into_iter()
            .filter_map(|item| {
                let text = clip(item.text.trim(), 160);
                if text.is_empty() {
                    return None;
                }
                Some(serde_json::json!({
                    "at_s": (item.progress_ms as f64 / 1000.0 * 10.0).round() / 10.0,
                    "at": mmss((item.progress_ms / 1000) as u64),
                    "text": text,
                }))
            })
            .collect();
        let count = items.len();
        let has_more = end_s < duration_s;
        let output = serde_json::json!({
            "bvid": bvid,
            "start_s": start_s,
            "end_s": end_s,
            "window_s": window_s,
            "total": total,
            "count": count,
            "has_more": has_more,
            "next_start_s": if has_more { end_s } else { duration_s },
            "danmaku": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!(
                "弹幕 {}–{} · {} 条{}",
                mmss(start_s),
                mmss(end_s),
                total,
                if has_more { " · 还有下一段" } else { "" }
            ),
        ))
    }

    fn tool_comments(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if bvid.is_empty() {
            bail!("comments 需要 bvid 或当前打开的视频");
        }
        let aid = match state.opened.as_ref() {
            Some(opened) if opened.bvid == bvid => opened.aid,
            _ => runtime().block_on(session.fish_meta(&bvid))?.aid,
        };
        let sort_hot = args
            .get("sort")
            .and_then(|value| value.as_str())
            .unwrap_or("hot")
            != "new";
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(40)
            .clamp(1, 100) as usize;
        let (comments, total) =
            runtime().block_on(agent_tools::fetch_comments(session, aid, sort_hot, limit))?;
        let items: Vec<serde_json::Value> = comments
            .into_iter()
            .map(|comment| {
                serde_json::json!({
                    "user": comment.user,
                    "like": comment.like,
                    "replies": comment.replies,
                    "time": comment.time,
                    "text": comment.text,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "bvid": bvid,
            "aid": aid,
            "sort": if sort_hot { "hot" } else { "new" },
            "total": total,
            "count": count,
            "comments": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("评论 · {} 条 · 共 {} 条", count, total),
        ))
    }

    fn tool_knowledge_add(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let key = args
            .get("key")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        let value = args
            .get("value")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        if key.is_empty() {
            bail!("knowledge_add 需要 key");
        }
        if value.is_empty() {
            bail!("knowledge_add 需要 value");
        }
        let item = crate::knowledge::add(key, serde_json::Value::String(value.to_string()))?;
        Ok(plain_tool_outcome(
            serde_json::json!({ "action": "add", "key": item.key }),
            format!("已新增知识：{}", item.key),
        ))
    }

    fn tool_knowledge_update(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let key = args
            .get("key")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        let value = args
            .get("value")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        if key.is_empty() {
            bail!("knowledge_update 需要 key");
        }
        if value.is_empty() {
            bail!("knowledge_update 需要 value");
        }
        let item =
            crate::knowledge::update(key, serde_json::Value::String(value.to_string()))?;
        Ok(plain_tool_outcome(
            serde_json::json!({ "action": "update", "key": item.key }),
            format!("已修改知识：{}", item.key),
        ))
    }

    fn tool_knowledge_delete(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let key = args
            .get("key")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        if key.is_empty() {
            bail!("knowledge_delete 需要 key");
        }
        crate::knowledge::delete(key)?;
        Ok(plain_tool_outcome(
            serde_json::json!({ "action": "delete", "key": key }),
            format!("已删除知识：{key}"),
        ))
    }

    fn tool_make_poster(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let mut draft: poster::PosterDraft =
            serde_json::from_value(args.clone()).context("画报参数格式不正确")?;
        if draft.bvid.trim().is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                draft.bvid = opened.bvid.clone();
                draft.cid = Some(opened.cid);
            }
        }
        if draft.bvid.trim().is_empty() {
            bail!("make_poster 需要 bvid 或当前打开的视频");
        }
        let config = self.config()?;
        let bvid = draft.bvid.clone();
        poster::start(session.clone(), config.watch.ffmpeg.clone(), draft)?;
        Ok(plain_tool_outcome(
            serde_json::json!({
                "bvid": bvid,
                "status": "running",
                "message": "后台正在生成画报，完成后会出现在画报列表。",
            }),
            "已开始生成赛博画报".to_string(),
        ))
    }

    fn tool_watch_clip(
        &self,
        config: &EngineConfig,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let (opened_bvid, opened_cid, opened_duration_s, opened_cues) = match state.opened.as_ref() {
            Some(opened) => (
                opened.bvid.clone(),
                opened.cid,
                opened.duration_s,
                opened.cues.clone(),
            ),
            None => bail!("先调用 open_video 选择视频，再调用 watch_clip"),
        };
        let bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if !bvid.is_empty() && bvid != opened_bvid {
            bail!("watch_clip 只能看当前打开的 {opened_bvid}，不能看 {bvid}");
        }
        let start_s = args
            .get("start_s")
            .and_then(|value| value.as_u64().or_else(|| value.as_f64().map(|f| f.max(0.0) as u64)))
            .unwrap_or(0);
        let duration_s = opened_duration_s.max(1);
        if start_s >= duration_s {
            bail!("start_s 超出视频时长 {}", mmss(opened_duration_s));
        }
        let interval_s = args
            .get("interval_s")
            .and_then(|value| value.as_u64().or_else(|| value.as_f64().map(|f| f.max(1.0) as u64)))
            .unwrap_or(1);
        if ![1, 5, 10, 20, 30, 60].contains(&interval_s) {
            bail!("interval_s 只能是 1 / 5 / 10 / 20 / 30 / 60 秒");
        }
        // A sheet has 30 slots (6×5). Fill every slot by deriving the end from
        // the interval instead of accepting an arbitrary shorter end_s.
        const WATCH_CLIP_FRAMES: u64 = 30;
        let requested_span = interval_s.saturating_mul(WATCH_CLIP_FRAMES);
        let desired_end_s = start_s.saturating_add(requested_span);
        let end_s = desired_end_s.min(duration_s);
        let trim_note = if end_s < desired_end_s {
            format!(
                "视频只到 {}，尾部不足 30 帧，已截到片尾",
                mmss(duration_s)
            )
        } else {
            String::new()
        };
        if end_s <= start_s {
            bail!("这段视频没有可看的画面");
        }

        let clip_cues = if state.chat { Vec::new() } else { opened_cues };
        let clip_dir = state
            .work_dir
            .join(format!("clip-{:02}", state.clip_count + 1));
        let watch = config.watch_config(true);
        let mut clip: Option<agent_tools::ClipData> = None;
        self.progress_note(format!(
            "截取 {}–{} · 读取远端切片…",
            mmss(start_s),
            mmss(end_s)
        ));
        match runtime().block_on(lab::remote_source(session, &opened_bvid, opened_cid)) {
            Ok(source) => match lab::build_range_sheets_url(
                &watch,
                &source,
                &clip_dir,
                start_s,
                end_s,
                interval_s,
                &self.cancel_current,
            ) {
                Ok(sheets) => {
                    self.progress_note(if state.chat {
                        "生成这一段画面…"
                    } else {
                        "读取这一段字幕与弹幕…"
                    });
                    match runtime().block_on(agent_tools::clip_from_sheets(
                        session,
                        opened_cid,
                        start_s,
                        end_s,
                        &clip_cues,
                        !state.chat,
                        sheets,
                    )) {
                        Ok(data) => clip = Some(data),
                        Err(err) => crate::debug_log(&format!(
                            "fish agent remote clip post bvid={opened_bvid} failed: {err:#}"
                        )),
                    }
                }
                Err(err) => crate::debug_log(&format!(
                    "fish agent remote clip bvid={opened_bvid} start={start_s} failed: {err:#}"
                )),
            },
            Err(err) => crate::debug_log(&format!(
                "fish agent remote source bvid={opened_bvid} failed: {err:#}"
            )),
        }
        if clip.is_none() {
            // Fallback for a CDN/ffmpeg combination that refuses ranged reads:
            // download the whole 720P movie once, then cut locally.
            self.progress_note("远端切片失败，下载整片后重试…".to_string());
            if state.movie.is_none() {
                let movie_dir = state.work_dir.join("video");
                let movie = runtime().block_on(lab::download_movie(
                    &watch,
                    session,
                    &opened_bvid,
                    opened_cid,
                    &movie_dir,
                    None,
                    self.cancel_current.clone(),
                ))?;
                state.network_bytes = state.network_bytes.saturating_add(movie.bytes);
                state.movie = Some(movie);
            }
            clip = Some(runtime().block_on(agent_tools::build_clip(
                &watch,
                session,
                state.movie.as_ref().expect("movie cached"),
                opened_cid,
                &clip_dir,
                start_s,
                end_s,
                interval_s,
                &clip_cues,
                !state.chat,
                &self.cancel_current,
            ))?);
        }
        let clip = clip.expect("clip produced");
        state.clip_count += 1;
        let mut images = Vec::new();
        for (index, sheet) in clip.sheets.iter().enumerate() {
            let bytes = std::fs::metadata(&sheet.path)
                .map(|meta| meta.len())
                .unwrap_or(0);
            images.push(self.register_agent_image(
                sheet.path.clone(),
                &format!(
                    "{}–{} · 第 {} 张",
                    mmss(sheet.from_s),
                    mmss(sheet.to_s),
                    index + 1
                ),
                sheet.width,
                sheet.height,
                bytes,
            ));
        }
        let subtitle_json: Vec<serde_json::Value> = clip
            .subtitles
            .iter()
            .map(|segment| {
                serde_json::json!({
                    "at": mmss(segment.start_s.max(0.0) as u64),
                    "text": segment.text,
                })
            })
            .collect();
        let danmaku_json: Vec<serde_json::Value> = clip
            .danmaku
            .iter()
            .map(|line| {
                serde_json::json!({
                    "at_s": (line.at_s * 10.0).round() / 10.0,
                    "text": line.text,
                })
            })
            .collect();
        let image_note = if images.is_empty() { "没有画面" } else { "拼接画面随后附上" };
        let note = if trim_note.is_empty() {
            image_note.to_string()
        } else {
            format!("{trim_note}；{image_note}")
        };
        let mut output = serde_json::json!({
            "bvid": opened_bvid,
            "start_s": clip.start_s,
            "end_s": clip.end_s,
            "requested_span_s": requested_span,
            "clamped": !trim_note.is_empty(),
            "focus": args.get("focus").and_then(|value| value.as_str()).unwrap_or(""),
            "frame_count": clip.frame_count,
            "image_count": images.len(),
            "interval_s": interval_s,
            "frames_per_sheet": 30,
            "sheet_count": images.len(),
            "note": note,
        });
        if !state.chat {
            output["subtitle_source"] = serde_json::json!(if clip.subtitles.is_empty() {
                "none"
            } else {
                "official"
            });
            output["subtitles"] = serde_json::json!(subtitle_json);
            output["danmaku_total"] = serde_json::json!(clip.danmaku_total);
            output["danmaku"] = serde_json::json!(danmaku_json);
        }
        state.clips.push(AgentClipRecord {
            start_s: clip.start_s,
            end_s: clip.end_s,
            subtitles: clip.subtitles.len(),
            danmaku: clip.danmaku_total,
            frames: clip.frame_count,
            sheets: clip.sheets.len(),
            subtitle_text: clip
                .subtitles
                .iter()
                .map(|segment| {
                    format!(
                        "[{}] {}",
                        mmss(segment.start_s.max(0.0) as u64),
                        segment.text.trim()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            danmaku_sample: clip
                .danmaku
                .first()
                .map(|line| line.text.clone())
                .unwrap_or_default(),
        });
        let mut summary = if state.chat {
            format!(
                "{}–{} · 每 {}s · {} 帧 / {} 张",
                mmss(clip.start_s),
                mmss(clip.end_s),
                interval_s,
                clip.frame_count,
                images.len()
            )
        } else {
            format!(
                "{}–{} · 每 {}s · 字幕 {} 句 · 弹幕 {} 条（{} 帧 / {} 张）",
                mmss(clip.start_s),
                mmss(clip.end_s),
                interval_s,
                clip.subtitles.len(),
                clip.danmaku_total,
                clip.frame_count,
                images.len()
            )
        };
        if !trim_note.is_empty() {
            summary.push_str(" · ");
            summary.push_str(&trim_note);
        }
        Ok(AgentToolOutcome {
            content: pretty_json(&output),
            output: pretty_json(&output),
            summary,
            images,
            bytes: clip.bytes,
            rate: None,
        })
    }

    fn tool_rate_video(
        &self,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let opened_bvid = match state.opened.as_ref() {
            Some(opened) => opened.bvid.clone(),
            None => bail!("还没有打开视频，不能打分"),
        };
        let bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if !bvid.is_empty() && bvid != opened_bvid {
            bail!("rate_video 的 bvid 不是当前视频 {opened_bvid}");
        }
        if args.get("score").is_none() || args.get("verdict").is_none() {
            bail!("rate_video 需要 score 和 verdict");
        }
        let mut rate = parse_verdict(&args.to_string());
        if rate.verdict == "也许" && args.get("verdict").and_then(|v| v.as_str()) != Some("也许") {
            bail!("verdict 只能是 看 / 不看 / 也许");
        }
        if rate.one_line.trim().is_empty() {
            rate.one_line = "Agent 没有写一句话结论".to_string();
        }
        let output = serde_json::json!({
            "accepted": true,
            "bvid": opened_bvid,
            "score": rate.score,
            "verdict": rate.verdict,
            "one_line": rate.one_line,
            "note": "评分卡已生成。",
        });
        let summary = format!("{} · {:.1} 分 · {}", rate.verdict, rate.score, rate.one_line);
        state.rate = Some(rate.clone());
        Ok(AgentToolOutcome {
            content: pretty_json(&output),
            output: pretty_json(&output),
            summary,
            images: Vec::new(),
            bytes: 0,
            rate: Some(rate),
        })
    }

    fn tool_search_videos(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let keyword = args
            .get("keyword")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if keyword.is_empty() {
            bail!("search_videos 需要 keyword");
        }
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(1, 20) as usize;
        let order = args
            .get("order")
            .and_then(|value| value.as_str())
            .unwrap_or("totalrank");
        let page = runtime().block_on(session.search_video(&keyword, 1, order, limit as i64))?;
        let items: Vec<serde_json::Value> = page
            .items
            .into_iter()
            .take(limit)
            .map(|video| {
                serde_json::json!({
                    "bvid": video.bvid,
                    "title": clip(&video.title, 120),
                    "up_name": video.author,
                    "up_mid": video.mid,
                    "duration": video.duration,
                    "view": video.play,
                    "pub_ts": video.pub_ts,
                    "description": clip(&video.description, 180),
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "query": keyword.clone(),
            "order": order,
            "count": count,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("搜索「{}」· {} 条", keyword, count),
        ))
    }

    fn tool_search_users(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let keyword = args
            .get("keyword")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if keyword.is_empty() {
            bail!("search_users 需要 keyword");
        }
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(8)
            .clamp(1, 20) as usize;
        let page = runtime().block_on(session.search_user(&keyword, 1, limit as i64))?;
        let items: Vec<serde_json::Value> = page
            .items
            .into_iter()
            .take(limit)
            .map(|user| {
                serde_json::json!({
                    "mid": user.mid,
                    "name": user.uname,
                    "fans": user.fans,
                    "videos": user.videos,
                    "sign": clip(&user.usign, 160),
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "query": keyword.clone(),
            "count": count,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("搜索「{}」· {} 位 UP", keyword, count),
        ))
    }

    fn tool_browse(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let source = args
            .get("source")
            .and_then(|value| value.as_str())
            .unwrap_or("ranking");
        let rid = args.get("rid").and_then(|value| value.as_i64()).unwrap_or(0);
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(12)
            .clamp(1, 30) as usize;
        let page_no = args
            .get("page")
            .and_then(|value| value.as_u64())
            .unwrap_or(1)
            .max(1) as i64;
        let (label, items) = match source {
            "ranking" => {
                let videos = runtime().block_on(session.ranking(rid))?;
                let items: Vec<serde_json::Value> = videos
                    .into_iter()
                    .take(limit)
                    .map(|video| {
                        serde_json::json!({
                            "bvid": video.bvid,
                            "title": clip(&video.title, 120),
                            "up_name": video.owner,
                            "up_mid": video.owner_mid,
                            "view": video.view,
                            "duration_s": video.duration,
                            "pub_ts": video.pub_ts,
                        })
                    })
                    .collect();
                (format!("全站排行 rid={rid}"), items)
            }
            "region" => {
                let cards = runtime().block_on(session.region_latest(rid, page_no, limit as i64))?;
                let items: Vec<serde_json::Value> = cards
                    .items
                    .into_iter()
                    .take(limit)
                    .map(|video| {
                        serde_json::json!({
                            "bvid": video.bvid,
                            "title": clip(&video.title, 120),
                            "up_name": video.owner,
                            "up_mid": video.owner_mid,
                            "view": video.view,
                            "duration_s": video.duration,
                            "pub_ts": video.pub_ts,
                        })
                    })
                    .collect();
                (format!("分区最新 rid={rid}"), items)
            }
            "hot_search" => {
                let rows = runtime().block_on(session.hot_search())?;
                let items: Vec<serde_json::Value> = rows
                    .into_iter()
                    .take(limit)
                    .map(|row| {
                        serde_json::json!({
                            "keyword": row.keyword,
                            "show_name": row.show_name,
                        })
                    })
                    .collect();
                ("热搜".to_string(), items)
            }
            other => bail!("browse 不支持 source={other}"),
        };
        let count = items.len();
        let output = serde_json::json!({
            "source": source,
            "label": label.clone(),
            "count": count,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("{} · {} 条", label, count),
        ))
    }

    fn resolve_up_mid(
        &self,
        session: &Arc<Session>,
        state: &AgentRunState,
        args: &serde_json::Value,
    ) -> Result<(i64, Vec<serde_json::Value>)> {
        let mut mid = args.get("mid").and_then(|value| value.as_i64()).unwrap_or(0);
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let keyword = args
            .get("keyword")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() && keyword.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if mid <= 0 && !bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                if opened.bvid == bvid {
                    mid = opened.up_mid as i64;
                }
            }
            if mid <= 0 {
                mid = runtime().block_on(session.fish_meta(&bvid))?.up_mid as i64;
            }
        }
        let mut candidates = Vec::new();
        if mid <= 0 {
            if keyword.is_empty() {
                bail!("需要 mid、keyword 或当前视频");
            }
            let page = runtime().block_on(session.search_user(&keyword, 1, 6))?;
            candidates = page
                .items
                .iter()
                .map(|user| {
                    serde_json::json!({
                        "mid": user.mid,
                        "name": user.uname,
                        "fans": user.fans,
                    })
                })
                .collect();
            let Some(first) = page.items.first() else {
                bail!("没有找到 UP 主：{keyword}");
            };
            mid = first.mid;
        }
        Ok((mid, candidates))
    }

    fn tool_up_info(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let (mid, candidates) = self.resolve_up_mid(session, state, args)?;
        let info = runtime().block_on(session.space_info(mid))?;
        let relation = runtime().block_on(session.relation_state(mid)).unwrap_or(0);
        let name = info.name.clone();
        let fans = info.fans;
        let output = serde_json::json!({
            "mid": mid,
            "name": info.name,
            "face": info.face,
            "sign": clip(&info.sign, 240),
            "level": info.level,
            "fans": fans,
            "friend": info.friend,
            "official": info.official,
            "vip": info.vip,
            "following": relation != 0,
            "relation_state": relation,
            "candidates": candidates,
        });
        Ok(plain_tool_outcome(
            output,
            format!("{name} · {fans} 粉丝"),
        ))
    }

    fn tool_up_videos(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let (mid, _) = self.resolve_up_mid(session, state, args)?;
        let order_arg = args
            .get("order")
            .and_then(|value| value.as_str())
            .unwrap_or("pubdate");
        let order = if order_arg == "click" {
            crate::bilibili::UpOrder::Plays
        } else {
            crate::bilibili::UpOrder::Newest
        };
        let page = args
            .get("page")
            .and_then(|value| value.as_u64())
            .unwrap_or(1)
            .max(1) as u32;
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(20)
            .clamp(1, 30) as usize;
        let (videos, has_more) = runtime().block_on(session.up_videos(mid, order, page))?;
        let items: Vec<serde_json::Value> = videos
            .into_iter()
            .take(limit)
            .map(|video| {
                serde_json::json!({
                    "bvid": video.bvid,
                    "title": clip(&video.title, 120),
                    "cover": video.pic,
                    "up_name": video.owner,
                    "up_mid": video.owner_mid,
                    "view": video.view,
                    "duration_s": video.duration,
                    "pub_ts": video.pub_ts,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "mid": mid,
            "order": if order == crate::bilibili::UpOrder::Plays { "click" } else { "pubdate" },
            "page": page,
            "page_size": 30,
            "has_more": has_more,
            "count": count,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("UP {mid} · 第 {page} 页 · {count} 个视频"),
        ))
    }

    fn tool_related_videos(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(1, 20) as usize;
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            bvid = state
                .opened
                .as_ref()
                .map(|opened| opened.bvid.clone())
                .ok_or_else(|| anyhow!("related_videos 需要 bvid 或先打开一个视频"))?;
        }
        let rows = runtime().block_on(session.related(&bvid))?;
        let items: Vec<serde_json::Value> = rows
            .into_iter()
            .take(limit)
            .map(|video| {
                serde_json::json!({
                    "bvid": video.bvid,
                    "title": clip(&video.title, 120),
                    "up_name": video.owner,
                    "up_mid": video.owner_mid,
                    "view": video.view,
                    "duration_s": video.duration,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "bvid": bvid.clone(),
            "count": count,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("{} 的相关推荐 · {} 条", bvid, count),
        ))
    }

    fn tool_search_in_video(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let opened = state
            .opened
            .as_ref()
            .ok_or_else(|| anyhow!("先用 open_video 打开一个视频"))?;
        let query = args
            .get("query")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if query.is_empty() {
            bail!("search_in_video 需要 query");
        }
        let scope = args
            .get("scope")
            .and_then(|value| value.as_str())
            .unwrap_or("all");
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(20)
            .clamp(1, 30) as usize;
        let needle = query.to_lowercase();
        let mut subtitles = Vec::new();
        let mut comments = Vec::new();
        let mut danmaku = Vec::new();
        if scope == "all" || scope == "subtitle" {
            for cue in &opened.cues {
                if cue.text.to_lowercase().contains(&needle) {
                    subtitles.push(serde_json::json!({
                        "at": mmss(cue.start_s.max(0.0) as u64),
                        "start_s": cue.start_s,
                        "text": clip(&cue.text, 220),
                    }));
                    if subtitles.len() >= limit {
                        break;
                    }
                }
            }
        }
        if scope == "all" || scope == "comment" {
            let comments_to_search = if opened.comments.is_empty() {
                runtime()
                    .block_on(agent_tools::fetch_comments(session, opened.aid, true, 100))
                    .map(|(comments, _)| comments)
                    .unwrap_or_default()
            } else {
                opened.comments.clone()
            };
            for comment in &comments_to_search {
                if comment.text.to_lowercase().contains(&needle) {
                    comments.push(serde_json::json!({
                        "user": comment.user,
                        "like": comment.like,
                        "text": clip(&comment.text, 240),
                    }));
                    if comments.len() >= limit {
                        break;
                    }
                }
            }
        }
        if scope == "all" || scope == "danmaku" {
            let rows = runtime().block_on(session.danmaku_range(
                opened.cid,
                0,
                opened.duration_s,
            ));
            for item in rows {
                if item.text.to_lowercase().contains(&needle) {
                    danmaku.push(serde_json::json!({
                        "at": mmss((item.progress_ms / 1000) as u64),
                        "at_s": item.progress_ms as f64 / 1000.0,
                        "text": clip(&item.text, 160),
                    }));
                    if danmaku.len() >= limit {
                        break;
                    }
                }
            }
        }
        let subtitle_count = subtitles.len();
        let comment_count = comments.len();
        let danmaku_count = danmaku.len();
        let output = serde_json::json!({
            "bvid": opened.bvid,
            "query": query.clone(),
            "scope": scope,
            "subtitles": subtitles,
            "comments": comments,
            "danmaku": danmaku,
        });
        Ok(plain_tool_outcome(
            output,
            format!(
                "「{}」· 字幕 {} · 评论 {} · 弹幕 {}",
                query, subtitle_count, comment_count, danmaku_count
            ),
        ))
    }

    fn tool_video_peaks(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let opened = state
            .opened
            .as_ref()
            .ok_or_else(|| anyhow!("先用 open_video 打开一个视频"))?;
        let window_s = args
            .get("window_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(30)
            .clamp(10, 120);
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(5)
            .clamp(1, 10) as usize;
        let rows = runtime().block_on(session.danmaku_range(
            opened.cid,
            0,
            opened.duration_s,
        ));
        let mut buckets: HashMap<u64, (usize, Vec<String>)> = HashMap::new();
        for item in rows {
            let at_s = (item.progress_ms / 1000) as u64;
            let bucket = at_s / window_s;
            let entry = buckets.entry(bucket).or_insert((0, Vec::new()));
            entry.0 += 1;
            if entry.1.len() < 3 && !item.text.trim().is_empty() {
                entry.1.push(clip(&item.text, 90));
            }
        }
        let mut peaks: Vec<(u64, usize, Vec<String>)> = buckets
            .into_iter()
            .map(|(bucket, (count, samples))| (bucket, count, samples))
            .collect();
        peaks.sort_by(|a, b| b.1.cmp(&a.1));
        let items: Vec<serde_json::Value> = peaks
            .into_iter()
            .take(limit)
            .map(|(bucket, count, samples)| {
                let start_s = bucket * window_s;
                serde_json::json!({
                    "at": format!("{}–{}", mmss(start_s), mmss(start_s + window_s)),
                    "start_s": start_s,
                    "danmaku_count": count,
                    "samples": samples,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "bvid": opened.bvid,
            "window_s": window_s,
            "peaks": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("{} 的弹幕峰值 · 前 {} 段", opened.title.chars().take(18).collect::<String>(), count),
        ))
    }

    fn tool_history(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let source = args
            .get("source")
            .and_then(|value| value.as_str())
            .unwrap_or("history");
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(1, 30) as usize;
        let (label, present, has_more, items) = match source {
            "history" => {
                let page = runtime().block_on(session.history(0, 0, ""))?;
                let has_more = page.has_more;
                let items: Vec<serde_json::Value> = page
                    .items
                    .into_iter()
                    .take(limit)
                    .map(|row| {
                        serde_json::json!({
                            "bvid": row.bvid,
                            "title": clip(&row.title, 120),
                            "up_name": row.author,
                            "duration_s": row.duration,
                            "progress_s": row.progress,
                            "cid": row.cid,
                        })
                    })
                    .collect();
                ("观看历史", "history", has_more, items)
            }
            "watch_later" => {
                let page = runtime().block_on(session.toview())?;
                let items: Vec<serde_json::Value> = page
                    .items
                    .into_iter()
                    .take(limit)
                    .map(|row| {
                        serde_json::json!({
                            "bvid": row.bvid,
                            "aid": row.aid,
                            "title": clip(&row.title, 120),
                            "up_name": row.owner,
                            "duration_s": row.duration,
                            "view": row.view,
                        })
                    })
                    .collect();
                ("稍后再看", "watch_later", false, items)
            }
            other => bail!("history 不支持 source={other}"),
        };
        let count = items.len();
        let output = serde_json::json!({
            "source": present,
            "label": label,
            "count": count,
            "has_more": has_more,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("{} · {} 条", label, count),
        ))
    }

    fn tool_favorites(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let folder_id = args
            .get("folder_id")
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        if folder_id <= 0 {
            // `fav_folders` intentionally drops the default folder for the
            // 收藏夹推荐 stream. The Agent needs to see and read it too, so the
            // tool uses the full picker list and tags the default row.
            let folders = runtime().block_on(session.fav_folders_all(0))?;
            let items: Vec<serde_json::Value> = folders
                .into_iter()
                .map(|folder| {
                    serde_json::json!({
                        "folder_id": folder.id,
                        "name": folder.name,
                        "count": folder.count,
                        "is_default": folder.is_default(),
                    })
                })
                .collect();
            let count = items.len();
            return Ok(plain_tool_outcome(
                serde_json::json!({
                    "folder_id": 0,
                    "label": "收藏夹分类",
                    "count": count,
                    "items": items,
                }),
                format!("收藏夹分类 · {count} 个"),
            ));
        }
        let page = args
            .get("page")
            .and_then(|value| value.as_u64())
            .unwrap_or(1)
            .clamp(1, 100_000) as i64;
        // The favourites list endpoint rejects ps > 20 with -400; 20 is the
        // real page size even though other feed endpoints accept up to 50.
        let page_size = args
            .get("page_size")
            .or_else(|| args.get("limit"))
            .and_then(|value| value.as_u64())
            .unwrap_or(20)
            .clamp(1, 20) as i64;
        let folders = favorite_folders(session)?;
        let folder = folders
            .iter()
            .find(|folder| folder.id == folder_id)
            .cloned()
            .ok_or_else(|| anyhow!("找不到收藏夹 folder_id={folder_id}"))?;
        let page_data = runtime().block_on(session.fav_list(folder_id, page, page_size))?;
        let items: Vec<serde_json::Value> = page_data
            .items
            .into_iter()
            .map(|row| {
                serde_json::json!({
                    "bvid": row.bvid,
                    "title": clip(&row.title, 120),
                    "up_name": row.upper,
                    "duration_s": row.duration,
                    "view": row.play,
                })
            })
            .collect();
        let count = items.len();
        let total = folder.count as u64;
        let total_pages = if page_size > 0 {
            (total + page_size as u64 - 1) / page_size as u64
        } else {
            0
        };
        let next_page = page_data.has_more.then_some(page + 1);
        let output = serde_json::json!({
            "folder_id": folder_id,
            "label": folder.name,
            "page": page,
            "page_size": page_size,
            "count": count,
            "total": total,
            "total_pages": total_pages,
            "has_more": page_data.has_more,
            "next_page": next_page,
            "items": items,
        });
        let summary = format!(
            "{} · 第 {page}/{total_pages} 页 · {count} 条{}",
            folder.name,
            if page_data.has_more { " · 还有下一页" } else { "" }
        );
        Ok(plain_tool_outcome(output, summary))
    }

    /// Add / remove / overwrite one video's favourite membership. This is
    /// deliberately separate from `collect`, which now only does like / coin.
    fn tool_favorite(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let action = args
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !matches!(action.as_str(), "add" | "remove" | "set") {
            bail!("favorite 需要 action=add / remove / set");
        }
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if bvid.is_empty() {
            bail!("favorite 需要 bvid 或当前打开的视频");
        }
        let folders = favorite_folders(session)?;
        let folders_arg = args.get("folders");
        if action == "set" && folders_arg.is_none() {
            bail!("set 需要 folders；取消全部收藏请传空数组");
        }
        let target = favorite_targets(&folders, folders_arg, action == "add")?;
        if action == "add" && target.is_empty() {
            bail!("add 需要至少一个收藏夹");
        }
        let (aid, change) = resolve_favorite_change(
            session, state, &bvid, &folders, &target, &action,
        )?;
        let added_names = change
            .added
            .iter()
            .map(|folder| folder.name.clone())
            .collect::<Vec<_>>()
            .join("、");
        let removed_names = change
            .removed
            .iter()
            .map(|folder| folder.name.clone())
            .collect::<Vec<_>>()
            .join("、");
        let summary = match action.as_str() {
            "add" if !added_names.is_empty() => format!("已收藏到 {added_names}"),
            "add" => "已经在目标收藏夹里".to_string(),
            "remove" if !removed_names.is_empty() => format!("已从 {removed_names} 移除"),
            "remove" => "没有需要移除的收藏夹".to_string(),
            "set" => format!(
                "收藏已覆盖{}",
                if added_names.is_empty() && removed_names.is_empty() {
                    "，没有变化".to_string()
                } else {
                    format!(
                        "：+{} / -{}",
                        if added_names.is_empty() { "无".to_string() } else { added_names },
                        if removed_names.is_empty() { "无".to_string() } else { removed_names }
                    )
                }
            ),
            _ => "收藏已更新".to_string(),
        };
        Ok(plain_tool_outcome(
            serde_json::json!({
                "action": action,
                "bvid": bvid,
                "aid": aid,
                "folders": target.iter().map(favorite_folder_json).collect::<Vec<_>>(),
                "added": change.added.iter().map(favorite_folder_json).collect::<Vec<_>>(),
                "removed": change.removed.iter().map(favorite_folder_json).collect::<Vec<_>>(),
            }),
            summary,
        ))
    }

    /// Create, rename or delete an empty favourite folder. The default folder
    /// is protected from deletion; an empty folder is verified from the live
    /// resource list, not just from the folder's cached media_count.
    fn tool_favorites_manage(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let action = args
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !matches!(action.as_str(), "create" | "rename" | "delete_empty") {
            bail!("favorites_manage 需要 action=create / rename / delete_empty");
        }
        let folders = favorite_folders(session)?;
        let title = || -> Result<String> {
            let title = args
                .get("title")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if title.is_empty() {
                bail!("需要收藏夹名称 title");
            }
            if title.chars().count() > 40 {
                bail!("收藏夹名称最多 40 个字");
            }
            Ok(title)
        };
        match action.as_str() {
            "create" => {
                let title = title()?;
                if let Some(existing) = folders
                    .iter()
                    .find(|folder| folder.name.trim().eq_ignore_ascii_case(&title))
                {
                    bail!("已经有同名收藏夹「{}」（{}）", existing.name, existing.id);
                }
                let privacy = args
                    .get("privacy")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0)
                    .clamp(0, 1);
                let id = runtime().block_on(session.fav_create(&title, privacy))?;
                Ok(plain_tool_outcome(
                    serde_json::json!({
                        "action": "create",
                        "folder_id": id,
                        "name": title,
                        "privacy": privacy,
                        "count": 0,
                    }),
                    format!("已新建收藏夹「{title}」（{id}）"),
                ))
            }
            "rename" => {
                let new_title = title()?;
                let selector = args
                    .get("folder_id")
                    .or_else(|| args.get("folder"))
                    .ok_or_else(|| anyhow!("rename 需要 folder_id 或 folder（当前名称）"))?;
                let folder = resolve_favorite_folder(&folders, selector)?;
                if let Some(existing) = folders.iter().find(|item| {
                    item.id != folder.id && item.name.trim().eq_ignore_ascii_case(&new_title)
                }) {
                    bail!("已经有同名收藏夹「{}」（{}）", existing.name, existing.id);
                }
                if folder.name.trim() == new_title {
                    bail!("新名称和当前名称相同");
                }
                runtime().block_on(session.fav_folder_rename(folder.id, &new_title))?;
                Ok(plain_tool_outcome(
                    serde_json::json!({
                        "action": "rename",
                        "folder_id": folder.id,
                        "old_name": folder.name,
                        "name": new_title,
                    }),
                    format!("已将「{}」改名为「{new_title}」", folder.name),
                ))
            }
            "delete_empty" => {
                let selector = args
                    .get("folder_id")
                    .or_else(|| args.get("folder"))
                    .ok_or_else(|| anyhow!("delete_empty 需要 folder_id 或 folder（名称）"))?;
                let folder = resolve_favorite_folder(&folders, selector)?;
                if folder.is_default() {
                    bail!("默认收藏夹不能删除");
                }
                if folder.count > 0 {
                    bail!(
                        "「{}」还有 {} 条视频，不是空收藏夹；先移动或取消收藏后再删",
                        folder.name,
                        folder.count
                    );
                }
                let (rows, _) = runtime().block_on(session.fav_items(folder.id, 1))?;
                if !rows.is_empty() {
                    bail!(
                        "「{}」实际还有 {} 条视频，拒绝删除；请刷新后先清空",
                        folder.name,
                        rows.len()
                    );
                }
                runtime().block_on(session.fav_folder_delete(folder.id))?;
                Ok(plain_tool_outcome(
                    serde_json::json!({
                        "action": "delete_empty",
                        "folder_id": folder.id,
                        "name": folder.name,
                        "verified_empty": true,
                    }),
                    format!("已删除空收藏夹「{}」", folder.name),
                ))
            }
            _ => unreachable!(),
        }
    }

    /// Batch overwrite: `assignments` maps each bvid to its complete target
    /// favourite folders. Videos not named in the dictionary are untouched.
    fn tool_favorites_assign(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let assignments = args
            .get("assignments")
            .and_then(|value| value.as_object())
            .ok_or_else(|| anyhow!("favorites_assign 需要 assignments 字典"))?;
        if assignments.is_empty() {
            bail!("assignments 不能为空");
        }
        if assignments.len() > 30 {
            bail!("一次最多覆盖 30 个视频，请分批调用");
        }
        let folders = favorite_folders(session)?;
        // Resolve every folder selector before writing, so a bad name cannot
        // leave a half-applied batch behind. The aid is resolved per video:
        // deleted videos only have an aid in the folder list.
        let mut prepared = Vec::new();
        for (bvid, value) in assignments {
            let bvid = bvid.trim().to_string();
            if bvid.is_empty() {
                bail!("assignments 里有空 bvid");
            }
            let target = favorite_targets(&folders, Some(value), false)?;
            prepared.push((bvid, target));
        }
        let total = prepared.len();
        let mut updated = Vec::new();
        let mut errors = Vec::new();
        let mut changed = 0usize;
        for (bvid, target) in prepared {
            match resolve_favorite_change(session, state, &bvid, &folders, &target, "set") {
                Ok((aid, change)) => {
                    if !change.added.is_empty() || !change.removed.is_empty() {
                        changed += 1;
                    }
                    updated.push(serde_json::json!({
                        "bvid": bvid,
                        "aid": aid,
                        "added": change.added.iter().map(favorite_folder_json).collect::<Vec<_>>(),
                        "removed": change.removed.iter().map(favorite_folder_json).collect::<Vec<_>>(),
                        "final": target.iter().map(favorite_folder_json).collect::<Vec<_>>(),
                    }));
                }
                Err(error) => {
                    errors.push(serde_json::json!({
                        "bvid": bvid,
                        "error": clip(&format!("{error:#}"), 300),
                    }));
                }
            }
        }
        Ok(plain_tool_outcome(
            serde_json::json!({
                "mode": "overwrite",
                "videos": total,
                "changed": changed,
                "unchanged": total.saturating_sub(changed + errors.len()),
                "updated": updated,
                "errors": errors,
            }),
            format!(
                "覆盖 {} 个视频 · {} 个已更新{}",
                total,
                changed,
                if errors.is_empty() {
                    String::new()
                } else {
                    format!(" · {} 个失败", errors.len())
                }
            ),
        ))
    }

    /// Read-only folder audit for the passive “整理收藏夹” task. It samples the
    /// newest page of each folder instead of walking every page: enough to spot
    /// empty, oversized, mixed-topic and duplicated folders without spending a
    /// hundred requests.
    fn tool_favorites_audit(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let max_folders = args
            .get("max_folders")
            .and_then(|value| value.as_u64())
            .unwrap_or(20)
            .clamp(1, 30) as usize;
        let sample = args
            .get("sample")
            .and_then(|value| value.as_u64())
            .unwrap_or(8)
            .clamp(1, 20) as usize;
        // The full picker list includes the default folder (`默认收藏夹`),
        // which the 收藏夹推荐 stream intentionally hides. It is usually the
        // largest folder, so audit it too.
        let folders = runtime().block_on(session.fav_folders_all(0))?;
        let videos_total: u64 = folders.iter().map(|folder| folder.count as u64).sum();
        let empty_folders: Vec<serde_json::Value> = folders
            .iter()
            .filter(|folder| folder.count == 0)
            .map(|folder| {
                serde_json::json!({
                    "folder_id": folder.id,
                    "name": folder.name,
                    "is_default": folder.is_default(),
                })
            })
            .collect();
        let empty_removable = folders
            .iter()
            .filter(|folder| folder.count == 0 && !folder.is_default())
            .count();
        let mut selected: Vec<_> = folders
            .iter()
            .filter(|folder| folder.count > 0)
            .collect();
        selected.sort_by(|a, b| b.count.cmp(&a.count));
        selected.truncate(max_folders);
        let mut audited = Vec::new();
        let mut owners: HashMap<String, Vec<String>> = HashMap::new();
        let mut suggestions: Vec<String> = Vec::new();
        let mut pushed = std::collections::HashSet::new();
        let mut push_suggestion = |text: String| {
            if pushed.insert(text.clone()) {
                suggestions.push(text);
            }
        };
        for folder in selected {
            let rows = match runtime().block_on(session.fav_items(folder.id, 1)) {
                Ok((rows, _)) => rows,
                Err(error) => {
                    audited.push(serde_json::json!({
                        "folder_id": folder.id,
                        "name": folder.name,
                        "count": folder.count,
                        "error": clip(&format!("{error:#}"), 160),
                    }));
                    continue;
                }
            };
            let rows: Vec<_> = rows.into_iter().take(sample).collect();
            let mut up_counts: HashMap<String, usize> = HashMap::new();
            let mut long_samples = 0usize;
            let mut duration_total = 0u64;
            let mut samples = Vec::new();
            for row in &rows {
                if row.duration >= 3_600 {
                    long_samples += 1;
                }
                duration_total = duration_total.saturating_add(row.duration);
                if !row.owner.trim().is_empty() {
                    *up_counts.entry(row.owner.clone()).or_insert(0) += 1;
                }
                owners
                    .entry(row.bvid.clone())
                    .or_default()
                    .push(folder.name.clone());
                samples.push(serde_json::json!({
                    "bvid": row.bvid,
                    "title": clip(&row.title, 100),
                    "up_name": row.owner,
                    "duration_s": row.duration,
                    "view": row.view,
                }));
            }
            let mut top_ups: Vec<(String, usize)> = up_counts.into_iter().collect();
            top_ups.sort_by(|a, b| b.1.cmp(&a.1));
            let top_ups: Vec<serde_json::Value> = top_ups
                .into_iter()
                .take(5)
                .map(|(name, count)| serde_json::json!({ "name": name, "count": count }))
                .collect();
            let avg_duration = if rows.is_empty() {
                0
            } else {
                duration_total / rows.len() as u64
            };
            if folder.count > 200 {
                push_suggestion(format!(
                    "「{}」有 {} 条，建议按主题或年代拆成 2–3 个夹子。",
                    folder.name, folder.count
                ));
            }
            if top_ups.len() >= 5 {
                push_suggestion(format!(
                    "「{}」抽样里出现 {} 个不同 UP，可能主题混杂，建议按 UP 或主题再分。",
                    folder.name,
                    top_ups.len()
                ));
            }
            if long_samples > 0 {
                push_suggestion(format!(
                    "「{}」抽样有 {} 条一小时以上的长视频，可单独放进「长看」夹子。",
                    folder.name, long_samples
                ));
            }
            audited.push(serde_json::json!({
                "folder_id": folder.id,
                "name": folder.name,
                "count": folder.count,
                "is_default": folder.is_default(),
                "sampled": rows.len(),
                "avg_duration_s": avg_duration,
                "long_samples": long_samples,
                "top_ups": top_ups,
                "samples": samples,
            }));
        }
        let duplicates: Vec<serde_json::Value> = owners
            .iter()
            .filter(|(_, names)| names.len() > 1)
            .take(20)
            .map(|(bvid, names)| {
                serde_json::json!({
                    "bvid": bvid,
                    "folders": names,
                })
            })
            .collect();
        if empty_removable > 0 {
            push_suggestion(format!(
                "有 {} 个空收藏夹，建议删除或合并，避免以后找不到地方放；默认收藏夹不要删。",
                empty_removable
            ));
        }
        if !duplicates.is_empty() {
            push_suggestion(format!(
                "抽样发现 {} 条视频同时出现在多个收藏夹，建议只保留一个主夹。",
                duplicates.len()
            ));
        }
        if videos_total > 500 {
            push_suggestion(format!(
                "全部收藏共 {} 条，已超过 500；建议先清理不看的，再按主题重组。",
                videos_total
            ));
        }
        if suggestions.is_empty() {
            suggestions.push("抽样看起来结构清楚；可以让 Agent 按主题再细看一遍。".to_string());
        }
        let count = audited.len();
        let output = serde_json::json!({
            "folders_total": folders.len(),
            "videos_total": videos_total,
            "empty_folders": empty_folders,
            "audited": audited,
            "duplicates": duplicates,
            "suggestions": suggestions,
            "read_only": true,
            "note": "这是只读审计，抽样自每个收藏夹最新一页；没有执行任何增删改。整理方案需用户确认后才能执行。"
        });
        Ok(plain_tool_outcome(
            output,
            format!("审计 {} 个收藏夹 · 共 {} 条", count, videos_total),
        ))
    }

    fn tool_dynamic(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(1, 30) as usize;
        let offset = args
            .get("offset")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let page = runtime().block_on(session.dynamic_feed(offset, "all"))?;
        let has_more = page.has_more;
        let next_offset = page.offset;
        let items: Vec<serde_json::Value> = page
            .items
            .into_iter()
            .take(limit)
            .map(|row| {
                serde_json::json!({
                    "author": row.author_name,
                    "author_mid": row.author_mid,
                    "time": row.pub_time,
                    "text": clip(&row.text, 220),
                    "bvid": row.archive_bvid,
                    "title": clip(&row.archive_title, 120),
                    "likes": row.like_count,
                    "comments": row.comment_count,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "count": count,
            "has_more": has_more,
            "next_offset": next_offset,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("关注动态 · {} 条", count),
        ))
    }

    fn tool_messages(&self, session: &Arc<Session>) -> Result<AgentToolOutcome> {
        let unread = runtime().block_on(session.msg_unread())?;
        let output = serde_json::json!({
            "total": unread.total,
            "reply": unread.reply,
            "at": unread.at,
            "like": unread.like,
        });
        Ok(plain_tool_outcome(
            output,
            format!("未读消息 · {} 条", unread.total),
        ))
    }

    /// Recent private-message sessions. The Agent needs the talker id before it
    /// can read a thread or reply, so this is the entry point for both.
    fn tool_dm_sessions(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(20)
            .clamp(1, 50) as usize;
        let sessions = runtime().block_on(session.dm_sessions())?;
        let total = sessions.len();
        let now = now();
        let offset = local_offset();
        let items: Vec<serde_json::Value> = sessions
            .into_iter()
            .take(limit)
            .map(|row| {
                let name = if row.name.trim().is_empty() {
                    "未知用户".to_string()
                } else {
                    row.name
                };
                serde_json::json!({
                    "talker_id": row.talker_id,
                    "name": name,
                    "unread": row.unread,
                    "preview": clip(&row.preview, 140),
                    "time": verdict_time_text(row.at_time, now, offset),
                    "timestamp": row.at_time,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "count": count,
            "total": total,
            "has_more": total > count,
            "sessions": items,
            "note": "按 name 找到对方后，把 talker_id 传给 dm_thread 读取上下文；回复前先读最近消息。",
        });
        Ok(plain_tool_outcome(
            output,
            format!("私信会话 · {count} 个"),
        ))
    }

    /// One page of a private-message thread, oldest to newest. `before_seqno`
    /// pages towards older messages without loading the whole conversation.
    fn tool_dm_thread(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let talker_id = args
            .get("talker_id")
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        if talker_id <= 0 {
            bail!("dm_thread 需要 talker_id（对方的 UID）");
        }
        let before = args
            .get("before_seqno")
            .and_then(|value| value.as_i64())
            .filter(|value| *value > 0);
        let page = runtime().block_on(async {
            match before {
                Some(end_seqno) => session.dm_messages_before(talker_id, end_seqno).await,
                None => session.dm_messages(talker_id).await,
            }
        })?;
        let my_mid = runtime().block_on(session.account_mid())?;
        let now = now();
        let offset = local_offset();
        let messages: Vec<serde_json::Value> = page
            .messages
            .iter()
            .map(|message| {
                let kind = if message.msg_status == 1 || message.msg_status == 2 {
                    "recalled"
                } else if message.msg_type == 18 {
                    "system"
                } else if !message.image.is_empty() {
                    "image"
                } else {
                    "text"
                };
                let text = if message.text.trim().is_empty() && kind == "image" {
                    "[图片]".to_string()
                } else {
                    clip(&message.text, 1_000)
                };
                let mine = message.sender_uid == my_mid;
                serde_json::json!({
                    "sender_uid": message.sender_uid,
                    "from": if mine { "me" } else { "them" },
                    "mine": mine,
                    "kind": kind,
                    "text": text,
                    "image": message.image,
                    "time": verdict_time_text(message.timestamp, now, offset),
                    "timestamp": message.timestamp,
                    "seqno": message.seqno,
                    "msg_type": message.msg_type,
                    "status": message.msg_status,
                })
            })
            .collect();
        let count = messages.len();
        let output = serde_json::json!({
            "talker_id": talker_id,
            "count": count,
            "has_more": page.has_more,
            "before_seqno": page.min_seqno,
            "messages": messages,
            "note": if page.has_more {
                "要读更早消息，把 before_seqno 传回来。"
            } else {
                "已经到达这段对话的最早一页。"
            },
        });
        Ok(plain_tool_outcome(
            output,
            format!("私信对话 · {count} 条"),
        ))
    }

    /// Send one text private message. The tool description and chat prompt
    /// require an explicit owner request; the recipient and text are never
    /// invented here.
    fn tool_dm_send(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let talker_id = args
            .get("talker_id")
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        if talker_id <= 0 {
            bail!("dm_send 需要 talker_id（收件人的 UID）");
        }
        let text = args
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("dm_send 需要 text");
        }
        let chars = text.chars().count();
        if chars > 500 {
            bail!("私信最多 500 字，当前 {chars} 字");
        }
        runtime().block_on(session.dm_send(talker_id, &text))?;
        let output = serde_json::json!({
            "sent": true,
            "talker_id": talker_id,
            "chars": chars,
            "text": clip(&text, 200),
        });
        Ok(plain_tool_outcome(
            output,
            format!("已发送私信 · {chars} 字"),
        ))
    }

    /// The bound watch window, its playhead and current cue sheet. This is the
    /// hand-off point between the free-form prewatch loop and the live player.
    fn tool_player_now(&self) -> Result<AgentToolOutcome> {
        let binding = self
            .watch_binding()
            .ok_or_else(|| anyhow!("请先在 Agent 的一起看面板连接播放窗口"))?;
        let cues = self
            .watch_cues
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .filter(|cue| cue.player_id == binding.player_id)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let output = serde_json::json!({
            "player_id": binding.player_id,
            "bvid": binding.bvid,
            "title": binding.title,
            "position_ms": binding.position_ms,
            "duration_ms": binding.duration_ms,
            "position": mmss(binding.position_ms / 1000),
            "duration": mmss(binding.duration_ms / 1000),
            "paused": binding.paused,
            "cues": cues,
        });
        Ok(plain_tool_outcome(
            output,
            format!(
                "一起看 · {} · {}",
                clip(&binding.title, 40),
                mmss(binding.position_ms / 1000)
            ),
        ))
    }

    /// One first-turn bundle: video info, the first window's subtitles and
    /// danmaku, and the 30-frame sheet. It removes the slow opening sequence of
    /// player_now -> open_video -> subtitles -> danmaku -> watch_clip.
    fn tool_watch_bootstrap(
        &self,
        config: &EngineConfig,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let binding = self
            .watch_binding()
            .ok_or_else(|| anyhow!("请先在 Agent 的一起看面板连接播放窗口"))?;
        let start_s = args
            .get("start_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(binding.position_ms / 1000);
        let interval_s = args
            .get("interval_s")
            .and_then(|value| value.as_u64())
            .unwrap_or(5);
        if ![1, 5, 10, 20, 30, 60].contains(&interval_s) {
            bail!("interval_s 只能是 1 / 5 / 10 / 20 / 30 / 60 秒");
        }
        let focus = args
            .get("focus")
            .and_then(|value| value.as_str())
            .unwrap_or("");

        let open = self.tool_open_video(
            session,
            state,
            &serde_json::json!({ "bvid": binding.bvid }),
        )?;
        let window_s = interval_s.saturating_mul(30);
        // Opening gifts must never be all-or-nothing: a CDN/ffmpeg failure in
        // one channel should still let the model cue from the others.
        let subtitles = self.tool_subtitles(
            session,
            state,
            &serde_json::json!({ "start_s": start_s, "window_s": window_s }),
        );
        let danmaku = self.tool_danmaku(
            session,
            state,
            &serde_json::json!({ "start_s": start_s, "window_s": window_s, "limit": 160 }),
        );
        let window_outcome = self.tool_watch_clip(
            config,
            session,
            state,
            &serde_json::json!({
                "start_s": start_s,
                "interval_s": interval_s,
                "focus": if focus.is_empty() { "一起看开局窗口" } else { focus },
            }),
        );

        let mut errors: Vec<String> = Vec::new();
        let mut bytes = open.bytes;
        let subtitles_value = match &subtitles {
            Ok(outcome) => {
                bytes = bytes.saturating_add(outcome.bytes);
                outcome.content.trim().parse::<serde_json::Value>().ok()
            }
            Err(error) => {
                errors.push(format!("字幕：{error:#}"));
                None
            }
        };
        let danmaku_value = match &danmaku {
            Ok(outcome) => {
                bytes = bytes.saturating_add(outcome.bytes);
                outcome.content.trim().parse::<serde_json::Value>().ok()
            }
            Err(error) => {
                errors.push(format!("弹幕：{error:#}"));
                None
            }
        };
        let (window_value, images, has_frames) = match window_outcome {
            Ok(outcome) => {
                bytes = bytes.saturating_add(outcome.bytes);
                (
                    outcome.content.trim().parse::<serde_json::Value>().ok(),
                    outcome.images,
                    true,
                )
            }
            Err(error) => {
                errors.push(format!("画面：{error:#}"));
                (
                    Some(serde_json::json!({
                        "error": clip(&format!("{error:#}"), 400),
                        "note": "这一窗口没有拼图；先用字幕和弹幕规划时间轴，下一次 watch_clip 再试画面。",
                    })),
                    Vec::new(),
                    false,
                )
            }
        };
        let note = if has_frames {
            "这是开局礼包。直接根据这份信息 cue_plan；后续窗口再用 watch_clip，不要重复读取开场。"
        } else {
            "开局礼包已返回文字材料，但拼图获取失败。先根据字幕和弹幕 cue_plan；后续 watch_clip 会重试画面。"
        };
        let output = serde_json::json!({
            "player_id": binding.player_id,
            "bvid": binding.bvid,
            "title": binding.title,
            "position_s": start_s,
            "window_s": window_s,
            "video": open.content.trim().parse::<serde_json::Value>().ok(),
            "subtitles": subtitles_value,
            "danmaku": danmaku_value,
            "window": window_value,
            "errors": errors,
            "note": note,
        });
        let text = pretty_json(&output);
        Ok(AgentToolOutcome {
            content: text.clone(),
            output: text,
            summary: if has_frames {
                format!("开局礼包 · {} · 30 帧", clip(&binding.title, 40))
            } else {
                format!("开局礼包 · {} · 画面暂缺", clip(&binding.title, 40))
            },
            images,
            bytes,
            rate: None,
        })
    }

    fn tool_cue_plan(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let player_id = args
            .get("player_id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if player_id.is_empty() {
            bail!("cue_plan 需要 player_id（先用 player_now 获取）");
        }
        let cues = args
            .get("cues")
            .cloned()
            .ok_or_else(|| anyhow!("cue_plan 需要 cues 数组"))?;
        let mode = args
            .get("mode")
            .and_then(|value| value.as_str())
            .unwrap_or("append");
        let saved = self.watch_plan(&player_id, &cues, mode)?;
        let count = saved.len();
        let output = serde_json::json!({
            "player_id": player_id,
            "count": count,
            "mode": mode,
            "cues": saved,
            "note": "播放器到点会触发；skip_offer 需要用户确认后才会跳转。",
        });
        Ok(plain_tool_outcome(
            output,
            format!("时间轴打点 · {count} 条"),
        ))
    }

    fn tool_cue_clear(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let player_id = args
            .get("player_id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if player_id.is_empty() {
            bail!("cue_clear 需要 player_id");
        }
        self.watch_clear(&player_id)?;
        Ok(plain_tool_outcome(
            serde_json::json!({ "player_id": player_id, "cleared": true }),
            "已清除时间轴打点",
        ))
    }

    fn tool_my_followings(
        &self,
        session: &Arc<Session>,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let page_no = args
            .get("page")
            .and_then(|value| value.as_u64())
            .unwrap_or(1)
            .max(1) as i64;
        let mid = runtime().block_on(session.account_mid())?;
        let page = runtime().block_on(session.followings(mid, page_no))?;
        let total = page.total.max(0);
        let items: Vec<serde_json::Value> = page
            .items
            .into_iter()
            .map(|user| {
                serde_json::json!({
                    "mid": user.mid,
                    "uname": user.uname,
                    "face": user.face,
                    "sign": clip(&user.sign, 120),
                    "official": user.official,
                })
            })
            .collect();
        let count = items.len();
        let output = serde_json::json!({
            "total": total,
            "page": page.page,
            "page_size": 20,
            "has_more": page.has_more,
            "items": items,
        });
        Ok(plain_tool_outcome(
            output,
            format!("关注 {total} 个 UP 主 · 第 {} 页 · {} 个", page.page, count),
        ))
    }

    fn tool_collect(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let action = args
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if action.is_empty() {
            bail!("collect 需要 action");
        }
        if !matches!(action.as_str(), "like" | "unlike" | "coin") {
            bail!("collect 只支持 like / unlike / coin；收藏请用 favorite 或 favorites_assign");
        }
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if bvid.is_empty() {
            bail!("{action} 需要 bvid 或当前打开的视频");
        }
        match action.as_str() {
            "like" | "unlike" => {
                runtime().block_on(session.like(&bvid, action == "like"))?;
            }
            "coin" => {
                let multiply = args
                    .get("multiply")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(1)
                    .clamp(1, 2);
                let select_like = args
                    .get("select_like")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                runtime().block_on(session.add_coin(&bvid, multiply, select_like))?;
            }
            _ => unreachable!(),
        }
        let summary = format!("已{}", match action.as_str() {
            "like" => "点赞",
            "unlike" => "取消点赞",
            "coin" => "投币",
            _ => "完成",
        });
        let output = serde_json::json!({
            "accepted": true,
            "action": action,
            "bvid": bvid,
        });
        Ok(plain_tool_outcome(output, summary))
    }

    /// Search the open web through DuckDuckGo's keyless HTML endpoint. The
    /// request uses a separate client and never sends the Bilibili cookies.
    fn tool_web_search(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let query = args
            .get("query")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if query.is_empty() {
            bail!("web_search 需要 query");
        }
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(6)
            .clamp(1, 10) as usize;
        let results = runtime().block_on(crate::fishwatch::websearch::search(&query, limit))?;
        let count = results.len();
        let output = serde_json::json!({
            "query": query,
            "engine": "duckduckgo",
            "results": results,
        });
        Ok(plain_tool_outcome(
            output,
            if count == 0 {
                "没有找到网页结果".to_string()
            } else {
                format!("找到 {count} 条网页结果")
            },
        ))
    }

    /// Pause between Bilibili requests. The model uses this instead of
    /// hammering the API when it has to read many pages in a row.
    fn tool_wait(&self, args: &serde_json::Value) -> Result<AgentToolOutcome> {
        let seconds = args
            .get("seconds")
            .and_then(|value| value.as_u64())
            .unwrap_or(2)
            .clamp(1, 5);
        std::thread::sleep(Duration::from_secs(seconds));
        Ok(plain_tool_outcome(
            serde_json::json!({ "waited_s": seconds }),
            format!("已等待 {seconds} 秒"),
        ))
    }

    fn tool_follow(
        &self,
        session: &Arc<Session>,
        state: &mut AgentRunState,
        args: &serde_json::Value,
    ) -> Result<AgentToolOutcome> {
        let action = args
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if !matches!(action.as_str(), "follow" | "unfollow") {
            bail!("follow 需要 action=follow 或 unfollow");
        }
        let mut mid = args.get("mid").and_then(|value| value.as_i64()).unwrap_or(0);
        let mut bvid = args
            .get("bvid")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if bvid.is_empty() {
            if let Some(opened) = state.opened.as_ref() {
                bvid = opened.bvid.clone();
            }
        }
        if mid <= 0 {
            if bvid.is_empty() {
                bail!("关注/取关需要 mid 或 bvid");
            }
            mid = runtime().block_on(session.fish_meta(&bvid))?.up_mid as i64;
        }
        if mid <= 0 {
            bail!("没有解析到 UP 的 mid");
        }
        let act = if action == "follow" { 1 } else { 2 };
        runtime().block_on(session.relation_modify(mid, act))?;
        let summary = if action == "follow" {
            "已关注".to_string()
        } else {
            "已取关".to_string()
        };
        let output = serde_json::json!({
            "accepted": true,
            "action": action,
            "mid": mid,
            "bvid": bvid,
        });
        Ok(plain_tool_outcome(output, summary))
    }

    fn enqueue_candidates(&self, videos: &[Candidate]) -> Result<()> {
        let items: Vec<FeedItem> = videos
            .iter()
            .filter(|video| !video.bvid.trim().is_empty())
            .map(|video| FeedItem {
                bvid: video.bvid.clone(),
                cid: 0,
                aid: 0,
                title: video.title.clone(),
                pic: String::new(),
                owner: video.up_name.clone(),
                owner_mid: 0,
                view: video.view,
                duration: video.duration_s,
                pub_ts: 0,
            })
            .collect();
        if items.is_empty() {
            return Ok(());
        }
        let added = self.enqueue_inner(&items, false)?;
        crate::debug_log(&format!("fish agent candidates added={added}"));
        Ok(())
    }

    fn mark_queue_running(&self, bvid: &str) {
        if let Ok(db) = self.lock_db() {
            let _ = db.execute(
                "UPDATE queue SET state = 'running', updated_at = ?2 \
                 WHERE bvid = ?1 AND state = 'pending'",
                params![bvid, now()],
            );
        }
    }

    fn save_agent_verdict(
        &self,
        config: &EngineConfig,
        state: &mut AgentRunState,
        started: Instant,
    ) -> Result<VerdictView> {
        let opened = state
            .opened
            .as_ref()
            .ok_or_else(|| anyhow!("没有打开视频"))?;
        let rate = state
            .rate
            .as_ref()
            .ok_or_else(|| anyhow!("没有拿到评分"))?;
        let total_tokens = state.total_in.saturating_add(state.total_out);
        let agent_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let coverage_s = merged_seconds(&state.clips);
        let coverage = if opened.duration_s > 0 {
            (coverage_s as f64 / opened.duration_s as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let coverage_note = format!(
            "Agent 分 {} 段看了 {} / {}",
            state.clips.len(),
            mmss(coverage_s),
            mmss(opened.duration_s)
        );
        let mut materials = Materials {
            bvid: opened.bvid.clone(),
            cid: opened.cid,
            aid: opened.aid,
            title: opened.title.clone(),
            up_mid: opened.up_mid,
            up_name: opened.up_name.clone(),
            duration_s: opened.duration_s,
            view: opened.view,
            pub_ts: opened.pub_ts,
            cover: opened.cover.clone(),
            tname: opened.tname.clone(),
            desc: opened.desc.clone(),
            transcript_source: "none".to_string(),
            comments: opened
                .comments
                .iter()
                .map(|comment| StoredComment {
                    like: comment.like,
                    text: comment.text.clone(),
                })
                .collect(),
            coverage_note: coverage_note.clone(),
            ..Materials::default()
        };
        let mut subtitle_lines = Vec::new();
        let mut danmaku_total = 0usize;
        for (index, clip) in state.clips.iter().enumerate() {
            if !clip.subtitle_text.trim().is_empty() {
                subtitle_lines.push(format!(
                    "## 第 {} 段 {}–{}\n{}",
                    index + 1,
                    mmss(clip.start_s),
                    mmss(clip.end_s),
                    clip.subtitle_text
                ));
            }
            danmaku_total += clip.danmaku;
            if clip.danmaku > 0 {
                let minute = (clip.start_s / 60) as u32;
                materials.danmaku.push(Peak {
                    minute,
                    count: clip.danmaku.min(u32::MAX as usize) as u32,
                    sample: clip.danmaku_sample.clone(),
                });
            }
        }
        if !subtitle_lines.is_empty() {
            materials.transcript = subtitle_lines.join("\n\n");
            materials.transcript_source = "official".to_string();
        }
        let frames: usize = state.clips.iter().map(|clip| clip.frames).sum();
        let sheets: usize = state.clips.iter().map(|clip| clip.sheets).sum();
        materials.frame_observations = format!(
            "Agent 看了 {} 段拼接画面：{} 帧 / {} 张拼图（每张带时间戳）。",
            state.clips.len(),
            frames,
            sheets
        );
        let subtitles: usize = state.clips.iter().map(|clip| clip.subtitles).sum();

        let steps = vec![
            StepRecord {
                id: "meta".to_string(),
                label: "元数据".to_string(),
                state: "ok".to_string(),
                detail: format!(
                    "{} · {} · {} 播放",
                    clip(&opened.title, 40),
                    mmss(opened.duration_s),
                    opened.view
                ),
                ..StepRecord::default()
            },
            StepRecord {
                id: "comments".to_string(),
                label: "评论".to_string(),
                state: "ok".to_string(),
                detail: format!(
                    "{} 条 · 弹幕 {} 条",
                    opened.comments.len(),
                    danmaku_total
                ),
                ..StepRecord::default()
            },
            StepRecord {
                id: "subtitle".to_string(),
                label: "字幕".to_string(),
                state: if subtitles > 0 { "ok" } else { "skipped" }.to_string(),
                reason: if subtitles > 0 {
                    String::new()
                } else {
                    "这个视频没有字幕".to_string()
                },
                detail: format!("{} 句", subtitles),
                ..StepRecord::default()
            },
            StepRecord {
                id: "frames".to_string(),
                label: "拼接画面".to_string(),
                state: "ok".to_string(),
                detail: format!("{} 帧 / {} 张", frames, sheets),
                ..StepRecord::default()
            },
            StepRecord {
                id: "verdict".to_string(),
                label: "Agent 判定".to_string(),
                state: "ok".to_string(),
                ms: agent_ms,
                tokens: total_tokens,
                detail: format!("{} tok", total_tokens),
                ..StepRecord::default()
            },
        ];
        let evidence = Evidence {
            channels: "meta,comments,subtitle,frames".to_string(),
            coverage,
            coverage_note,
            cost_ms: agent_ms,
            cost_bytes: state.network_bytes,
            cost_tokens: total_tokens,
            steps,
        };
        let view = VerdictView {
            bvid: materials.bvid.clone(),
            title: materials.title.clone(),
            up_name: materials.up_name.clone(),
            cover: materials.cover.clone(),
            score: rate.score,
            verdict: rate.verdict.clone(),
            one_line: rate.one_line.clone(),
            reasons: rate.reasons.clone(),
            tags: rate.tags.clone(),
            quote: rate.quote.clone(),
            at: now(),
            tokens_in: state.total_in,
            tokens_out: state.total_out,
            evidence: evidence.clone(),
        };
        let job = Job {
            bvid: materials.bvid.clone(),
            title: materials.title.clone(),
            attempts: 0,
        };
        let hash = prompt_hash(&config.model, &state.system_prompt, &state.user_prompt);
        self.store_success(
            &job,
            &materials,
            &view,
            &config.model,
            &hash,
            &evidence,
            started.elapsed(),
        )?;
        self.agent_finish_reply(AgentReplyView {
            score: view.score,
            verdict: view.verdict.clone(),
            one_line: view.one_line.clone(),
            reasons: view.reasons.clone(),
            tags: view.tags.clone(),
            quote: view.quote.clone(),
            ms: agent_ms,
            tokens_in: state.total_in,
            tokens_out: state.total_out,
        });
        crate::debug_log(&format!(
            "fish agent saved bvid={} score={:.1} verdict={} clips={} coverage={:.2} tokens={total_tokens}",
            view.bvid,
            view.score,
            view.verdict,
            state.clips.len(),
            coverage
        ));
        Ok(view)
    }

    async fn ask_agent_with_retry(
        &self,
        config: &EngineConfig,
        messages: &[serde_json::Value],
        tools: &serde_json::Value,
        session: &str,
    ) -> Result<AgentAsk> {
        let mut last_error = None;
        let mut retried = 0u32;
        for attempt in 0..3u32 {
            if self.cancel_current.load(Ordering::SeqCst) {
                bail!("已取消");
            }
            match self.ask_agent(config, messages, tools, session).await {
                Ok(ask) => return Ok(ask),
                Err(error) => {
                    if attempt >= 2
                        || !model_error_retryable(&error)
                        || self.cancel_current.load(Ordering::SeqCst)
                    {
                        return Err(if retried > 0 {
                            anyhow!("{error:#}（已自动重试 {retried} 次）")
                        } else {
                            error
                        });
                    }
                    retried += 1;
                    self.agent_with(|agent| {
                        agent.note = format!("模型调用失败，正在重试（{retried}/2）…");
                    });
                    self.agent_push(AgentStepView {
                        id: self.agent_next_id("retry"),
                        kind: "thinking".to_string(),
                        title: "模型重试".to_string(),
                        meta: config.model.clone(),
                        state: "ok".to_string(),
                        detail: clip(&format!("{error:#}"), 220),
                        thinking: clip(&format!("{error:#}"), 2_000),
                        tool: "retry".to_string(),
                        ..AgentStepView::default()
                    });
                    tokio::time::sleep(Duration::from_millis(1_200 * (attempt as u64 + 1))).await;
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("模型调用失败")))
    }

    async fn ask_agent(
        &self,
        config: &EngineConfig,
        messages: &[serde_json::Value],
        tools: &serde_json::Value,
        session: &str,
    ) -> Result<AgentAsk> {
        let body = agent_request(config, messages, tools);
        let response = self
            .http
            .post(&config.endpoint)
            .bearer_auth(config.key.trim())
            .header("x-opencode-session", session)
            .json(&body)
            .send()
            .await
            .context("请求模型 API 失败")?;
        let status = response.status();
        let text = response.text().await.context("读取模型 API 响应失败")?;
        if !status.is_success() {
            return Err(anyhow!(
                "模型 API 返回 HTTP {}：{}",
                status.as_u16(),
                clip(&text, 300)
            ));
        }
        let parsed: ChatResp =
            serde_json::from_str(&text).map_err(|err| anyhow!("模型 API 响应解析失败：{err}"))?;
        let usage = parsed.usage.unwrap_or_default();
        let tokens_cached = usage.cached_tokens();
        let cost_cny = deepseek_cost_cny(
            tokens_cached,
            usage.prompt_tokens.saturating_sub(tokens_cached),
            usage.completion_tokens,
            deepseek_is_peak(SystemTime::now()),
        );
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("模型没有返回 choice"))?;
        let finish_reason = choice.finish_reason;
        let message = choice
            .message
            .ok_or_else(|| anyhow!("模型没有返回 message"))?;
        let reasoning_chars = message.reasoning_content.chars().count();
        let tool_calls = message
            .tool_calls
            .into_iter()
            .map(|call| AgentToolCall {
                id: call.id,
                name: call.function.name,
                arguments: call.function.arguments,
            })
            .collect::<Vec<_>>();
        let content = message.content.unwrap_or_default();
        if content.trim().is_empty() && tool_calls.is_empty() {
            crate::debug_log(&format!(
                "model empty response finish_reason={finish_reason} reasoning_chars={reasoning_chars}"
            ));
            return Err(anyhow!(
                "模型返回了空内容（finish_reason={finish_reason}，reasoning {reasoning_chars} 字符）。可能是输出上限用尽，请重试或把任务拆小。"
            ));
        }
        let response = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or_else(|| clip(&text, 24_000));
        Ok(AgentAsk {
            content,
            reasoning: message.reasoning_content,
            tool_calls,
            tokens_in: usage.prompt_tokens,
            tokens_out: usage.completion_tokens,
            tokens_cached,
            cost_cny,
            response,
        })
    }

    // -- signals -----------------------------------------------------------

    /// The feed metadata row as the watch plan's starting point. The live
    /// session still asks `x/web-interface/view` in the meta step; this is what
    /// keeps T0 (and a failed meta call) usable offline.
    fn materials_from_db(&self, bvid: &str) -> Result<Materials> {
        let db = self.lock_db()?;
        let row = db
            .query_row(
                "SELECT bvid, cid, title, up_mid, up_name, duration_s, view_count, pub_ts, \
                 cover, tname FROM videos WHERE bvid = ?1",
                params![bvid],
                |row| {
                    Ok(Materials {
                        bvid: row.get(0)?,
                        cid: row.get::<_, i64>(1)?.max(0) as u64,
                        title: row.get(2)?,
                        up_mid: row.get::<_, i64>(3)?.max(0) as u64,
                        up_name: row.get(4)?,
                        duration_s: row.get::<_, i64>(5)?.max(0) as u64,
                        view: row.get::<_, i64>(6)?.max(0) as u64,
                        pub_ts: row.get(7)?,
                        cover: row.get(8)?,
                        tname: row.get(9)?,
                        ..Materials::default()
                    })
                },
            )
            .optional()?;
        row.ok_or_else(|| anyhow!("fish.db 里没有 {bvid} 的元数据"))
    }

    /// Turn a finished poster + its evaluation into standalone facts for the
    /// knowledge base. This is deliberately not a summary: each item must read
    /// like "用户喜欢…", "X 的原因是…", "X 会…" or "X 是 Y".
    pub async fn extract_knowledge_facts(
        &self,
        input: &KnowledgeExtractionInput,
    ) -> Result<Vec<KnowledgeFact>> {
        let settings = settings::load();
        let config = EngineConfig::from_settings(&settings);
        if config.key.trim().is_empty() {
            bail!("还没有配置模型 API Key，无法提取知识");
        }
        let verdict = match input.verdict.trim() {
            "like" => "喜欢",
            "dislike" => "不喜欢",
            _ => "一般",
        };
        let rating = if input.rating > 0 {
            format!("{} / 5", input.rating)
        } else {
            "未评分".to_string()
        };
        let tags = if input.tags.is_empty() {
            "无".to_string()
        } else {
            input.tags.join("、")
        };
        let likes = if input.likes.is_empty() {
            "无".to_string()
        } else {
            input.likes.join("、")
        };
        let dislikes = if input.dislikes.is_empty() {
            "无".to_string()
        } else {
            input.dislikes.join("、")
        };
        let comment = if input.comment.trim().is_empty() {
            "无".to_string()
        } else {
            clip(input.comment.trim(), 600)
        };
        let system = "你是 O11A1 的知识库整理器。用户刚读完一份赛博画报并做了评价。\
你要把画报内容和评价提炼成可复用的事实性知识，不要写读后感、摘要或报表。\
规则：\
1. 每条事实必须独立成立，脱离这篇画报也能读懂，用陈述句。\
2. 优先提取这些形式：用户喜欢…；用户不喜欢…；X 是什么；X 的原因/导致…；X 会…；X 是 Y。\
3. 用户偏好只根据评价里的结论、评分、优点、缺点和文字；内容事实只根据画报正文，不要编造。\
4. 如果内容类型是 performance（舞蹈/音乐/纯欣赏），只提取用户偏好事实（喜欢哪种风格、氛围、节奏），不要强行编造内容知识。\
5. 如果内容类型是 recipe / game / knowledge，要优先把菜谱、游戏教程、关键步骤、数字和结论写成事实。\
6. 每条事实有 title（短标题，最多 20 字）、fact（事实句，最多 80 字）、note（依据或解释，最多 80 字，可空）。\
7. 最多 6 条，按对以后推荐和理解用户的价值排序；合并重复事实。\
8. 只输出 JSON：{\"facts\":[{\"title\":\"...\",\"fact\":\"...\",\"note\":\"...\"}]}。不要 Markdown、不要解释。";
        let content_type = match input.content_type.trim() {
            "recipe" => "recipe（菜谱）",
            "game" => "game（游戏教程/攻略）",
            "knowledge" => "knowledge（知识解释）",
            "story" => "story（故事/叙事）",
            "lifestyle" => "lifestyle（生活/体验）",
            "performance" => "performance（表演/纯欣赏）",
            "news" => "news（资讯/观点）",
            _ => "other（其他）",
        };
        let user = format!(
            "## 画报标题\n{}\n\n## 画报摘要\n{}\n\n## 画报标签\n{}\n\n## 内容类型\n{}\n\n## 关键结果\n{}\n\n## 画报正文\n{}\n\n## 用户评价\n结论：{}\n评分：{}\n好在哪里：{}\n哪里不好：{}\n用户补充：{}",
            input.title.trim(),
            input.summary.trim(),
            tags,
            content_type,
            input.key_results.trim(),
            clip(input.content.trim(), 8_000),
            verdict,
            rating,
            likes,
            dislikes,
            comment,
        );
        let asked = self
            .ask(&config, &config.model, system, &user, 1_800)
            .await?;
        let raw = extract_json_object(&asked.content).ok_or_else(|| {
            anyhow!(
                "知识提取没有返回 JSON：{}",
                clip(asked.content.trim(), 200)
            )
        })?;
        let value: serde_json::Value =
            serde_json::from_str(raw).context("知识提取 JSON 解析失败")?;
        let Some(items) = value.get("facts").and_then(|facts| facts.as_array()) else {
            bail!("知识提取结果缺少 facts 数组");
        };
        let mut facts = Vec::new();
        let mut seen = HashSet::new();
        for item in items {
            let fact = item
                .get("fact")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim();
            if fact.is_empty() {
                continue;
            }
            let fact = clip(fact, 140);
            if !seen.insert(fact.clone()) {
                continue;
            }
            let title = item
                .get("title")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim();
            let note = item
                .get("note")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim();
            facts.push(KnowledgeFact {
                title: if title.is_empty() {
                    clip(&fact, 24)
                } else {
                    clip(title, 40)
                },
                fact,
                note: clip(note, 200),
            });
            if facts.len() >= 6 {
                break;
            }
        }
        if facts.is_empty() {
            bail!("模型没有提取出可用的事实知识");
        }
        Ok(facts)
    }

    // -- DeepSeek ----------------------------------------------------------

    async fn ask(
        &self,
        config: &EngineConfig,
        model: &str,
        system: &str,
        user: &str,
        max_tokens: u32,
    ) -> Result<Asked> {
        let body = deepseek_request(model, system, user, max_tokens);
        let response = self
            .http
            .post(&config.endpoint)
            .bearer_auth(config.key.trim())
            .header("x-opencode-session", opencode_session("fish"))
            .json(&body)
            .send()
            .await
            .context("请求模型 API 失败")?;
        let status = response.status();
        let text = response.text().await.context("读取模型 API 响应失败")?;
        if !status.is_success() {
            return Err(anyhow!(
                "模型 API 返回 HTTP {}：{}",
                status.as_u16(),
                clip(&text, 300)
            ));
        }
        let parsed: ChatResp =
            serde_json::from_str(&text).map_err(|err| anyhow!("模型 API 响应解析失败：{err}"))?;
        let message = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|choice| choice.message);
        let reasoning = message
            .as_ref()
            .map(|message| message.reasoning_content.clone())
            .unwrap_or_default();
        let content = message
            .and_then(|message| message.content)
            .unwrap_or_default();
        if content.trim().is_empty() {
            return Err(anyhow!("模型返回了空内容"));
        }
        let usage = parsed.usage.unwrap_or_default();
        let tokens_cached = usage.cached_tokens();
        let cost_cny = deepseek_cost_cny(
            tokens_cached,
            usage.prompt_tokens.saturating_sub(tokens_cached),
            usage.completion_tokens,
            deepseek_is_peak(SystemTime::now()),
        );
        let response = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or_else(|| clip(&text, 24_000));
        Ok(Asked {
            content,
            reasoning,
            tokens_in: usage.prompt_tokens,
            tokens_out: usage.completion_tokens,
            tokens_cached,
            cost_cny,
            response,
        })
    }

    // -- persistence -------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn store_success(
        &self,
        job: &Job,
        materials: &Materials,
        view: &VerdictView,
        model: &str,
        prompt_hash: &str,
        evidence: &Evidence,
        elapsed: Duration,
    ) -> Result<()> {
        let at = view.at;
        let outline_json = json_or_empty(&materials.outline);
        let comments_json = json_or_empty(&materials.comments);
        let danmaku_json = json_or_empty(&materials.danmaku);
        let reasons_json = json_or_empty(&view.reasons);
        let tags_json = json_or_empty(&view.tags);
        let chars = materials.transcript.chars().count() as i64;
        let source = if materials.transcript.is_empty() {
            "none"
        } else if materials.transcript_source.trim().is_empty() {
            "official"
        } else {
            materials.transcript_source.as_str()
        };
        let channels = evidence.channels_text();
        let steps_json = evidence.steps_json();
        let mut db = self.lock_db()?;
        let tx = db.transaction()?;
        upsert_video(&tx, materials, at)?;
        tx.execute(
            "INSERT INTO watched (bvid, at, source) VALUES (?1, ?2, 'fish') \
             ON CONFLICT(bvid) DO UPDATE SET at = excluded.at, source = excluded.source",
            params![materials.bvid, at],
        )?;
        tx.execute(
            "INSERT INTO signals (bvid, summary, outline_json, transcript, transcript_source, \
             transcript_chars, comments_json, danmaku_json, conclusion_code, fetched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(bvid) DO UPDATE SET summary = excluded.summary, \
             outline_json = excluded.outline_json, transcript = excluded.transcript, \
             transcript_source = excluded.transcript_source, \
             transcript_chars = excluded.transcript_chars, \
             comments_json = excluded.comments_json, danmaku_json = excluded.danmaku_json, \
             conclusion_code = excluded.conclusion_code, fetched_at = excluded.fetched_at",
            params![
                materials.bvid,
                materials.summary,
                outline_json,
                materials.transcript,
                source,
                chars,
                comments_json,
                danmaku_json,
                materials.conclusion_code,
                at
            ],
        )?;
        tx.execute(
            "INSERT INTO verdicts (bvid, at, model, prompt_hash, score, verdict, one_line, \
             reasons_json, tags_json, quote, tokens_in, tokens_out, elapsed_ms, error, \
             channels, coverage, coverage_note, cost_ms, cost_bytes, cost_tokens, steps_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, \
             ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                materials.bvid,
                at,
                model,
                prompt_hash,
                view.score,
                view.verdict,
                view.one_line,
                reasons_json,
                tags_json,
                view.quote,
                view.tokens_in as i64,
                view.tokens_out as i64,
                elapsed.as_millis().min(i64::MAX as u128) as i64,
                channels,
                evidence.coverage,
                evidence.coverage_note,
                evidence.cost_ms as i64,
                evidence.cost_bytes as i64,
                evidence.cost_tokens as i64,
                steps_json
            ],
        )?;
        tx.execute(
            "UPDATE queue SET state = 'done', updated_at = ?2 WHERE bvid = ?1",
            params![job.bvid, at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record a failed attempt: `attempts + 1`, state `error`, and a verdict row
    /// carrying the error text (never counted as a watched video).
    fn store_error(&self, job: &Job, err: &anyhow::Error, elapsed: Duration) -> Result<()> {
        let at = now();
        let message = clip(&format!("{err:#}"), 800);
        let mut db = self.lock_db()?;
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO verdicts (bvid, at, model, prompt_hash, score, verdict, one_line, \
             reasons_json, tags_json, quote, tokens_in, tokens_out, elapsed_ms, error) \
             VALUES (?1, ?2, '', '', 0, '也许', '', '[]', '[]', '', 0, 0, ?3, ?4)",
            params![
                job.bvid,
                at,
                elapsed.as_millis().min(i64::MAX as u128) as i64,
                message
            ],
        )?;
        tx.execute(
            "UPDATE queue SET state = 'error', attempts = attempts + 1, last_error = ?2, \
             updated_at = ?3 WHERE bvid = ?1",
            params![job.bvid, message, at],
        )?;
        tx.commit()?;
        Ok(())
    }

    // -- small helpers -----------------------------------------------------

    fn config(&self) -> Result<EngineConfig> {
        self.config
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| anyhow!("养鱼配置锁被污染"))
    }

    fn stale_or_cancelled(&self, generation: u64) -> bool {
        generation != self.generation.load(Ordering::SeqCst)
            || self.stop_requested.load(Ordering::SeqCst)
            || self.cancel_current.load(Ordering::SeqCst)
    }

    fn watch_progress_hook(&self) -> Option<ProgressHook> {
        let weak = self.self_ref.lock().ok()?.clone();
        let engine = weak.upgrade()?;
        Some(Arc::new(move |progress: StepProgress| {
            engine.apply_watch_progress(progress);
        }))
    }

    fn begin_progress(&self, bvid: &str, title: &str) {
        let mut progress = FishProgressView {
            bvid: bvid.to_string(),
            title: title.to_string(),
            state: "running".to_string(),
            note: "开始看片…".to_string(),
            ..FishProgressView::default()
        };
        progress.steps = Vec::new();
        if let Ok(mut slot) = self.progress.lock() {
            *slot = Some(progress.clone());
        }
        self.notify_step(progress);
    }

    /// Open the Agent chat transcript beside the checklist. It carries the
    /// cover / UP / instruction the prompt card paints, which the checklist
    /// does not need.
    fn begin_agent(&self, base: &Materials, config: &EngineConfig) {
        let mut agent = AgentView::begin(&config.instruction, &config.model);
        agent.set_video(
            &base.bvid,
            &base.title,
            &base.up_name,
            &base.cover,
            base.duration_s,
        );
        if let Ok(mut slot) = self.agent.lock() {
            *slot = Some(agent);
        }
        self.publish();
    }

    fn clear_progress(&self) {
        if let Ok(mut slot) = self.progress.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.agent.lock() {
            *slot = None;
        }
        self.publish();
    }

    /// Merge one watch-step event into the checklist. The snapshot and the
    /// step hook both see the same value; `publish` is throttled because a long
    /// ASR run emits a note per chunk.
    fn apply_watch_progress(&self, event: StepProgress) {
        // A stopping worker can still deliver one last step event; it must not
        // turn the cancelled checklist back into "running".
        if self.stop_requested.load(Ordering::SeqCst) || self.cancel_current.load(Ordering::SeqCst)
        {
            return;
        }
        let mut view = {
            let Ok(mut slot) = self.progress.lock() else {
                return;
            };
            let progress = slot.get_or_insert_with(|| FishProgressView {
                state: "running".to_string(),
                ..FishProgressView::default()
            });
            progress.index = event.index;
            progress.total = event.total;
            progress.state = if event.state == "running" {
                "running".to_string()
            } else {
                progress.state.clone()
            };
            if !event.detail.trim().is_empty() {
                progress.note = event.detail.clone();
            }
            if event.state != "running" {
                progress.coverage = event.coverage;
                progress.cost_ms = event.cost_ms;
                progress.cost_bytes = event.cost_bytes;
                progress.cost_tokens = event.cost_tokens;
            }
            let step = FishStepView {
                id: event.step.as_str().to_string(),
                label: event.step.label().to_string(),
                state: event.state.to_string(),
                detail: event.detail.clone(),
                ms: event.ms,
                bytes: event.bytes,
                tokens: event.tokens,
            };
            match progress.steps.iter().position(|row| row.id == step.id) {
                Some(index) => progress.steps[index] = step,
                None => progress.steps.push(step),
            }
            progress.clone()
        };
        view.steps.sort_by_key(|row| {
            crate::fishwatch::steps::StepId::from_str(&row.id)
                .and_then(|id| {
                    crate::fishwatch::steps::StepId::ALL
                        .iter()
                        .position(|candidate| *candidate == id)
                })
                .unwrap_or(usize::MAX)
        });
        view.current = view.steps.iter().position(|row| row.state == "running");
        if let Ok(mut slot) = self.progress.lock() {
            *slot = Some(view.clone());
        }
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.apply_step(&event);
            }
        }
        self.notify_step(view);
        self.publish_throttled();
    }

    fn progress_note(&self, note: impl Into<String>) {
        let note = note.into();
        let view = {
            let Ok(mut slot) = self.progress.lock() else {
                return;
            };
            let Some(progress) = slot.as_mut() else {
                return;
            };
            progress.note = note.clone();
            progress.state = "running".to_string();
            progress.clone()
        };
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.set_note(&note);
            }
        }
        self.notify_step(view);
        self.publish_throttled();
    }

    fn agent_begin_thinking(&self, model: &str, system: &str, user: &str, request: &str) {
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.begin_thinking(model, system, user, request);
            }
        }
        self.publish();
    }

    fn agent_finish_thinking(
        &self,
        ms: u64,
        tokens_in: u64,
        tokens_out: u64,
        answer_chars: usize,
        response: &str,
    ) {
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.finish_thinking(ms, tokens_in, tokens_out, answer_chars, response);
            }
        }
        self.publish();
    }

    fn agent_finish_reply(&self, reply: AgentReplyView) {
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.finish_reply(reply);
            }
        }
        self.publish();
    }

    fn finish_progress(&self, state: &str, note: impl Into<String>) {
        let note = note.into();
        let view = {
            let Ok(mut slot) = self.progress.lock() else {
                return;
            };
            let Some(progress) = slot.as_mut() else {
                return;
            };
            progress.state = state.to_string();
            progress.current = None;
            progress.note = note.clone();
            progress.clone()
        };
        if let Ok(mut slot) = self.agent.lock() {
            if let Some(agent) = slot.as_mut() {
                agent.finish(state, &note);
            }
        }
        self.notify_step(view);
        self.publish();
    }

    fn notify_step(&self, view: FishProgressView) {
        let hook = self.step_hook.lock().ok().and_then(|slot| slot.clone());
        if let Some(hook) = hook {
            hook(view);
        }
    }

    fn publish_throttled(&self) {
        let Ok(mut last) = self.last_progress_publish.lock() else {
            return;
        };
        if last.map_or(true, |at| at.elapsed() >= Duration::from_millis(200)) {
            *last = Some(Instant::now());
            drop(last);
            self.publish();
        }
    }

    pub(crate) fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.db.lock().map_err(|_| anyhow!("fish.db 锁被污染"))
    }

    fn set_current(&self, value: Option<(String, String)>) {
        if let Ok(mut guard) = self.current.lock() {
            *guard = value;
        }
    }

    fn set_state(&self, next: FishState) {
        {
            match self.state.lock() {
                Ok(mut guard) => *guard = next,
                Err(poisoned) => *poisoned.into_inner() = next,
            }
        }
        self.publish();
    }

    /// Update the state only if this worker still owns the latest generation.
    fn set_state_if_current(&self, generation: u64, next: FishState) {
        if generation == self.generation.load(Ordering::SeqCst) {
            self.set_state(next);
        }
    }

    fn publish(&self) {
        let hook = self.hook.lock().ok().and_then(|slot| slot.clone());
        if let Some(hook) = hook {
            hook(self.snapshot());
        }
    }

    #[cfg(test)]
    fn start_for_test(&self, signals: Signals, config: EngineConfig) {
        if let Ok(mut slot) = self.config.lock() {
            *slot = config;
        }
        self.spawn_with(signals);
    }
}

// ---------------------------------------------------------------------------
// SQL helpers
// ---------------------------------------------------------------------------

const VERDICT_SELECT: &str = "SELECT v.bvid, COALESCE(w.title, ''), COALESCE(w.up_name, ''), \
     COALESCE(w.cover, ''), v.score, v.verdict, v.one_line, v.reasons_json, v.tags_json, \
     v.quote, v.at, v.tokens_in, v.tokens_out, v.channels, v.coverage, v.coverage_note, \
     v.cost_ms, v.cost_bytes, v.cost_tokens, v.steps_json \
     FROM verdicts v LEFT JOIN videos w ON w.bvid = v.bvid \
     WHERE v.error IS NULL AND v.id = (SELECT v2.id FROM verdicts v2 \
       WHERE v2.bvid = v.bvid AND v2.error IS NULL ORDER BY v2.at DESC, v2.id DESC LIMIT 1) \
     ORDER BY v.at DESC, v.id DESC LIMIT ?1";

fn open_db(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)
        .with_context(|| format!("打开养鱼数据库失败：{}", path.display()))?;
    // WAL keeps a UI read from ever blocking the writer; the file lives beside
    // settings.json, so the extra `-wal` / `-shm` files sit next to it too.
    let mode: String = db
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap_or_default();
    if mode.to_ascii_lowercase() != "wal" {
        crate::debug_log(&format!("fish.db journal_mode={mode} (WAL unavailable)"));
    }
    db.execute_batch("PRAGMA foreign_keys = ON;")?;
    db.busy_timeout(Duration::from_millis(3_000))?;
    db.execute_batch(SCHEMA).context("创建养鱼数据库表失败")?;
    migrate_verdict_columns(&db).context("迁移 verdicts 证据列失败")?;
    migrate_chat_columns(&db).context("迁移 chats 用量列失败")?;
    backfill_chat_stats(&db).context("回填对话用量失败")?;
    let version: String = db
        .query_row("SELECT v FROM kv WHERE k = 'schema_version'", [], |row| {
            row.get(0)
        })
        .unwrap_or_else(|_| SCHEMA_VERSION.to_string());
    if version != SCHEMA_VERSION {
        // Future migrations hook in here; today only version 1 → 2 exists, and
        // the ALTER TABLE pass above is idempotent, so it already ran.
        crate::debug_log(&format!("fish.db schema_version={version}"));
    }
    Ok(db)
}

/// Add the phase-1 evidence columns to a database created before they existed.
/// `ALTER TABLE ... ADD COLUMN` is the migration: it is idempotent when guarded
/// by `PRAGMA table_info`, and every column has a default so historical rows
/// stay valid without a rewrite.
fn migrate_verdict_columns(db: &Connection) -> Result<()> {
    const COLUMNS: [(&str, &str); 7] = [
        ("channels", "TEXT NOT NULL DEFAULT ''"),
        ("coverage", "REAL NOT NULL DEFAULT 0"),
        ("coverage_note", "TEXT NOT NULL DEFAULT ''"),
        ("cost_ms", "INTEGER NOT NULL DEFAULT 0"),
        ("cost_bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("cost_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("steps_json", "TEXT NOT NULL DEFAULT '[]'"),
    ];
    let mut statement = db.prepare("PRAGMA table_info(verdicts)")?;
    let existing: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (name, definition) in COLUMNS {
        if existing.iter().any(|column| column == name) {
            continue;
        }
        db.execute(
            &format!("ALTER TABLE verdicts ADD COLUMN {name} {definition}"),
            [],
        )
        .with_context(|| format!("ADD COLUMN {name}"))?;
        crate::debug_log(&format!("fish.db migrate verdicts add column={name}"));
    }
    Ok(())
}

/// Add the conversation usage columns to databases created before they
/// existed. Same idempotent pattern as the verdict columns above.
fn migrate_chat_columns(db: &Connection) -> Result<()> {
    const COLUMNS: [(&str, &str); 5] = [
        ("tokens_in", "INTEGER NOT NULL DEFAULT 0"),
        ("tokens_out", "INTEGER NOT NULL DEFAULT 0"),
        ("tokens_cached", "INTEGER NOT NULL DEFAULT 0"),
        ("cost_cny", "REAL NOT NULL DEFAULT 0"),
        ("model_ms", "INTEGER NOT NULL DEFAULT 0"),
    ];
    let mut statement = db.prepare("PRAGMA table_info(chats)")?;
    let existing: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (name, definition) in COLUMNS {
        if existing.iter().any(|column| column == name) {
            continue;
        }
        db.execute(
            &format!("ALTER TABLE chats ADD COLUMN {name} {definition}"),
            [],
        )
        .with_context(|| format!("ADD COLUMN chats.{name}"))?;
        crate::debug_log(&format!("fish.db migrate chats add column={name}"));
    }
    Ok(())
}

/// Existing chats were saved before the usage columns existed. Parse their
/// JSON once and fill the columns so the conversation list can show usage
/// without loading every transcript on each refresh.
fn backfill_chat_stats(db: &Connection) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT id, data FROM chats \
         WHERE tokens_in = 0 AND tokens_out = 0 AND cost_cny = 0 AND data <> '{}'",
    )?;
    let rows: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (id, data) in rows {
        let Ok(saved) = serde_json::from_str::<SavedChat>(&data) else {
            continue;
        };
        let tokens_in = saved.tokens_in.max(saved.agent.tokens_in);
        let tokens_out = saved.tokens_out.max(saved.agent.tokens_out);
        let tokens_cached = saved.tokens_cached.max(saved.agent.tokens_cached);
        let cost = if saved.cost_cny > 0.0 {
            saved.cost_cny
        } else {
            saved.agent.cost_cny
        };
        let model_ms = if saved.model_ms > 0 {
            saved.model_ms
        } else {
            saved.agent.steps.iter().map(|step| step.ms).sum()
        };
        if tokens_in == 0 && tokens_out == 0 && cost == 0.0 {
            continue;
        }
        db.execute(
            "UPDATE chats SET tokens_in = ?2, tokens_out = ?3, tokens_cached = ?4, \
             cost_cny = ?5, model_ms = ?6 WHERE id = ?1",
            params![
                id,
                tokens_in as i64,
                tokens_out as i64,
                tokens_cached as i64,
                cost,
                model_ms as i64
            ],
        )?;
    }
    Ok(())
}

fn upsert_video(tx: &rusqlite::Transaction<'_>, materials: &Materials, at: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO videos (bvid, cid, title, up_mid, up_name, duration_s, view_count, pub_ts, \
         cover, tname, first_seen, last_seen) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
         ON CONFLICT(bvid) DO UPDATE SET cid = excluded.cid, title = excluded.title, \
         up_mid = excluded.up_mid, up_name = excluded.up_name, \
         duration_s = excluded.duration_s, view_count = excluded.view_count, \
         pub_ts = excluded.pub_ts, cover = excluded.cover, tname = excluded.tname, \
         last_seen = excluded.last_seen",
        params![
            materials.bvid,
            materials.cid as i64,
            materials.title,
            materials.up_mid as i64,
            materials.up_name,
            materials.duration_s as i64,
            materials.view as i64,
            materials.pub_ts,
            materials.cover,
            materials.tname,
            at
        ],
    )?;
    Ok(())
}

fn count(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
    db.query_row(sql, [], |row| row.get(0))
}

/// One window's numbers, plus the two side tables the panels read.
struct Tally {
    counts: FishCounts,
    score_histogram: [u32; 11],
    top_tags: Vec<(String, u32)>,
}

/// Count every video whose **newest** successful verdict is at or after
/// `since`. Re-judging a video replaces its row in the feed, exactly like
/// [`FishEngine::verdicts`], so a re-watch never counts twice in one day.
fn aggregate_since(db: &Connection, since: i64) -> Result<Tally> {
    let mut statement = db.prepare(
        "SELECT score, verdict, tags_json, tokens_in, tokens_out FROM verdicts v \
         WHERE v.error IS NULL AND v.at >= ?1 AND v.id = (SELECT v2.id FROM verdicts v2 \
           WHERE v2.bvid = v.bvid AND v2.error IS NULL \
           ORDER BY v2.at DESC, v2.id DESC LIMIT 1)",
    )?;
    let mut rows = statement.query(params![since])?;
    let mut tally = Tally {
        counts: FishCounts::default(),
        score_histogram: [0; 11],
        top_tags: Vec::new(),
    };
    let mut tags: HashMap<String, u32> = HashMap::new();
    while let Some(row) = rows.next()? {
        let score: f64 = row.get(0)?;
        let verdict: String = row.get(1)?;
        let tags_json: String = row.get(2)?;
        let tokens_in: i64 = row.get(3)?;
        let tokens_out: i64 = row.get(4)?;
        tally.counts.watched += 1;
        match verdict.trim() {
            "看" => tally.counts.recommend += 1,
            "不看" => tally.counts.skip += 1,
            _ => tally.counts.maybe += 1,
        }
        tally.counts.tokens_in += tokens_in.max(0) as u64;
        tally.counts.tokens_out += tokens_out.max(0) as u64;
        tally.score_histogram[score_bucket(score)] += 1;
        for tag in parse_string_list(&tags_json) {
            *tags.entry(tag).or_insert(0) += 1;
        }
    }
    let mut top: Vec<(String, u32)> = tags.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(8);
    tally.top_tags = top;
    Ok(tally)
}

fn last_verdict(db: &Connection) -> Result<Option<VerdictView>> {
    let mut statement = db.prepare(VERDICT_SELECT)?;
    let mut rows = statement.query(params![1i64])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(verdict_from_row(row)?))
}

fn verdict_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VerdictView> {
    let reasons: String = row.get(7)?;
    let tags: String = row.get(8)?;
    let channels: String = row.get(13)?;
    let coverage: f64 = row.get(14)?;
    let coverage_note: String = row.get(15)?;
    let cost_ms: i64 = row.get(16)?;
    let cost_bytes: i64 = row.get(17)?;
    let cost_tokens: i64 = row.get(18)?;
    let steps_json: String = row.get(19)?;
    Ok(VerdictView {
        bvid: row.get(0)?,
        title: row.get(1)?,
        up_name: row.get(2)?,
        cover: row.get(3)?,
        score: row.get(4)?,
        verdict: row.get(5)?,
        one_line: row.get(6)?,
        reasons: parse_string_list(&reasons),
        tags: parse_string_list(&tags),
        quote: row.get(9)?,
        at: row.get(10)?,
        tokens_in: row.get::<_, i64>(11)?.max(0) as u64,
        tokens_out: row.get::<_, i64>(12)?.max(0) as u64,
        evidence: Evidence::from_columns(
            &channels,
            coverage,
            &coverage_note,
            cost_ms.max(0) as u64,
            cost_bytes.max(0) as u64,
            cost_tokens.max(0) as u64,
            &steps_json,
        ),
    })
}

fn parse_string_list(json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(json).unwrap_or_default()
}

fn json_or_empty<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".to_string())
}

// ---------------------------------------------------------------------------
// Materials
// ---------------------------------------------------------------------------

/// The feed row as the watch plan's starting metadata.
fn meta_of(materials: &Materials) -> Meta {
    Meta {
        bvid: materials.bvid.clone(),
        cid: materials.cid,
        aid: materials.aid,
        title: materials.title.clone(),
        up_mid: materials.up_mid,
        up_name: materials.up_name.clone(),
        duration_s: materials.duration_s,
        view: materials.view,
        pub_ts: materials.pub_ts,
        cover: materials.cover.clone(),
        tname: materials.tname.clone(),
        desc: materials.desc.clone(),
    }
}

/// Fold the watch result back into the row shape `build_prompt` and the
/// `signals` table already use. The `videos` columns keep the feed's values;
/// only what the steps learned replaces them.
fn materials_from_gathered(
    base: &Materials,
    gathered: &Gathered,
    evidence: &Evidence,
) -> Materials {
    let mut materials = base.clone();
    materials.bvid = gathered.meta.bvid.clone();
    materials.cid = gathered.meta.cid;
    materials.aid = gathered.meta.aid;
    materials.title = gathered.meta.title.clone();
    materials.up_mid = gathered.meta.up_mid;
    materials.up_name = gathered.meta.up_name.clone();
    materials.duration_s = gathered.meta.duration_s;
    materials.view = gathered.meta.view;
    materials.pub_ts = gathered.meta.pub_ts;
    materials.cover = gathered.meta.cover.clone();
    materials.tname = gathered.meta.tname.clone();
    materials.desc = gathered.meta.desc.clone();
    materials.summary = gathered.summary.clone();
    materials.outline = gathered.outline.clone();
    materials.transcript = gathered.transcript.clone();
    materials.transcript_source = if gathered.transcript.trim().is_empty() {
        "none".to_string()
    } else if gathered.transcript_source.trim().is_empty() {
        "official".to_string()
    } else {
        gathered.transcript_source.clone()
    };
    materials.comments = gathered
        .comments
        .iter()
        .map(|comment| StoredComment {
            like: comment.like,
            text: comment.text.clone(),
        })
        .collect();
    materials.danmaku = gathered
        .danmaku
        .iter()
        .map(|peak| Peak {
            minute: peak.minute,
            count: peak.count,
            sample: peak.sample.clone(),
        })
        .collect();
    materials.frame_observations = gathered
        .frames
        .as_ref()
        .map(|frames| frames.observations.clone())
        .unwrap_or_default();
    materials.coverage_note = evidence.coverage_note.clone();
    materials
}

#[cfg(test)]
fn stub_evidence() -> Evidence {
    use crate::fishwatch::evidence::StepRecord;
    let mut evidence = Evidence {
        channels: "subtitle,comments".to_string(),
        coverage: 0.5,
        coverage_note: "离线样例：字幕覆盖 50% 的时长".to_string(),
        cost_ms: 1,
        cost_bytes: 0,
        cost_tokens: 0,
        steps: vec![
            StepRecord {
                id: "meta".to_string(),
                label: "元数据".to_string(),
                state: "ok".to_string(),
                reason: String::new(),
                ms: 0,
                bytes: 0,
                tokens: 0,
                detail: "feed 元数据".to_string(),
            },
            StepRecord {
                id: "subtitle".to_string(),
                label: "官方字幕".to_string(),
                state: "ok".to_string(),
                reason: String::new(),
                ms: 1,
                bytes: 0,
                tokens: 0,
                detail: "离线样例".to_string(),
            },
            StepRecord {
                id: "comments".to_string(),
                label: "热门评论".to_string(),
                state: "ok".to_string(),
                reason: String::new(),
                ms: 0,
                bytes: 0,
                tokens: 0,
                detail: "0 条 · 弹幕峰值 0".to_string(),
            },
        ],
    };
    evidence.cost_ms = 1;
    evidence
}

/// True while any player window is playing or buffering. Updated on the UI
/// thread by a small timer in `main.rs` (the player state is `Rc<RefCell<…>>`,
/// not shareable), and polled by the ASR step, which waits instead of competing
/// for the GPU with playback.
static PLAYBACK_BUSY: AtomicBool = AtomicBool::new(false);

/// Publish the current playback state to the fish engine. Called from the UI
/// thread only.
pub fn note_playback_busy(busy: bool) {
    PLAYBACK_BUSY.store(busy, Ordering::Relaxed);
}

fn playback_gate() -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
    Some(Arc::new(|| PLAYBACK_BUSY.load(Ordering::Relaxed)))
}

/// Bucket danmaku by minute and keep the busiest ones (with a sample line).
#[cfg(test)]
fn danmaku_peaks(items: &[crate::danmaku::Danmaku]) -> Vec<Peak> {
    let mut buckets: std::collections::BTreeMap<u32, (u32, String)> =
        std::collections::BTreeMap::new();
    for item in items {
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        let minute = item.progress_ms / 60_000;
        let bucket = buckets.entry(minute).or_insert((0, String::new()));
        bucket.0 += 1;
        if bucket.1.is_empty() {
            bucket.1 = clip(text, 40);
        }
    }
    let mut peaks: Vec<Peak> = buckets
        .into_iter()
        .map(|(minute, (count, sample))| Peak {
            minute,
            count,
            sample,
        })
        .collect();
    peaks.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.minute.cmp(&b.minute)));
    peaks.truncate(DANMAKU_TOP_MINUTES);
    peaks
}

#[cfg(test)]
fn stub_materials(materials: &mut Materials) {
    materials.title = format!("{}（离线样例）", materials.title);
    materials.tname = "科技".to_string();
    materials.desc = "这是离线测试用的简介。".to_string();
    materials.summary = "这是离线测试用的摘要。".to_string();
    materials.transcript = "大家好，这是离线测试用的字幕。".to_string();
    materials.transcript_source = "official".to_string();
    materials.conclusion_code = 0;
}

/// The exact first `(system, user)` pair of a continuous agent run.
fn agent_initial_prompt(config: &EngineConfig) -> (String, String) {
    let instruction = settings::normalise_fish_instruction(&config.instruction);
    let mut system = agent_tools::SYSTEM_PROMPT.to_string();
    system.push_str("\n\n## 鱼主人的指令\n");
    system.push_str(&instruction);
    let user =
        "开始一轮看片。候选来源是「首页视频流」。\n\
         先获取候选，按标题挑一个，再打开视频读视频信息和评论。\n\
         觉得值得看就分段看，觉得没意思就随时给出评分结束。"
            .to_string();
    (system, user)
}

fn agent_request(
    config: &EngineConfig,
    messages: &[serde_json::Value],
    tools: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "model": config.model,
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto",
        "temperature": 0.4,
        "max_tokens": 384_000,
        "stream": false,
    })
}

/// The transcript must not store megabytes of base64 contact sheets. Keep the
/// exact message structure and replace each data URL with a size marker.
fn messages_for_display(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut copy = messages.to_vec();
    for message in &mut copy {
        redact_image_data(message);
    }
    copy
}

/// Drop image-bearing user messages from the API history after the model has
/// seen them. The UI keeps the actual contact sheets on the tool row.
fn compact_image_messages(messages: &mut [serde_json::Value]) {
    for message in messages.iter_mut() {
        if message.get("role").and_then(|role| role.as_str()) != Some("user") {
            continue;
        }
        let Some(content) = message.get_mut("content") else {
            continue;
        };
        if content.is_array() {
            *content = serde_json::Value::String(
                "[之前看过的画面拼图已从上下文移除；需要时重新请求分段画面。]".to_string(),
            );
        }
    }
}

fn redact_image_data(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) if text.starts_with("data:image/") => {
            let prefix = text.split(',').next().unwrap_or("data:image/jpeg;base64");
            *text = format!("{prefix},<omitted {} chars>", text.len());
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_image_data(item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                redact_image_data(item);
            }
        }
        _ => {}
    }
}

fn parse_tool_arguments(raw: &str) -> Result<serde_json::Value> {
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    if let Ok(value) = serde_json::from_str(raw) {
        return Ok(value);
    }
    // DeepSeek can hit the output token ceiling in the middle of a long
    // `quote`/`reasons` string. Close the open string and containers so the
    // fields that did arrive are still usable; a retry is optional.
    let repaired = repair_truncated_json(raw);
    serde_json::from_str(&repaired).map_err(|err| anyhow!("工具参数不是 JSON：{err}"))
}

/// Best-effort repair for a JSON object cut off by the token limit. It only
/// closes what is open; it never invents field values.
fn repair_truncated_json(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    let mut in_string = false;
    let mut escaped = false;
    let mut braces: Vec<char> = Vec::new();
    for ch in raw.chars() {
        out.push(ch);
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => braces.push(ch),
            '}' | ']' => {
                braces.pop();
            }
            _ => {}
        }
    }
    if escaped {
        out.push('\\');
        out.push('"');
    } else if in_string {
        out.push('"');
    }
    // Trim a dangling key or comma (`"reasons":` / `...,`) so the closers can
    // still make a valid object.
    let trimmed = out.trim_end();
    if trimmed.ends_with(':') || trimmed.ends_with(',') {
        out = trimmed.trim_end_matches([':', ',']).trim_end().to_string();
    }
    for open in braces.into_iter().rev() {
        out.push(if open == '{' { '}' } else { ']' });
    }
    out
}

fn open_video_json(opened: &OpenedVideo) -> serde_json::Value {
    let comments: Vec<serde_json::Value> = opened
        .comments
        .iter()
        .map(|comment| {
            serde_json::json!({
                "user": comment.user,
                "like": comment.like,
                "replies": comment.replies,
                "time": comment.time,
                "text": comment.text,
            })
        })
        .collect();
    serde_json::json!({
        "bvid": opened.bvid,
        "cid": opened.cid,
        "title": opened.title,
        "up_name": opened.up_name,
        "duration": mmss(opened.duration_s),
        "duration_s": opened.duration_s,
        "view": opened.view,
        "pub_ts": opened.pub_ts,
        "tname": opened.tname,
        "desc": clip(&opened.desc, 1_200),
        "comments_total": opened.comments_total,
        "comment_count": comments.len(),
        "comments": comments,
        "subtitle_source": if opened.cues.is_empty() { "none" } else { "official" },
        "subtitle_cues": opened.cues.len(),
        "cues": opened.cues.iter().take(12).map(|cue| {
            serde_json::json!({
                "at": mmss(cue.start_s.max(0.0) as u64),
                "text": clip(&cue.text, 160),
            })
        }).collect::<Vec<_>>(),
    })
}

/// Detailed video-information card for the conversational Agent. Comments are
/// deliberately absent: the `comments` tool owns that surface.
fn video_info_json(opened: &OpenedVideo) -> serde_json::Value {
    serde_json::json!({
        "bvid": opened.bvid,
        "aid": opened.aid,
        "cid": opened.cid,
        "title": opened.title,
        "description": clip(&opened.desc, 4_000),
        "category": opened.tname,
        "cover": opened.cover,
        "duration": mmss(opened.duration_s),
        "duration_s": opened.duration_s,
        "pub_ts": opened.pub_ts,
        "pub_date": ymd(opened.pub_ts),
        "resolution": { "width": opened.width, "height": opened.height },
        "up": {
            "mid": opened.up_mid,
            "name": opened.up_name,
            "face": opened.owner_face,
        },
        "stats": {
            "view": opened.view,
            "danmaku": opened.stat_danmaku,
            "like": opened.stat_like,
            "coin": opened.stat_coin,
            "favorite": opened.stat_favorite,
            "reply": opened.stat_reply,
            "share": opened.stat_share,
        },
        "pages": &opened.pages,
        "season": &opened.season,
    })
}

/// Merge watched clip intervals so overlapping/nearby ranges do not inflate the
/// coverage number.
fn merged_seconds(clips: &[AgentClipRecord]) -> u64 {
    if clips.is_empty() {
        return 0;
    }
    let mut ranges: Vec<(u64, u64)> = clips
        .iter()
        .filter(|clip| clip.end_s > clip.start_s)
        .map(|clip| (clip.start_s, clip.end_s))
        .collect();
    ranges.sort_by_key(|range| range.0);
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged.iter().map(|(start, end)| end - start).sum()
}

fn pretty_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

// ---------------------------------------------------------------------------
// Prompt
// ---------------------------------------------------------------------------

/// The exact OpenAI-compatible body sent to DeepSeek. `ask` posts it and the
/// transcript prints the same object as the thinking card's request.
fn deepseek_request(model: &str, system: &str, user: &str, max_tokens: u32) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
        "response_format": { "type": "json_object" },
        "temperature": 0.3,
        "max_tokens": max_tokens,
        "thinking": { "type": "disabled" },
        "stream": false,
    })
}

/// Build `(system, user)` for one video. The material sections always appear in
/// the same order and the 鱼主人的指令 is the last one before the output schema.
fn build_prompt(materials: &Materials, instruction: &str) -> (String, String) {
    let instruction = settings::normalise_fish_instruction(instruction);
    let mut out = String::new();
    out.push_str("请替鱼主人判断：这个视频值不值得看。\n\n");

    out.push_str("## 视频元数据\n");
    out.push_str(&format!(
        "标题：{}\n",
        if materials.title.trim().is_empty() {
            ("（无标题）").to_string()
        } else {
            materials.title.trim().to_string()
        }
    ));
    out.push_str(&format!(
        "UP主：{}（mid {}）\n",
        if materials.up_name.trim().is_empty() {
            "未知"
        } else {
            materials.up_name.trim()
        },
        materials.up_mid
    ));
    out.push_str(&format!(
        "时长：{}（{} 秒）\n",
        mmss(materials.duration_s),
        materials.duration_s
    ));
    out.push_str(&format!("播放：{}\n", materials.view));
    out.push_str(&format!("发布：{}\n", ymd(materials.pub_ts)));
    out.push_str(&format!(
        "分区：{}\n",
        if materials.tname.trim().is_empty() {
            "未知"
        } else {
            materials.tname.trim()
        }
    ));
    out.push_str(&format!(
        "简介：{}\n",
        if materials.desc.trim().is_empty() {
            "（没有简介）".to_string()
        } else {
            clip(&collapse_ws(&materials.desc), PROMPT_DESC_CHARS)
        }
    ));

    out.push_str("\n## AI 摘要\n");
    if materials.summary.trim().is_empty() {
        out.push_str("（接口没有给出摘要。）\n");
    } else {
        out.push_str(materials.summary.trim());
        out.push('\n');
    }

    out.push_str("\n## AI 提纲\n");
    if materials.outline.is_empty() {
        out.push_str("（接口没有给出提纲。）\n");
    } else {
        for section in &materials.outline {
            out.push_str(&format!(
                "[{}] {}\n",
                mmss(section.timestamp),
                section.title.trim()
            ));
            for point in &section.points {
                out.push_str(&format!(
                    "  - [{}] {}\n",
                    mmss(point.timestamp),
                    point.content
                ));
            }
        }
    }

    if !materials.transcript.trim().is_empty() {
        if materials.transcript_source == "asr" {
            out.push_str("\n## 语音转写（ASR，可能有专名错误）\n");
        } else {
            out.push_str("\n## AI 字幕\n");
        }
        out.push_str(&clip_transcript(&materials.transcript));
        out.push('\n');
    }

    // The comment thread is always presented, transcript or not: it is what
    // the audience argues about, and the owner asked for it to be part of how
    // the fish "watches". Budgeted so a viral thread cannot crowd out the
    // transcript.
    out.push_str("\n## 热门评论（按点赞）\n");
    if materials.comments.is_empty() {
        out.push_str("（没有拿到评论。）\n");
    } else {
        let mut used = 0usize;
        for comment in &materials.comments {
            if comment.text.trim().is_empty() {
                continue;
            }
            let line = format!(
                "- [赞 {}] {}\n",
                comment.like,
                clip(&collapse_ws(&comment.text), PROMPT_COMMENT_CHARS)
            );
            used = used.saturating_add(line.chars().count());
            if used > PROMPT_COMMENTS_BUDGET {
                out.push_str("…\n");
                break;
            }
            out.push_str(&line);
        }
    }

    out.push_str("\n## 弹幕峰值\n");
    if materials.danmaku.is_empty() {
        out.push_str("（没有拿到弹幕。）\n");
    } else {
        for peak in &materials.danmaku {
            out.push_str(&format!(
                "- {}–{} 共 {} 条：{}\n",
                mmss(peak.minute as u64 * 60),
                mmss(peak.minute as u64 * 60 + 59),
                peak.count,
                peak.sample
            ));
        }
    }

    if !materials.frame_observations.trim().is_empty() {
        out.push_str("\n## 画面观察（抽样画面，不代表完整观看）\n");
        out.push_str(
            "下面只来自每隔一段时间抽一张的画面，不是逐帧观看；没画到的段落不要当作没有内容。\n",
        );
        out.push_str(materials.frame_observations.trim());
        out.push('\n');
    }

    if !materials.coverage_note.trim().is_empty() {
        out.push_str("\n## 取证范围\n");
        out.push_str(&materials.coverage_note);
        out.push('\n');
    }

    if materials.transcript.trim().is_empty() {
        out.push_str(
            "\n（这个视频没有 AI 字幕，上面的评论和弹幕峰值就是能拿到的全部内容材料。）\n",
        );
    }

    out.push_str("\n## 鱼主人的指令\n");
    out.push_str(&instruction);
    out.push('\n');

    out.push_str("\n## 输出\n");
    out.push_str(
        "只输出一个 JSON 对象，不要加解释、不要加代码块：\n\
         {\"score\": 0-10 的数字, \"verdict\": \"看\" 或 \"不看\" 或 \"也许\", \
         \"one_line\": \"一句话结论\", \"reasons\": [\"依据，只能来自材料\"], \
         \"tags\": [\"短标签\"], \"quote\": \"材料里最有代表性的一句原话\"}\n\n\
         评分锚点（必须按这个尺子给，不要都卡在 6 分）：\n\
         - 9-10：必看。信息密度高、有实测/一手经验、看完能直接用到。\n\
         - 7-8：值得看。有明确价值，少量注水。\n\
         - 5-6：看情况。有价值但可以只看片段，请在 one_line 里写出该跳到哪一段。\n\
         - 3-4：不值得。标题或封面与内容不符，或大段是流水账/广告。\n\
         - 0-2：别点开。纯标题党、纯引流、无有效信息。\n\n\
         判断规则：\n\
         1. 先给结论，再找依据。不要用“信息不足”当默认答案。\n\
         2. 标题党、封面党、前 30 秒纯引流 —— 直接判“不看”，并在 reasons 里指出证据。\n\
         3. 同一件事反复讲的，按实际有效信息量给分，不按时长给分。\n\
         4. reasons 写“为什么值/不值”，不要复述剧情；最多 4 条，每条不超过 60 字。\n\
         5. quote 必须是材料里真实出现过的一句原话，不要改写。\n\
         6. 区分证据来源：口播/字幕里说到的、抽样画面里看到的、你自己推断的，不能混为一谈；\
         画面只在有“画面观察”段时才能当作依据，并且必须注明来自抽样画面。\n",
    );
    (SYSTEM_PROMPT.to_string(), out)
}

/// Keep the first [`PROMPT_HEAD_CHARS`] characters and the last
/// [`PROMPT_TAIL_CHARS`], with a `…` marker in between.
fn clip_transcript(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= PROMPT_HEAD_CHARS {
        return text.to_string();
    }
    let head: String = chars[..PROMPT_HEAD_CHARS].iter().collect();
    let tail_from = chars.len().saturating_sub(PROMPT_TAIL_CHARS);
    let tail: String = chars[tail_from..].iter().collect();
    format!("{head}\n…\n{tail}")
}

// ---------------------------------------------------------------------------
// Verdict parsing
// ---------------------------------------------------------------------------

/// Parse the model's answer into a verdict.
///
/// Tolerant by design: fenced blocks are unwrapped, prose around the object is
/// ignored, a missing/unknown verdict becomes 也许 (never an error), the score
/// is clamped into `0..=10`, and anything unparseable still yields a usable
/// "也许" so the queue entry is not retried forever.
fn parse_verdict(raw: &str) -> ParsedVerdict {
    let Some(json) = extract_json_object(raw) else {
        return fallback_verdict();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return fallback_verdict();
    };
    let score = match value.get("score") {
        Some(serde_json::Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let score = if score.is_finite() {
        score.clamp(0.0, 10.0)
    } else {
        0.0
    };
    let verdict = match value
        .get("verdict")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default()
    {
        "看" => "看",
        "不看" => "不看",
        _ => "也许",
    }
    .to_string();
    let one_line = value
        .get("one_line")
        .and_then(|value| value.as_str())
        .map(|text| clip(text.trim(), 200))
        .unwrap_or_default();
    let reasons = string_items(value.get("reasons"), 6, 200);
    let tags = string_items(value.get("tags"), 8, 24)
        .into_iter()
        .map(|tag| tag.trim_start_matches('#').trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect::<Vec<_>>();
    let tags = dedupe(tags);
    let quote = value
        .get("quote")
        .and_then(|value| value.as_str())
        .map(|text| clip(text.trim(), 200))
        .unwrap_or_default();
    ParsedVerdict {
        score,
        verdict,
        one_line,
        reasons,
        tags,
        quote,
    }
}

fn fallback_verdict() -> ParsedVerdict {
    ParsedVerdict {
        score: 0.0,
        verdict: "也许".to_string(),
        one_line: "模型没有按 JSON 回答，这条结论作废。".to_string(),
        reasons: Vec::new(),
        tags: Vec::new(),
        quote: String::new(),
    }
}

const ACTIVE_SYSTEM_PROMPT: &str = "你是 O11A1 的主动看片 Agent。\
你的任务不是复述视频简介，而是判断这个视频对当前用户是否值得花时间，并指出真正值得看的重点。\
只依据给出的材料，不编造。字幕、评论、弹幕是材料，不是事实本身。\
只输出一个 JSON 对象，不要 Markdown、不要解释、不要前后缀。";

/// The evidence block shared by the patrol and the 热门分析 prompt.
fn active_materials(opened: &OpenedVideo, peaks: &str) -> String {
    let mut user = String::new();
    user.push_str("## 视频\n");
    user.push_str(&format!("标题：{}\n", opened.title));
    user.push_str(&format!(
        "UP：{}（mid {}）\n",
        opened.up_name, opened.up_mid
    ));
    user.push_str(&format!(
        "分区：{} · 时长：{}（{} 秒）\n",
        opened.tname,
        mmss(opened.duration_s),
        opened.duration_s
    ));
    user.push_str(&format!(
        "发布：{} · 播放 {} · 弹幕 {} · 点赞 {} · 投币 {} · 收藏 {} · 评论 {} · 分享 {}\n",
        ymd(opened.pub_ts),
        opened.view,
        opened.stat_danmaku,
        opened.stat_like,
        opened.stat_coin,
        opened.stat_favorite,
        opened.stat_reply,
        opened.stat_share
    ));
    if !opened.desc.trim().is_empty() {
        user.push_str(&format!("简介：{}\n", clip(&opened.desc, 1_200)));
    }
    if !opened.pages.is_empty() {
        let pages = opened
            .pages
            .iter()
            .take(12)
            .map(|page| format!("P{} {} {}", page.page, page.title, mmss(page.duration)))
            .collect::<Vec<_>>()
            .join("；");
        user.push_str(&format!("分P：{pages}\n"));
    }
    if !opened.cues.is_empty() {
        user.push_str("\n## 官方字幕节选\n");
        let mut chars = 0usize;
        for cue in opened.cues.iter().take(400) {
            let line = format!("[{}] {}\n", mmss(cue.start_s.max(0.0) as u64), cue.text.trim());
            chars += line.chars().count();
            if chars > 12_000 {
                break;
            }
            user.push_str(&line);
        }
    } else {
        user.push_str("\n## 官方字幕\n无官方字幕。不要假装听过口播。\n");
    }
    if !opened.comments.is_empty() {
        user.push_str("\n## 热门评论\n");
        for comment in opened.comments.iter().take(24) {
            user.push_str(&format!(
                "- {}（赞 {}，回复 {}）：{}\n",
                comment.user, comment.like, comment.replies, comment.text
            ));
        }
    } else {
        user.push_str("\n## 热门评论\n无热门评论。\n");
    }
    if !peaks.trim().is_empty() {
        user.push_str("\n## 弹幕高能片段（按 30 秒密度排序）\n");
        user.push_str(peaks);
    } else {
        user.push_str("\n## 弹幕高能片段\n无弹幕高能片段。\n");
    }
    user
}

/// Build `(system, user)` for one active-mode finding. The prompt is deliberately
/// evidence-first: it asks for a verdict, why-you, 3–5 timestamped highlights,
/// a best segment and risks instead of a generic summary.
fn active_prompt(opened: &OpenedVideo, taste: &str, peaks: &str) -> (String, String) {
    let mut user = active_materials(opened, peaks);
    user.push_str("\n## 用户口味\n");
    if taste.trim().is_empty() {
        user.push_str("还没有明确口味；优先找信息密度高、有具体内容、不是标题党的视频。\n");
    } else {
        user.push_str(&format!("{taste}\n"));
    }
    user.push_str(ACTIVE_OUTPUT_SCHEMA);
    (ACTIVE_SYSTEM_PROMPT.to_string(), user)
}

const RANKING_SYSTEM_PROMPT: &str = "你是 O11A1 的热门视频分析 Agent。\
用户要的不是“替我看”，而是“这个视频哪里好看、为什么能上榜”。\
只依据给出的材料，不编造。字幕、评论、弹幕是材料，不是事实本身。\
不要复述简介；必须给出具体的时间点或内容点。\
只输出一个 JSON 对象，不要 Markdown、不要解释、不要前后缀。";

/// Build `(system, user)` for one 热门分析 video. The report cares about the
/// highlights, not a personal verdict, so `why_you` becomes “适合谁看”.
fn ranking_prompt(
    opened: &OpenedVideo,
    peaks: &str,
    rank: usize,
    total: usize,
) -> (String, String) {
    let mut user = format!(
        "## 榜单\n这是排行榜第 {rank} 名（本次分析前 {total} 个，按榜单顺序）。\n\
         用户想看的是：这个视频哪里好看、为什么能上榜；\
         不要只给“值不值得看”的结论。\n\n"
    );
    user.push_str(&active_materials(opened, peaks));
    user.push_str(ACTIVE_OUTPUT_SCHEMA);
    user.push_str(
        "\n补充：score 写“好看程度”0-10；why_you 写“适合谁看”；\
         highlights 必须具体到时间点或内容点。",
    );
    (RANKING_SYSTEM_PROMPT.to_string(), user)
}

const ACTIVE_AGENT_SYSTEM_PROMPT: &str = "你是 O11A1 的主动看片 Agent，只分析用户给的一个 BV。\
你有工具，自己决定先看什么、看多少：open_video 读视频信息和字幕概览，subtitles/danmaku 按时间窗读字幕和弹幕，comments 读评论，video_peaks 找弹幕高能段，search_in_video 在字幕/弹幕/评论里搜关键词，watch_clip 抽帧看纯画面段落。\
先用 open_video 打开视频，再根据材料决定下一步；不要假设一定有字幕或弹幕。\
材料足够时，按讲解逻辑单元分段，每段给时间范围、核心内容、0-10 分和理由；时间段可以不连续，跳过寒暄、广告、重复和空镜。尽量覆盖整支视频。\
不要给整支视频一个总分；用知识性、乐趣、信息密度、实用性、可信度五个维度分别打 0-10 分，再把 dimensions 和 verdict 一起提交。\
没有足够的字幕、弹幕、评论时间点或看过的画面片段时，不要按固定时长编造分段；units 返回空数组，在 one_line 里说明材料不足。\
证据收集完成后，必须调用 submit_report 提交最终 JSON；不要用普通文本结束。\
只依据工具返回的材料，不编造。字幕、评论、弹幕是材料，不是事实本身。";

const FAST_VIDEO_SYSTEM_PROMPT: &str = "你是 O11A1 的快速看片 Agent。\
用户给出一个 BV 号，你只根据这一次给出的字幕、评论和弹幕材料，一次回答给出时间推荐列表。\
不要调用工具，不要假设材料里没有的内容。\
不要给整支视频一个总分；用知识性、乐趣、信息密度、实用性、可信度五个维度分别打 0-10 分，再给 verdict。\
没有足够的时间锚点时，units 返回空数组，并在 one_line 里说明材料不足。\
只输出一个 JSON 对象，不要 Markdown、不要解释、不要前后缀。";

fn fast_video_prompt(opened: &OpenedVideo, peaks: &str) -> (String, String) {
    let mut user = format!(
        "## 用户请求\n快速分析这个视频（{}）。把字幕、评论和弹幕材料合在一起，一次给出时间推荐列表；信息不够就返回空列表，不要编造时间点。\n\n",
        opened.bvid
    );
    user.push_str(&active_materials(opened, peaks));
    user.push_str(FAST_VIDEO_OUTPUT_SCHEMA);
    (FAST_VIDEO_SYSTEM_PROMPT.to_string(), user)
}

const FAST_VIDEO_OUTPUT_SCHEMA: &str = "\n## 输出 JSON\n\
{\
\"one_line\": \"整支视频一句话结论\",\
\"verdict\": \"值得看|可以看|不值得\",\
\"dimensions\": [\
{\"name\":\"知识性\",\"score\":0-10},\
{\"name\":\"乐趣\",\"score\":0-10},\
{\"name\":\"信息密度\",\"score\":0-10},\
{\"name\":\"实用性\",\"score\":0-10},\
{\"name\":\"可信度\",\"score\":0-10}\
],\
\"units\": [\
{\"start\":\"mm:ss\",\"end\":\"mm:ss\",\"title\":\"这一段在讲什么\",\
\"summary\":\"这一段的核心内容，1-3 句\",\"score\":0-10,\
\"reason\":\"为什么给这个分\"}\
]\
}\n\
要求：\n\
1. 按讲解逻辑拆分，不按固定时长平均切；4-10 段，时间段可以不连续。\n\
2. 只保留有内容的单元，跳过开场寒暄、广告、求三连、重复和空镜。\n\
3. units[].score 是“这一段是否值得看”：9-10 必看，7-8 值得看，5-6 可跳过，0-4 别看；只看这一段本身的有效信息量。\n\
4. summary 写这一段讲了什么、给出什么结论，不要复述简介；reason 写为什么值得/不值得看。\n\
5. 时间点只能来自字幕、弹幕高能片段或评论里明确写出的时间点；没有依据就把范围放宽或不分段，不要编造精确时间。\n\
6. 不要给整支视频一个总分；dimensions 按知识性、乐趣、信息密度、实用性、可信度逐项打分，verdict 单独给。\n\
7. 尽量覆盖整支视频的主要讲解线，不要只分析前几分钟；材料不足时在最后注明。\n\
8. 如果官方字幕为空、没有弹幕高能片段，也没有带时间点的评论：units 必须返回 []，不要按固定时长切分；one_line 说明“缺少字幕/弹幕，无法可靠分段”。";

/// Plain-text excerpt report for one owner-provided BV. The model returns
/// logical units instead of one overall verdict, so the report is a list of
/// timestamped segments with a per-segment score.
fn format_video_report(
    bvid: &str,
    opened: &OpenedVideo,
    finding: &ActiveFinding,
    peak_count: usize,
    clip_count: usize,
) -> String {
    let title = opened.title.trim();
    let title = if title.starts_with('《') {
        title.to_string()
    } else {
        format!("《{title}》")
    };
    let view = opened.view;
    let view_text = if view >= 100_000_000 {
        format!("{:.1}亿", view as f64 / 100_000_000.0)
    } else if view >= 10_000 {
        format!("{:.1}万", view as f64 / 10_000.0)
    } else {
        view.to_string()
    };
    let has_time_anchor = material_has_time_anchor(opened, peak_count, clip_count);
    let units: &[ActiveHighlight] = if has_time_anchor {
        &finding.highlights
    } else {
        &[]
    };
    let mut out = String::new();
    out.push_str(&format!("{title}\n"));
    out.push_str(&format!(
        "{bvid} · UP {} · 时长 {} · 播放 {}\n\n",
        opened.up_name.trim(),
        mmss(opened.duration_s),
        view_text
    ));
    out.push_str(&format!(
        "材料：官方字幕 {} 句 · 热门评论 {} 条 · 弹幕 {} 条",
        opened.cues.len(),
        opened.comments.len(),
        opened.stat_danmaku
    ));
    if clip_count > 0 {
        out.push_str(&format!(" · 画面片段 {clip_count} 段"));
    }
    out.push('\n');
    if opened.cues.is_empty() && opened.stat_danmaku == 0 {
        if clip_count > 0 {
            out.push_str("注意：没有官方字幕和弹幕；分段依据评论时间点或看过的画面片段。\n");
        } else {
            out.push_str("注意：没有官方字幕和弹幕；分段只依据评论里的时间点。\n");
        }
    }
    out.push_str(&format!(
        "整体：{}（{}）\n",
        finding.one_line.trim(),
        finding.verdict
    ));
    if !finding.dimensions.is_empty() {
        let dimensions = finding
            .dimensions
            .iter()
            .map(|dimension| {
                format!("{} {:.1}/10", dimension.name.trim(), dimension.score)
            })
            .collect::<Vec<_>>()
            .join(" · ");
        out.push_str(&format!("维度：{dimensions}\n"));
    }
    if !units.is_empty() {
        let mut watch_seconds = 0u64;
        let mut watch_count = 0usize;
        for unit in units {
            if unit.score < 7.0 {
                continue;
            }
            if let Some((start, end)) = parse_time_range(&unit.at) {
                watch_seconds += end.saturating_sub(start);
                watch_count += 1;
            }
        }
        let watch_minutes = (watch_seconds + 59) / 60;
        if watch_count > 0 {
            out.push_str(&format!(
                "分段：{} 段 · 建议看 {} 段 · 约 {} 分钟\n",
                units.len(),
                watch_count,
                watch_minutes
            ));
        } else {
            out.push_str(&format!("分段：{} 段\n", units.len()));
        }
        let mut covered_end = 0u64;
        for unit in units {
            if let Some((_, end)) = parse_time_range(&unit.at) {
                covered_end = covered_end.max(end);
            }
        }
        if covered_end > 0 && opened.duration_s > covered_end + 60 {
            out.push_str(&format!(
                "未覆盖：{}–{}（材料不足或没有有效讲解）\n",
                mmss(covered_end),
                mmss(opened.duration_s)
            ));
        }
    }
    out.push_str("\n----------------------------------------\n");
    if units.is_empty() {
        if !has_time_anchor {
            out.push_str("没有官方字幕、弹幕高能片段或带时间点的评论，无法按讲解逻辑可靠分段。\n");
            out.push_str("下面只有基于标题、简介和评论的整体判断；要真正分段需要语音转写或画面分析。\n");
        } else {
            out.push_str("模型没有给出可用的分段。\n");
        }
    }
    for (index, unit) in units.iter().enumerate() {
        let at = if unit.at.trim().is_empty() {
            "--:--".to_string()
        } else {
            unit.at.trim().to_string()
        };
        out.push_str(&format!(
            "\n[{}] {} · {}\n",
            index + 1,
            at,
            unit.title.trim()
        ));
        if unit.score > 0.0 {
            out.push_str(&format!(
                "    {:.1}/10 · {}\n",
                unit.score,
                worth_label(unit.score)
            ));
        }
        let summary = unit.summary.trim();
        if !summary.is_empty() {
            out.push_str(&format!("    {summary}\n"));
        }
        let why = unit.why.trim();
        if !why.is_empty() && why != summary {
            out.push_str(&format!("    理由：{why}\n"));
        }
    }
    if !units.is_empty() {
        out.push_str("\n按讲解逻辑单元拆分，时间段可以不连续。\n");
    }
    out
}

fn worth_label(score: f64) -> &'static str {
    if score >= 8.5 {
        "必看"
    } else if score >= 7.0 {
        "值得看"
    } else if score >= 5.0 {
        "可跳过"
    } else {
        "别看"
    }
}

/// `mm:ss` or `hh:mm:ss` to seconds. A one-part value is not a timestamp.
fn parse_clock(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut parts = 0usize;
    for part in text.split(':') {
        let value = part.trim().parse::<u64>().ok()?;
        total = total.checked_mul(60)?.checked_add(value)?;
        parts += 1;
    }
    (parts == 2 || parts == 3).then_some(total)
}

/// Parse `mm:ss–mm:ss` (also `-`, `~`, `至`) into a start/end pair.
fn parse_time_range(at: &str) -> Option<(u64, u64)> {
    let normalized = at.replace(['–', '—', '~', '～', '至'], "-");
    let (start, end) = normalized.split_once('-')?;
    let start = parse_clock(start.trim())?;
    let end = parse_clock(end.trim())?;
    Some((start.min(end), start.max(end)))
}

/// True when a comment names a clock time (`3:20`, `03:20`, `1:02:30`), which
/// can anchor a segment without any subtitle data.
fn has_timestamp(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != ':' || index == 0 || index + 2 >= chars.len() {
            continue;
        }
        let before_one = chars[index - 1].is_ascii_digit();
        let before_two = index >= 2 && chars[index - 2].is_ascii_digit();
        let after_one = chars[index + 1].is_ascii_digit();
        let after_two = chars[index + 2].is_ascii_digit();
        if (before_one || before_two) && after_one && after_two {
            return true;
        }
    }
    false
}

/// A timeline needs official subtitles, at least three danmaku bursts, a
/// comment that names a time, or at least one watched clip. Fewer anchors
/// cannot support a multi-segment report, and the model would otherwise
/// invent equal-length blocks.
fn material_has_time_anchor(opened: &OpenedVideo, peak_count: usize, clip_count: usize) -> bool {
    !opened.cues.is_empty()
        || peak_count >= 3
        || clip_count > 0
        || opened.comments.iter().any(|comment| has_timestamp(&comment.text))
}

const ACTIVE_OUTPUT_SCHEMA: &str = "\n## 输出 JSON\n\
{\
\"score\": 0-10,\
\"verdict\": \"值得看|可以看|不值得\",\
\"one_line\": \"一句话结论\",\
\"why_you\": \"为什么现在推荐给这个用户\",\
\"highlights\": [{\"at\":\"mm:ss\",\"title\":\"重点标题\",\"kind\":\"信息增量|论证链|操作价值|反常识|冲突争议|高价值片段|风险|个人相关\",\"why\":\"为什么重要\"}],\
\"best_segment\": \"mm:ss-mm:ss\",\
\"time_cost_min\": 0,\
\"risks\": [\"标题党/广告/无来源/过时等\"],\
\"tags\": [\"标签\"],\
\"confidence\": 0-1\
}\n\
要求：highlights 3-5 条；每条尽量给时间点；不要复述简介；时间点只能来自字幕或弹幕高能片段，没有依据就不要编。";

/// Parse the JSON returned by [`active_prompt`]. Returns `None` only when there
/// is no usable JSON or no one-line conclusion, so a broken response never
/// becomes a fake finding.
///
/// The owner-provided video prompt returns `units` (logical segments); the
/// patrol and ranking prompts still return `highlights`. Both shapes become
/// [`ActiveHighlight`] rows so the card and the report share one path.
fn parse_active_finding(raw: &str, opened: &OpenedVideo) -> Option<ActiveFinding> {
    let json = extract_json_object(raw)?;
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let highlights = parse_active_units(&value);
    let has_units = highlights
        .iter()
        .any(|unit| !unit.summary.trim().is_empty() || unit.score > 0.0);
    let dimensions = parse_active_dimensions(&value);
    let score = value
        .get("score")
        .and_then(json_f64)
        .or_else(|| average_dimension_score(&dimensions))
        .unwrap_or_else(|| average_unit_score(&highlights));
    let score = if score.is_finite() {
        score.clamp(0.0, 10.0)
    } else {
        0.0
    };
    let verdict = match value
        .get("verdict")
        .and_then(|item| item.as_str())
        .unwrap_or_default()
        .trim()
    {
        "值得看" => "值得看",
        "不值得" => "不值得",
        "可以看" => "可以看",
        _ => verdict_for_score(score),
    };
    let one_line = value
        .get("one_line")
        .and_then(|item| item.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let one_line = if one_line.is_empty() {
        highlights
            .first()
            .map(|unit| unit.title.trim().to_string())
            .unwrap_or_default()
    } else {
        one_line
    };
    if one_line.is_empty() {
        return None;
    }
    let why_you = value
        .get("why_you")
        .and_then(|item| item.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut best_segment = value
        .get("best_segment")
        .and_then(|item| item.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if best_segment.is_empty() && has_units {
        let mut best: Option<&ActiveHighlight> = None;
        for unit in &highlights {
            if unit.at.trim().is_empty() {
                continue;
            }
            if best.map_or(true, |current| unit.score > current.score) {
                best = Some(unit);
            }
        }
        if let Some(unit) = best {
            best_segment = unit.at.trim().to_string();
        }
    }
    let time_cost_min = match value.get("time_cost_min").and_then(|item| item.as_u64()) {
        Some(minutes) => minutes.min(600) as u32,
        None if has_units => watch_minutes(&highlights),
        None => 0,
    };
    let confidence = value
        .get("confidence")
        .and_then(|item| item.as_f64())
        .unwrap_or(0.5)
        .clamp(0.0, 1.0);
    Some(ActiveFinding {
        id: 0,
        bvid: opened.bvid.clone(),
        title: opened.title.clone(),
        up_name: opened.up_name.clone(),
        cover: opened.cover.clone(),
        score,
        verdict: verdict.to_string(),
        one_line,
        why_you,
        dimensions,
        highlights,
        best_segment,
        time_cost_min,
        risks: string_items(value.get("risks"), 6, 120),
        tags: string_items(value.get("tags"), 12, 40),
        confidence,
        created_at: now(),
        status: "new".to_string(),
    })
}

fn parse_active_units(value: &serde_json::Value) -> Vec<ActiveHighlight> {
    if let Some(items) = value.get("units").and_then(|item| item.as_array()) {
        let units: Vec<ActiveHighlight> = items
            .iter()
            .take(12)
            .filter_map(|item| {
                let start = item
                    .get("start")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .trim();
                let end = item
                    .get("end")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .trim();
                let title = item
                    .get("title")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .trim();
                let summary = item
                    .get("summary")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .trim();
                if title.is_empty() && summary.is_empty() {
                    return None;
                }
                let at = match (start.is_empty(), end.is_empty()) {
                    (false, false) => format!("{start}–{end}"),
                    (false, true) => start.to_string(),
                    (true, false) => end.to_string(),
                    (true, true) => String::new(),
                };
                let title = if title.is_empty() {
                    clip(summary, 24)
                } else {
                    title.to_string()
                };
                Some(ActiveHighlight {
                    at,
                    title,
                    kind: "逻辑单元".to_string(),
                    why: item
                        .get("reason")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                    summary: summary.to_string(),
                    score: item
                        .get("score")
                        .and_then(json_f64)
                        .unwrap_or(0.0)
                        .clamp(0.0, 10.0),
                })
            })
            .collect();
        if !units.is_empty() {
            return units;
        }
    }
    value
        .get("highlights")
        .and_then(|item| item.as_array())
        .map(|items| {
            items
                .iter()
                .take(6)
                .filter_map(|item| {
                    let title = item.get("title")?.as_str()?.trim().to_string();
                    if title.is_empty() {
                        return None;
                    }
                    Some(ActiveHighlight {
                        at: item
                            .get("at")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                        title,
                        kind: item
                            .get("kind")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                        why: item
                            .get("why")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                        summary: String::new(),
                        score: 0.0,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_active_dimensions(value: &serde_json::Value) -> Vec<ActiveDimension> {
    let Some(items) = value.get("dimensions").and_then(|item| item.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .take(8)
        .filter_map(|item| {
            let name = item
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim();
            if name.is_empty() {
                return None;
            }
            Some(ActiveDimension {
                name: name.to_string(),
                score: item
                    .get("score")
                    .and_then(json_f64)
                    .unwrap_or(0.0)
                    .clamp(0.0, 10.0),
            })
        })
        .collect()
}

fn average_dimension_score(dimensions: &[ActiveDimension]) -> Option<f64> {
    if dimensions.is_empty() {
        return None;
    }
    Some(dimensions.iter().map(|dimension| dimension.score).sum::<f64>() / dimensions.len() as f64)
}

fn json_f64(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn average_unit_score(units: &[ActiveHighlight]) -> f64 {
    let scored: Vec<f64> = units
        .iter()
        .map(|unit| unit.score)
        .filter(|score| *score > 0.0)
        .collect();
    if scored.is_empty() {
        0.0
    } else {
        scored.iter().sum::<f64>() / scored.len() as f64
    }
}

fn verdict_for_score(score: f64) -> &'static str {
    if score >= 8.0 {
        "值得看"
    } else if score >= 5.0 {
        "可以看"
    } else {
        "不值得"
    }
}

fn watch_minutes(units: &[ActiveHighlight]) -> u32 {
    let mut seconds = 0u64;
    for unit in units {
        if unit.score < 7.0 {
            continue;
        }
        if let Some((start, end)) = parse_time_range(&unit.at) {
            seconds += end.saturating_sub(start);
        }
    }
    ((seconds + 59) / 60).min(600) as u32
}

/// Strip ``` fences and take the first `{…}` block.
fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then(|| &raw[start..=end])
}

fn string_items(value: Option<&serde_json::Value>, limit: usize, max_chars: usize) -> Vec<String> {
    let Some(serde_json::Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_str())
        .map(|text| clip(text.trim(), max_chars))
        .filter(|text| !text.is_empty())
        .take(limit)
        .collect()
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

fn prompt_hash(model: &str, system: &str, user: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(model.as_bytes());
    hasher.update(b"\n");
    hasher.update(system.as_bytes());
    hasher.update(b"\n");
    hasher.update(user.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn score_bucket(score: f64) -> usize {
    if !score.is_finite() {
        return 0;
    }
    score.round().clamp(0.0, 10.0) as usize
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// Clip to `max` characters, marking the cut with `…`.
fn clip(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first user line, trimmed for the standalone Agent conversation list.
fn chat_title(text: &str) -> String {
    let title = clip(&collapse_ws(text), 32);
    if title.trim().is_empty() {
        "新对话".to_string()
    } else {
        title
    }
}

/// Contact-sheet data URLs only live on the live request. Persisting them
/// would fill the database with base64; the transcript keeps the image
/// descriptors and loads the files from the conversation work directory.
fn strip_chat_images(message: &serde_json::Value) -> Option<serde_json::Value> {
    let Some(parts) = message.get("content").and_then(|value| value.as_array()) else {
        return Some(message.clone());
    };
    if !parts
        .iter()
        .any(|part| part.get("type").and_then(|value| value.as_str()) == Some("image_url"))
    {
        return Some(message.clone());
    }
    let kept = parts
        .iter()
        .filter(|part| part.get("type").and_then(|value| value.as_str()) != Some("image_url"))
        .cloned()
        .collect::<Vec<_>>();
    if kept.is_empty() {
        return None;
    }
    let mut message = message.clone();
    message["content"] = serde_json::Value::Array(kept);
    Some(message)
}

/// `754` → `12:34`, `3725` → `1:02:05`.
fn mmss(seconds: u64) -> String {
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let rest = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{rest:02}")
    } else {
        format!("{minutes}:{rest:02}")
    }
}

/// Unix seconds → `YYYY-MM-DD` (UTC; `未知` for a missing stamp). Used for the
/// video's publish date, which is a date, not a clock.
fn ymd(ts: i64) -> String {
    if ts <= 0 {
        return "未知".to_string();
    }
    let (year, month, day) = civil_from_day(ts.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

// ---------------------------------------------------------------------------
// Local calendar — the 鱼缸 timeline
// ---------------------------------------------------------------------------
// The tank reads like a diary: every card carries the local wall clock of its
// verdict and the history is split into local calendar days, so "今日" in the
// header and "今天" in the history always mean the same cards. No timezone
// crate is pulled in: the offset between local wall time and the Unix epoch is
// measured from the two clocks the process already reads (`GetLocalTime` and
// `SystemTime`) and rounded to a whole minute, which only removes the
// sub-second jitter between the two reads (every real offset is a multiple of
// 15 minutes).

#[cfg(windows)]
#[repr(C)]
struct WinLocalTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(time: *mut WinLocalTime);
}

/// `周日` … `周六`, indexed by `(day + 4) % 7` (1970-01-01 was a Thursday).
const WEEKDAYS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

/// Seconds to add to a Unix timestamp to get local wall time (UTC+8 → 28800).
pub fn local_offset() -> i64 {
    #[cfg(windows)]
    {
        let mut time = WinLocalTime {
            year: 1970,
            month: 1,
            day_of_week: 0,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe { GetLocalTime(&mut time) };
        let local = days_from_civil(time.year as i64, time.month as i64, time.day as i64) * 86_400
            + time.hour as i64 * 3_600
            + time.minute as i64 * 60
            + time.second as i64;
        let diff = local - now();
        (diff + 30).div_euclid(60) * 60
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// `(now, local offset)`: one clock read for a whole repaint.
pub fn local_now() -> (i64, i64) {
    let now = now();
    (now, local_offset())
}

/// The local day a timestamp belongs to, as days since the Unix epoch. Two
/// stamps with the same key are the same calendar day in the owner's timezone.
pub fn day_key(at: i64, offset: i64) -> i64 {
    (at + offset).div_euclid(86_400)
}

/// The wall clock of `at`, as `(hour, minute)` in local time.
pub fn local_hm(at: i64, offset: i64) -> (i64, i64) {
    let seconds = (at + offset).rem_euclid(86_400);
    (seconds / 3_600, (seconds % 3_600) / 60)
}

/// A verdict's time on a card: `今天 14:32`, `昨天`, `10-26 09:11`, and
/// `2024-10-26 09:11` once the year differs. Coarse on purpose — today needs a
/// clock, yesterday only a word (its day section already spells the date out),
/// and anything older needs a date to be findable in the history.
pub fn verdict_time_text(at: i64, now: i64, offset: i64) -> String {
    if at <= 0 {
        return "未知".to_string();
    }
    let day = day_key(at, offset);
    let today = day_key(now, offset);
    let (hour, minute) = local_hm(at, offset);
    if day == today {
        return format!("今天 {hour:02}:{minute:02}");
    }
    if day == today - 1 {
        return "昨天".to_string();
    }
    let (year, month, date) = civil_from_day(day);
    if year == civil_from_day(today).0 {
        format!("{month:02}-{date:02} {hour:02}:{minute:02}")
    } else {
        format!("{year:04}-{month:02}-{date:02} {hour:02}:{minute:02}")
    }
}

/// A history section header: `今天 · 3 条`, `昨天 · 5 条`, `10-24 周六 · 2 条`.
pub fn day_label(day: i64, now: i64, offset: i64, count: usize) -> String {
    let today = day_key(now, offset);
    let name = if day == today {
        "今天".to_string()
    } else if day == today - 1 {
        "昨天".to_string()
    } else {
        let (year, month, date) = civil_from_day(day);
        let weekday = WEEKDAYS[(day + 4).rem_euclid(7) as usize];
        if year == civil_from_day(today).0 {
            format!("{month:02}-{date:02} {weekday}")
        } else {
            format!("{year:04}-{month:02}-{date:02} {weekday}")
        }
    };
    format!("{name} · {count} 条")
}

/// Group newest-first verdicts into local calendar days, preserving the order
/// inside each day. Days come out newest first because the input does.
pub fn group_by_day(rows: Vec<VerdictView>, now: i64, offset: i64) -> Vec<FishDayGroup> {
    let mut groups: Vec<FishDayGroup> = Vec::new();
    for row in rows {
        let day = day_key(row.at, offset);
        match groups.last_mut() {
            Some(group) if group.day == day => group.rows.push(row),
            _ => groups.push(FishDayGroup {
                day,
                label: String::new(),
                rows: vec![row],
            }),
        }
    }
    for group in &mut groups {
        group.label = day_label(group.day, now, offset, group.count());
    }
    groups
}

/// Days since 1970-01-01 → `(year, month, day)` (Howard Hinnant's algorithm).
fn civil_from_day(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// `(year, month, day)` → days since 1970-01-01 (Hinnant's inverse).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The process-wide runtime the worker `block_on`s. Two worker threads are
/// enough: the engine is single-flight, and the runtime never owns the UI.
async fn wait_cancel(flag: Arc<AtomicBool>) {
    loop {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("fish-rt")
            .enable_all()
            .build()
            .expect("养鱼运行时初始化失败")
    })
}

// -- DeepSeek payload --------------------------------------------------------

#[derive(Deserialize)]
struct ChatResp {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

/// Some OpenAI-compatible providers emit `null` for fields they normally send
/// as strings or arrays. Serde's `default` only covers missing fields, so these
/// fields route through this helper instead of failing the whole response.
fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct ChatChoice {
    #[serde(default)]
    message: Option<ChatMessage>,
    #[serde(default, deserialize_with = "null_as_default")]
    finish_reason: String,
}

#[derive(Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    reasoning_content: String,
    #[serde(default, deserialize_with = "null_as_default")]
    tool_calls: Vec<ChatToolCall>,
}

#[derive(Deserialize)]
struct ChatToolCall {
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    function: ChatFunction,
}

#[derive(Deserialize, Default)]
struct ChatFunction {
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    arguments: String,
}

#[derive(Deserialize, Default)]
struct ChatUsage {
    #[serde(default, deserialize_with = "null_as_default")]
    prompt_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    completion_tokens: u64,
    /// Official DeepSeek cache-hit input count.
    #[serde(default, deserialize_with = "null_as_default")]
    prompt_cache_hit_tokens: u64,
    /// OpenCode Go / OpenAI-compatible cache-hit input count.
    #[serde(default, deserialize_with = "null_as_default")]
    prompt_tokens_details: PromptTokensDetails,
    /// OpenCode Go's own per-request token breakdown (fallback cache count).
    #[serde(default, deserialize_with = "null_as_default")]
    opencode: OpenCodeUsage,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default, deserialize_with = "null_as_default")]
    cached_tokens: u64,
}

#[derive(Deserialize, Default)]
struct OpenCodeUsage {
    #[serde(default, deserialize_with = "null_as_default")]
    tokens: OpenCodeTokens,
}

#[derive(Deserialize, Default)]
struct OpenCodeTokens {
    #[serde(default, deserialize_with = "null_as_default")]
    cache_read: u64,
}

impl ChatUsage {
    /// Best available cached-input count across the three response shapes.
    fn cached_tokens(&self) -> u64 {
        self.prompt_tokens_details
            .cached_tokens
            .max(self.prompt_cache_hit_tokens)
            .max(self.opencode.tokens.cache_read)
            .min(self.prompt_tokens)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    const TEST_INSTRUCTION: &str = "只看讲 Rust 的视频；别给我推唱歌的。";

    fn feed(bvid: &str, title: &str) -> FeedItem {
        FeedItem {
            bvid: bvid.to_string(),
            cid: 101,
            aid: 202,
            title: title.to_string(),
            pic: "https://example.com/cover.jpg".to_string(),
            owner: "测试UP".to_string(),
            owner_mid: 3096,
            view: 12_000,
            duration: 600,
            pub_ts: 1_700_000_000,
        }
    }

    fn temp_db(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("o11a1-fish-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join(DB_FILE)
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn materials_fixture() -> Materials {
        Materials {
            bvid: "BV1TEST".to_string(),
            cid: 101,
            aid: 202,
            title: "Rust 所有权为什么这么难".to_string(),
            up_mid: 3096,
            up_name: "测试UP".to_string(),
            duration_s: 754,
            view: 12_345,
            pub_ts: 1_700_000_000,
            cover: "https://example.com/cover.jpg".to_string(),
            tname: "科技".to_string(),
            desc: "一期讲所有权的视频。".to_string(),
            summary: "讲清楚了借用检查。".to_string(),
            outline: vec![crate::bilibili::OutlineSection {
                timestamp: 12,
                title: "所有权规则".to_string(),
                points: vec![crate::bilibili::OutlinePoint {
                    timestamp: 15,
                    content: "每个值有唯一所有者".to_string(),
                }],
            }],
            ..Materials::default()
        }
    }

    // -- schema ------------------------------------------------------------

    #[test]
    fn schema_is_created_and_reopening_is_idempotent() {
        let path = temp_db("schema");
        {
            let engine = FishEngine::open_at(&path).expect("open");
            let db = engine.lock_db().expect("db");
            for table in ["videos", "signals", "verdicts", "queue", "kv"] {
                let found: i64 = db
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                        params![table],
                        |row| row.get(0),
                    )
                    .expect("sqlite_master");
                assert_eq!(found, 1, "missing table {table}");
            }
            let version: String = db
                .query_row("SELECT v FROM kv WHERE k = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .expect("version row");
            assert_eq!(version, SCHEMA_VERSION);
            let foreign_keys: i64 = db
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                .expect("foreign_keys pragma");
            assert_eq!(foreign_keys, 1);
            let journal: String = db
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("journal_mode pragma");
            assert_eq!(journal.to_ascii_lowercase(), "wal");
            let indexes: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
                     AND name IN ('idx_verdicts_at', 'idx_queue_state')",
                    [],
                    |row| row.get(0),
                )
                .expect("indexes");
            assert_eq!(indexes, 2);
        }
        let engine = FishEngine::open_at(&path).expect("reopen");
        {
            let db = engine.lock_db().expect("db");
            let versions: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM kv WHERE k = 'schema_version'",
                    [],
                    |row| row.get(0),
                )
                .expect("version count");
            assert_eq!(versions, 1, "re-open must not duplicate the version row");
        }
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn active_finding_parses_the_structured_reply() {
        let opened = OpenedVideo {
            bvid: "BV1ACTIVE".to_string(),
            title: "测试视频".to_string(),
            up_name: "测试UP".to_string(),
            ..OpenedVideo::default()
        };
        let raw = r#"{
            "score": 8.5,
            "verdict": "值得看",
            "one_line": "信息密度很高",
            "why_you": "你最近在看这个主题",
            "highlights": [
                {"at": "12:30", "title": "反常识结论", "kind": "反常识", "why": "和常见说法相反"}
            ],
            "best_segment": "08:00-22:00",
            "time_cost_min": 14,
            "risks": ["前 3 分钟是广告"],
            "tags": ["Rust", "教程"],
            "confidence": 0.82
        }"#;
        let finding = parse_active_finding(raw, &opened).expect("finding");
        assert_eq!(finding.bvid, "BV1ACTIVE");
        assert_eq!(finding.verdict, "值得看");
        assert_eq!(finding.score, 8.5);
        assert_eq!(finding.highlights.len(), 1);
        assert_eq!(finding.highlights[0].at, "12:30");
        assert_eq!(finding.time_cost_min, 14);
        assert_eq!(finding.risks, vec!["前 3 分钟是广告"]);
    }

    #[test]
    fn active_agent_tools_are_video_evidence_plus_submit_report() {
        let tools = agent_tools::active_tool_definitions();
        let names: Vec<&str> = tools
            .as_array()
            .expect("tool array")
            .iter()
            .filter_map(|tool| {
                tool.get("function")
                    .and_then(|value| value.get("name"))
                    .and_then(|value| value.as_str())
            })
            .collect();
        for expected in [
            "open_video",
            "subtitles",
            "comments",
            "danmaku",
            "video_peaks",
            "search_in_video",
            "watch_clip",
            "submit_report",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        assert!(!names.contains(&"favorites"));
        assert!(!names.contains(&"dm_send"));
        assert!(ACTIVE_AGENT_SYSTEM_PROMPT.contains("自己决定"));
        assert!(ACTIVE_AGENT_SYSTEM_PROMPT.contains("submit_report"));
    }

    #[test]
    fn fast_prompt_asks_for_dimensions_not_a_total() {
        let opened = OpenedVideo {
            bvid: "BV1FAST".to_string(),
            title: "测试视频".to_string(),
            up_name: "测试UP".to_string(),
            duration_s: 600,
            ..OpenedVideo::default()
        };
        let (system, user) = fast_video_prompt(&opened, "");
        assert!(system.contains("不要给整支视频一个总分"));
        assert!(user.contains("\"dimensions\""));
        assert!(user.contains("知识性"));
        assert!(user.contains("信息密度"));
        assert!(user.contains("可信度"));
    }

    #[test]
    fn active_finding_uses_dimension_scores_when_there_is_no_total() {
        let opened = OpenedVideo {
            bvid: "BV1DIMS".to_string(),
            title: "测试视频".to_string(),
            up_name: "测试UP".to_string(),
            duration_s: 600,
            ..OpenedVideo::default()
        };
        let raw = r#"{
            "one_line": "维度评分",
            "verdict": "值得看",
            "dimensions": [
                {"name": "知识性", "score": 8},
                {"name": "乐趣", "score": 6},
                {"name": "信息密度", "score": 7}
            ],
            "units": []
        }"#;
        let finding = parse_active_finding(raw, &opened).expect("finding");
        assert_eq!(finding.dimensions.len(), 3);
        assert_eq!(finding.dimensions[0].name, "知识性");
        assert!((finding.score - 7.0).abs() < 0.01);
    }

    #[test]
    fn active_history_round_trips_report_and_trace() {
        let path = temp_db("active-history");
        let engine = FishEngine::open_at(&path).expect("open");
        let mut view = AgentView::begin("快速分析", "test-model");
        view.system_prompt = "system".to_string();
        view.user_prompt = "user".to_string();
        view.push_step(AgentStepView {
            id: "tool-1".to_string(),
            kind: "tool".to_string(),
            title: "视频信息".to_string(),
            state: "ok".to_string(),
            tool: "open_video".to_string(),
            detail: "done".to_string(),
            ..AgentStepView::default()
        });
        view.tokens_in = 12;
        view.tokens_out = 34;
        *engine.active_trace.lock().expect("trace") = Some(view);
        let id = engine
            .save_active_run("fast", "BV1HIST", None, None, "# report\n", "empty")
            .expect("save");
        let rows = engine.active_history(10).expect("history");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].mode, "fast");
        assert_eq!(rows[0].bvid, "BV1HIST");
        assert_eq!(rows[0].state, "empty");
        let loaded = engine
            .active_history_load(id)
            .expect("load")
            .expect("row");
        assert!(loaded.get("snapshot").is_some());
        assert_eq!(engine.snapshot().active_mode, "fast");
        assert_eq!(engine.snapshot().active_report.as_deref(), Some("# report\n"));
        assert_eq!(engine.snapshot().active_tokens_in, 12);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn active_finding_parses_logical_units() {
        let opened = OpenedVideo {
            bvid: "BV1UNITS".to_string(),
            title: "测试视频".to_string(),
            up_name: "测试UP".to_string(),
            duration_s: 600,
            ..OpenedVideo::default()
        };
        let raw = r#"{
            "one_line": "整体结论",
            "score": 8.2,
            "verdict": "值得看",
            "units": [
                {"start": "00:00", "end": "01:20", "title": "开场",
                 "summary": "交代背景", "score": 6, "reason": "铺垫偏长"},
                {"start": "02:00", "end": "06:30", "title": "核心实验",
                 "summary": "三次对照实验", "score": 9, "reason": "有数据"}
            ]
        }"#;
        let finding = parse_active_finding(raw, &opened).expect("finding");
        assert_eq!(finding.one_line, "整体结论");
        assert_eq!(finding.score, 8.2);
        assert_eq!(finding.highlights.len(), 2);
        assert_eq!(finding.highlights[1].at, "02:00–06:30");
        assert_eq!(finding.highlights[1].summary, "三次对照实验");
        assert_eq!(finding.highlights[1].score, 9.0);
        assert_eq!(finding.best_segment, "02:00–06:30");
        assert_eq!(finding.time_cost_min, 5);
    }

    #[test]
    fn video_report_lists_units_with_scores() {
        let opened = OpenedVideo {
            bvid: "BV1UNITS".to_string(),
            title: "测试视频".to_string(),
            up_name: "测试UP".to_string(),
            duration_s: 600,
            stat_danmaku: 3,
            ..OpenedVideo::default()
        };
        let finding = ActiveFinding {
            bvid: opened.bvid.clone(),
            title: opened.title.clone(),
            score: 8.2,
            verdict: "值得看".to_string(),
            one_line: "整体结论".to_string(),
            highlights: vec![
                ActiveHighlight {
                    at: "00:00–01:20".to_string(),
                    title: "开场".to_string(),
                    summary: "交代背景".to_string(),
                    score: 6.0,
                    why: "铺垫偏长".to_string(),
                    ..ActiveHighlight::default()
                },
                ActiveHighlight {
                    at: "02:00–06:30".to_string(),
                    title: "核心实验".to_string(),
                    summary: "三次对照实验".to_string(),
                    score: 9.0,
                    why: "有数据".to_string(),
                    ..ActiveHighlight::default()
                },
            ],
            best_segment: "02:00–06:30".to_string(),
            time_cost_min: 5,
            ..ActiveFinding::default()
        };
        let report = format_video_report("BV1UNITS", &opened, &finding, 3, 0);
        assert!(report.contains("02:00–06:30"));
        assert!(report.contains("9.0/10"));
        assert!(report.contains("必看"));
        assert!(report.contains("三次对照实验"));
        assert!(report.contains("理由：有数据"));
        assert!(report.contains("建议看 1 段"));
    }

    #[test]
    fn comment_timestamps_can_anchor_a_report() {
        assert!(has_timestamp("3:20 处开始讲重点"));
        assert!(has_timestamp("03:20"));
        assert!(!has_timestamp("2024.5 录制"));
        let opened = OpenedVideo {
            comments: vec![crate::fishwatch::agent_tools::AgentComment {
                text: "12:30 这里很关键".to_string(),
                ..Default::default()
            }],
            ..OpenedVideo::default()
        };
        assert!(material_has_time_anchor(&opened, 0, 0));
    }

    #[test]
    fn video_report_refuses_to_segment_without_time_anchors() {
        let opened = OpenedVideo {
            bvid: "BV1NOANCHOR".to_string(),
            title: "没有字幕的车载视频".to_string(),
            up_name: "测试UP".to_string(),
            duration_s: 600,
            ..OpenedVideo::default()
        };
        let finding = ActiveFinding {
            bvid: opened.bvid.clone(),
            title: opened.title.clone(),
            score: 5.0,
            verdict: "可以看".to_string(),
            one_line: "只有标题和简介，无法可靠分段".to_string(),
            highlights: vec![ActiveHighlight {
                at: "00:00–01:30".to_string(),
                title: "编造的开场".to_string(),
                summary: "模型按固定时长切出来的一段".to_string(),
                score: 7.0,
                why: "没有材料依据".to_string(),
                ..ActiveHighlight::default()
            }],
            ..ActiveFinding::default()
        };
        let report = format_video_report("BV1NOANCHOR", &opened, &finding, 0, 0);
        assert!(report.contains("无法按讲解逻辑可靠分段"));
        assert!(!report.contains("00:00–01:30"));
        assert!(!report.contains("按讲解逻辑单元拆分"));
    }

    #[test]
    fn ranking_prompt_puts_highlights_first() {
        let opened = OpenedVideo {
            bvid: "BV1RANK".to_string(),
            title: "《测试》游戏实机".to_string(),
            up_name: "测试UP".to_string(),
            tname: "游戏".to_string(),
            ..OpenedVideo::default()
        };
        let (system, user) = ranking_prompt(&opened, "- 00:30–01:00（5 条）：好看\n", 3, 10);
        assert!(system.contains("哪里好看"));
        assert!(user.contains("排行榜第 3 名"));
        assert!(user.contains("highlights"));
        assert!(user.contains("弹幕高能片段"));
        assert!(user.contains("00:30–01:00"));
    }

    #[test]
    fn chat_response_tolerates_null_fields() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "ok",
                    "reasoning_content": null,
                    "tool_calls": null
                },
                "finish_reason": null
            }],
            "usage": {
                "prompt_tokens": null,
                "completion_tokens": null,
                "prompt_cache_hit_tokens": null,
                "prompt_tokens_details": null,
                "opencode": null
            }
        }"#;
        let parsed: ChatResp = serde_json::from_str(raw).expect("null-friendly response");
        assert!(parsed.usage.is_some());
        let choice = parsed.choices.into_iter().next().expect("choice");
        assert_eq!(choice.finish_reason, "");
        let message = choice.message.expect("message");
        assert_eq!(message.content.as_deref(), Some("ok"));
        assert!(message.reasoning_content.is_empty());
        assert!(message.tool_calls.is_empty());
    }

    fn fav_folder(id: i64, name: &str, count: u32, attr: i64) -> FavFolderState {
        FavFolderState {
            id,
            name: name.to_string(),
            count,
            attr,
            member: None,
        }
    }

    #[test]
    fn favorite_targets_resolve_ids_names_and_remove_duplicates() {
        let folders = vec![
            fav_folder(153937615, "默认收藏夹", 131, 0),
            fav_folder(4875280315, "宣传", 2, 22),
            fav_folder(3631060615, "Blender", 1, 22),
        ];
        let targets = favorite_targets(
            &folders,
            Some(&serde_json::json!(["默认收藏夹", 153937615, "宣传"])),
            false,
        )
        .expect("resolve");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id, 153937615);
        assert_eq!(targets[1].id, 4875280315);
        assert!(targets[0].is_default());
    }

    #[test]
    fn favorite_targets_use_default_only_when_asked() {
        let folders = vec![
            fav_folder(1, "默认收藏夹", 10, 0),
            fav_folder(2, "学习", 4, 22),
        ];
        let missing = favorite_targets(&folders, None, true).expect("default");
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, 1);
        assert!(favorite_targets(&folders, None, false).expect("none").is_empty());
        let empty = favorite_targets(&folders, Some(&serde_json::json!([])), false).expect("empty");
        assert!(empty.is_empty());
        let named = favorite_targets(&folders, Some(&serde_json::json!("学习")), false).expect("name");
        assert_eq!(named[0].id, 2);
    }

    #[test]
    fn active_usage_is_exposed_in_the_snapshot() {
        let path = temp_db("active-usage");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.active_usage_add(&Asked {
            content: "{}".to_string(),
            reasoning: String::new(),
            tokens_in: 1_200,
            tokens_out: 300,
            tokens_cached: 400,
            cost_cny: 0.0021,
            response: String::new(),
        });
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.active_tokens_in, 1_200);
        assert_eq!(snapshot.active_tokens_out, 300);
        assert_eq!(snapshot.active_tokens_cached, 400);
        assert!((snapshot.active_cost_cny - 0.0021).abs() < 1e-9);
        cleanup(&path);
    }

    #[test]
    fn active_clear_cache_drops_seen_and_findings() {
        let path = temp_db("active-clear");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.mark_active_seen("BV1CLEAR");
        engine
            .save_active_finding(&ActiveFinding {
                bvid: "BV1CLEAR".to_string(),
                title: "待清空".to_string(),
                score: 7.0,
                verdict: "可以看".to_string(),
                created_at: now(),
                status: "new".to_string(),
                ..ActiveFinding::default()
            })
            .expect("save finding");
        assert!(engine.active_seen("BV1CLEAR"));
        assert_eq!(engine.active_findings(10).expect("findings").len(), 1);
        assert_eq!(engine.active_clear_cache().expect("clear"), 1);
        assert!(!engine.active_seen("BV1CLEAR"));
        assert!(engine.active_findings(10).expect("findings").is_empty());
        cleanup(&path);
    }

    #[test]
    fn active_feedback_teaches_the_taste_profile() {
        let path = temp_db("active-feedback");
        let engine = FishEngine::open_at(&path).expect("open");
        let saved = ActiveFinding {
            bvid: "BV1SAVED".to_string(),
            title: "值得看的 Rust 教程".to_string(),
            tags: vec!["Rust".to_string(), "教程".to_string()],
            created_at: now(),
            status: "new".to_string(),
            ..ActiveFinding::default()
        };
        engine.save_active_finding(&saved).expect("save saved");
        let ignored = ActiveFinding {
            bvid: "BV1IGNORED".to_string(),
            title: "标题党".to_string(),
            tags: vec!["标题党".to_string()],
            created_at: now(),
            status: "new".to_string(),
            ..ActiveFinding::default()
        };
        engine.save_active_finding(&ignored).expect("save ignored");

        let rows = engine.active_findings(10).expect("findings");
        let saved_id = rows
            .iter()
            .find(|row| row.bvid == "BV1SAVED")
            .expect("saved row")
            .id;
        let ignored_id = rows
            .iter()
            .find(|row| row.bvid == "BV1IGNORED")
            .expect("ignored row")
            .id;
        engine
            .active_feedback(saved_id, "saved")
            .expect("save feedback");
        engine
            .active_feedback(ignored_id, "ignored")
            .expect("ignore feedback");
        // Repeating the same signal must not duplicate the tag.
        engine
            .active_feedback(saved_id, "saved")
            .expect("repeat feedback");

        let taste = engine.taste_get().expect("taste");
        let likes = taste["likes"].as_array().expect("likes");
        let dislikes = taste["dislikes"].as_array().expect("dislikes");
        assert_eq!(
            likes
                .iter()
                .filter(|item| item.as_str() == Some("Rust"))
                .count(),
            1,
            "liked tag added once"
        );
        assert!(likes.iter().any(|item| item.as_str() == Some("教程")));
        assert!(dislikes
            .iter()
            .any(|item| item.as_str() == Some("标题党")));
        let statuses = engine.active_findings(10).expect("statuses");
        assert_eq!(
            statuses
                .iter()
                .find(|row| row.id == saved_id)
                .map(|row| row.status.as_str()),
            Some("saved")
        );
        cleanup(&path);
    }

    #[test]
    fn chat_storage_drops_image_payloads() {
        let message = serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "画面拼图" },
                { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,AAAA" } }
            ]
        });
        let stored = strip_chat_images(&message).expect("text kept");
        let parts = stored["content"].as_array().expect("parts");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "text");

        let only_image = serde_json::json!({
            "role": "user",
            "content": [{ "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,AAAA" } }]
        });
        assert!(strip_chat_images(&only_image).is_none());
    }

    #[test]
    fn chat_sessions_persist_and_restore() {
        let path = temp_db("chats");
        let engine = FishEngine::open_at(&path).expect("open");
        let work_dir = path.parent().expect("dir").join("chat-work");
        std::fs::create_dir_all(&work_dir).expect("work dir");
        let chat = ChatSession {
            id: "chat-test".to_string(),
            title: "测试对话".to_string(),
            messages: vec![
                serde_json::json!({ "role": "system", "content": "system" }),
                serde_json::json!({ "role": "user", "content": "你好" }),
            ],
            tools: AgentRunState {
                opened: None,
                movie: None,
                work_dir: work_dir.clone(),
                clip_count: 0,
                clips: Vec::new(),
                network_bytes: 0,
                system_prompt: "system".to_string(),
                user_prompt: String::new(),
                total_in: 12,
                total_out: 34,
                rate: None,
                no_candidates: false,
                chat: true,
            },
            work_dir: work_dir.clone(),
            session: "chat-session".to_string(),
            tokens_cached: 0,
            cost_cny: 0.0,
            model_ms: 0,
        };
        {
            let mut agent = engine.agent.lock().expect("agent");
            let mut view = AgentView::begin_chat("test-model");
            view.system_prompt = "system".to_string();
            view.push_step(AgentStepView {
                id: "msg-1".to_string(),
                kind: "user".to_string(),
                title: "你".to_string(),
                state: "ok".to_string(),
                thinking: "你好".to_string(),
                tool: "user".to_string(),
                ..AgentStepView::default()
            });
            *agent = Some(view);
        }
        engine.persist_chat(&chat).expect("persist");
        let list = engine.chat_list().expect("list");
        assert_eq!(list["items"].as_array().expect("items").len(), 1);
        assert_eq!(list["items"][0]["title"], "测试对话");

        *engine.chat.lock().expect("chat") = None;
        *engine.agent.lock().expect("agent") = None;
        engine.select_chat("chat-test").expect("select");
        {
            let guard = engine.chat.lock().expect("chat");
            let restored = guard.as_ref().expect("restored");
            assert_eq!(restored.id, "chat-test");
            assert_eq!(restored.tools.total_in, 12);
            assert_eq!(restored.tools.total_out, 34);
            assert_eq!(restored.messages.len(), 2);
        }
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.agent.expect("agent").state, "idle");
        engine.delete_chat("chat-test").expect("delete chat");
        let list = engine.chat_list().expect("list after delete");
        assert!(list["items"].as_array().expect("items").is_empty());
        assert!(!work_dir.exists(), "deleted chat work dir removed");
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn migration_adds_evidence_columns_to_an_old_database() {
        let path = temp_db("migrate");
        {
            // The schema this app shipped before phase 1: no evidence columns.
            let db = Connection::open(&path).expect("old db");
            db.execute_batch(
                "CREATE TABLE videos (bvid TEXT PRIMARY KEY, cid INTEGER NOT NULL DEFAULT 0, \
                 title TEXT NOT NULL DEFAULT '', up_mid INTEGER NOT NULL DEFAULT 0, \
                 up_name TEXT NOT NULL DEFAULT '', duration_s INTEGER NOT NULL DEFAULT 0, \
                 view_count INTEGER NOT NULL DEFAULT 0, pub_ts INTEGER NOT NULL DEFAULT 0, \
                 cover TEXT NOT NULL DEFAULT '', tname TEXT NOT NULL DEFAULT '', \
                 first_seen INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL DEFAULT 0); \
                 CREATE TABLE verdicts (id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 bvid TEXT NOT NULL, at INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '', \
                 prompt_hash TEXT NOT NULL DEFAULT '', score REAL NOT NULL DEFAULT 0, \
                 verdict TEXT NOT NULL DEFAULT '也许', one_line TEXT NOT NULL DEFAULT '', \
                 reasons_json TEXT NOT NULL DEFAULT '[]', tags_json TEXT NOT NULL DEFAULT '[]', \
                 quote TEXT NOT NULL DEFAULT '', tokens_in INTEGER NOT NULL DEFAULT 0, \
                 tokens_out INTEGER NOT NULL DEFAULT 0, elapsed_ms INTEGER NOT NULL DEFAULT 0, \
                 error TEXT); \
                 CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL); \
                 INSERT INTO kv (k, v) VALUES ('schema_version', '1'); \
                 INSERT INTO videos (bvid, title) VALUES ('BVOLD', '旧行'); \
                 INSERT INTO verdicts (bvid, at, score, verdict, one_line) \
                 VALUES ('BVOLD', 1700000000, 7, '看', '改动前的结论');",
            )
            .expect("old schema");
        }
        let engine = FishEngine::open_at(&path).expect("migrated open");
        {
            let db = engine.lock_db().expect("db");
            let mut statement = db.prepare("PRAGMA table_info(verdicts)").expect("pragma");
            let columns: Vec<String> = statement
                .query_map([], |row| row.get::<_, String>(1))
                .expect("columns")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("rows");
            for added in [
                "channels",
                "coverage",
                "coverage_note",
                "cost_ms",
                "cost_bytes",
                "cost_tokens",
                "steps_json",
            ] {
                assert!(
                    columns.iter().any(|column| column == added),
                    "missing {added}"
                );
            }
            let (channels, coverage, steps): (String, f64, String) = db
                .query_row(
                    "SELECT channels, coverage, steps_json FROM verdicts WHERE bvid = 'BVOLD'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("old row keeps defaults");
            assert_eq!(channels, "");
            assert_eq!(coverage, 0.0);
            assert_eq!(steps, "[]");
            let version: String = db
                .query_row("SELECT v FROM kv WHERE k = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .expect("version");
            assert_eq!(version, SCHEMA_VERSION);
        }
        let verdicts = engine.verdicts(5).expect("verdicts");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].one_line, "改动前的结论");
        assert!(verdicts[0].evidence.steps.is_empty());
        assert_eq!(verdicts[0].evidence.line(), "");
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn snapshot_starts_empty_and_reports_needs_key_without_one() {
        let path = temp_db("snapshot");
        let engine = FishEngine::open_at(&path).expect("open");
        let snapshot = engine.snapshot();
        if settings::load().deepseek_key.trim().is_empty() {
            assert_eq!(snapshot.state, FishState::NeedsKey);
        } else {
            assert_eq!(snapshot.state, FishState::Idle);
        }
        assert_eq!(snapshot.queued, 0);
        assert_eq!(snapshot.done, 0);
        assert_eq!(snapshot.errors, 0);
        assert!(snapshot.current.is_none());
        assert!(snapshot.last.is_none());
        drop(engine);
        cleanup(&path);
    }

    // -- prompt ------------------------------------------------------------

    #[test]
    fn prompt_orders_the_sections_and_puts_the_instruction_last() {
        let mut materials = materials_fixture();
        materials.transcript = "完整字幕正文。".to_string();
        materials.transcript_source = "official".to_string();
        let (system, user) = build_prompt(&materials, TEST_INSTRUCTION);
        assert!(system.contains("鲸鱼"));
        assert!(system.contains("JSON"));

        let order = [
            "## 视频元数据",
            "## AI 摘要",
            "## AI 提纲",
            "## AI 字幕",
            "## 鱼主人的指令",
        ];
        let mut cursor = 0;
        for section in order {
            let position = user
                .find(section)
                .unwrap_or_else(|| panic!("missing section {section}"));
            assert!(position >= cursor, "{section} is out of order");
            cursor = position;
        }
        assert!(
            user.find(TEST_INSTRUCTION).expect("instruction in prompt")
                > user.find("## AI 字幕").expect("transcript section"),
            "the instruction must come after the material"
        );
        assert!(user.find("## 输出").expect("output section") > cursor);
        assert!(user.contains("Rust 所有权为什么这么难"));
        assert!(user.contains("测试UP"));
    }

    #[test]
    fn prompt_uses_comments_and_danmaku_when_there_is_no_transcript() {
        let mut materials = materials_fixture();
        materials.comments = vec![StoredComment {
            like: 1_234,
            text: "讲得真清楚".to_string(),
        }];
        materials.danmaku = vec![Peak {
            minute: 12,
            count: 340,
            sample: "这里会考".to_string(),
        }];
        let (_, user) = build_prompt(&materials, TEST_INSTRUCTION);
        assert!(!user.contains("## AI 字幕"));
        assert!(user.contains("## 热门评论（按点赞）"));
        assert!(user.contains("## 弹幕峰值"));
        assert!(user.contains("[赞 1234] 讲得真清楚"));
        assert!(user.contains("12:00–12:59 共 340 条：这里会考"));
        assert!(
            user.find("## 弹幕峰值").expect("danmaku")
                < user.find("## 鱼主人的指令").expect("instruction")
        );
    }

    #[test]
    fn comments_are_part_of_the_prompt_even_with_a_transcript() {
        let mut materials = materials_fixture();
        materials.transcript = "第一句讲的是所有权，第二句讲的是借用。".to_string();
        assert!(
            !materials.transcript.is_empty(),
            "the prompt has a transcript"
        );
        materials.comments = vec![
            StoredComment {
                like: 9_876,
                text: "这段演示我反复看了三遍".to_string(),
            },
            StoredComment {
                like: 12,
                text: "  ".to_string(),
            },
        ];
        let (_, user) = build_prompt(&materials, TEST_INSTRUCTION);
        assert!(user.contains("## AI 字幕"), "transcript section stays");
        assert!(
            user.contains("## 热门评论（按点赞）"),
            "comments are always included"
        );
        assert!(user.contains("[赞 9876] 这段演示我反复看了三遍"));
        // The "no transcript" note only belongs to the fallback path.
        assert!(!user.contains("没有 AI 字幕"));
        assert!(
            user.find("## AI 字幕").expect("transcript")
                < user.find("## 热门评论（按点赞）").expect("comments"),
            "comments follow the transcript"
        );
        assert!(
            user.find("## 热门评论（按点赞）").expect("comments")
                < user.find("## 鱼主人的指令").expect("instruction"),
            "the instruction stays last"
        );
    }

    #[test]
    fn long_transcripts_keep_the_front_the_tail_and_a_marker() {
        let mut text = "A".repeat(PROMPT_HEAD_CHARS);
        text.push_str(&"B".repeat(5_000));
        text.push_str("结尾标记");
        let clipped = clip_transcript(&text);
        assert!(clipped.starts_with(&"A".repeat(64)));
        assert!(clipped.contains('…'));
        assert!(clipped.ends_with("结尾标记"));
        assert!(clipped.chars().count() <= PROMPT_HEAD_CHARS + PROMPT_TAIL_CHARS + 8);
        assert_eq!(clip_transcript("短字幕"), "短字幕");

        let mut materials = materials_fixture();
        materials.transcript = text;
        let (_, user) = build_prompt(&materials, TEST_INSTRUCTION);
        assert!(user.contains('…'));
        assert!(user.contains("结尾标记"));
    }

    #[test]
    fn deepseek_flash_cost_uses_cache_and_peak_prices() {
        assert!(
            (deepseek_cost_cny(1_000_000, 1_000_000, 1_000_000, false) - 5.02).abs() < 1e-9
        );
        assert!(
            (deepseek_cost_cny(1_000_000, 1_000_000, 1_000_000, true) - 10.04).abs() < 1e-9
        );
        assert!((deepseek_cost_cny(0, 2_000_000, 500_000, false) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn deepseek_peak_window_uses_beijing_weekdays() {
        let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
        assert!(deepseek_is_peak(at(1_796_176_800))); // Wed 10:00 Beijing
        assert!(!deepseek_is_peak(at(1_796_187_600))); // Wed 13:00 lunch
        assert!(deepseek_is_peak(at(1_796_191_200))); // Wed 14:00
        assert!(!deepseek_is_peak(at(1_796_205_600))); // Wed 18:00
        assert!(!deepseek_is_peak(at(1_796_436_000))); // Sat 10:00
    }

    // -- verdict parsing ---------------------------------------------------

    #[test]
    fn verdict_parses_plain_fenced_and_prose_wrapped_json() {
        let plain = r##"{"score": 8.5, "verdict": "看", "one_line": "值得看", "reasons": ["干货多", ""], "tags": ["#Rust", "教程", ""], "quote": "所有权"}"##;
        let parsed = parse_verdict(plain);
        assert_eq!(parsed.score, 8.5);
        assert_eq!(parsed.verdict, "看");
        assert_eq!(parsed.one_line, "值得看");
        assert_eq!(parsed.reasons, vec!["干货多"]);
        assert_eq!(parsed.tags, vec!["Rust", "教程"]);
        assert_eq!(parsed.quote, "所有权");

        let fenced = format!("```json\n{plain}\n```");
        assert_eq!(parse_verdict(&fenced).verdict, "看");

        let prose = format!("我看完了，结论如下：\n{plain}\n以上。");
        assert_eq!(parse_verdict(&prose).score, 8.5);

        let bare_fence = format!("```\n{plain}\n```");
        assert_eq!(parse_verdict(&bare_fence).verdict, "看");
    }

    #[test]
    fn verdict_falls_back_to_maybe_on_garbage() {
        for raw in ["这个视频不错", "", "{oops}", "[1, 2, 3]"] {
            let parsed = parse_verdict(raw);
            assert_eq!(parsed.verdict, "也许", "raw={raw:?}");
            assert_eq!(parsed.score, 0.0);
            assert!(!parsed.one_line.is_empty());
        }
        let unknown = r#"{"score": 6, "verdict": "推荐"}"#;
        assert_eq!(parse_verdict(unknown).verdict, "也许");
    }

    #[test]
    fn verdict_score_is_clamped_and_tolerates_strings() {
        assert_eq!(parse_verdict(r#"{"score": 15}"#).score, 10.0);
        assert_eq!(parse_verdict(r#"{"score": -3}"#).score, 0.0);
        assert_eq!(parse_verdict(r#"{"score": "7.5"}"#).score, 7.5);
        assert_eq!(parse_verdict(r#"{"score": null}"#).score, 0.0);
        assert_eq!(parse_verdict(r#"{"verdict": "不看"}"#).score, 0.0);
        assert_eq!(parse_verdict(r#"{"verdict": "不看"}"#).verdict, "不看");
    }

    // -- queue -------------------------------------------------------------

    fn queue_state(engine: &FishEngine, bvid: &str) -> Option<String> {
        let db = engine.lock_db().expect("db");
        db.query_row(
            "SELECT state FROM queue WHERE bvid = ?1",
            params![bvid],
            |row| row.get(0),
        )
        .optional()
        .expect("queue state")
    }

    fn queue_attempts(engine: &FishEngine, bvid: &str) -> i64 {
        let db = engine.lock_db().expect("db");
        db.query_row(
            "SELECT attempts FROM queue WHERE bvid = ?1",
            params![bvid],
            |row| row.get(0),
        )
        .expect("attempts")
    }

    /// Insert a video row plus a successful verdict at `at`, bypassing the
    /// network, so the dedupe window can be tested directly.
    fn insert_verdict(engine: &FishEngine, bvid: &str, at: i64) {
        let db = engine.lock_db().expect("db");
        db.execute(
            "INSERT OR IGNORE INTO videos (bvid, title, first_seen, last_seen) VALUES (?1, ?1, ?2, ?2)",
            params![bvid, at],
        )
        .expect("video row");
        db.execute(
            "INSERT INTO verdicts (bvid, at, model, prompt_hash, score, verdict, one_line) \
             VALUES (?1, ?2, 'deepseek-chat', 'hash', 8, '看', '看过')",
            params![bvid, at],
        )
        .expect("verdict row");
    }

    #[test]
    fn enqueue_dedupes_within_seven_days_and_prioritises_feed_order() {
        let path = temp_db("queue");
        let engine = FishEngine::open_at(&path).expect("open");

        engine.enqueue(&[
            feed("BV1", "一"),
            feed("BV2", "二"),
            feed("BV3", "三"),
            feed("", "空"),
        ]);
        assert_eq!(engine.snapshot().queued, 3, "empty bvid dropped");

        // Feed order: the first card pops first.
        assert_eq!(engine.pop_next().expect("first").bvid, "BV1");
        assert_eq!(engine.pop_next().expect("second").bvid, "BV2");
        assert_eq!(queue_state(&engine, "BV1").as_deref(), Some("running"));

        // Dedupe: fresh verdict hides the video, stale one re-queues it.
        let at = now();
        insert_verdict(&engine, "BV9", at - 3_600);
        insert_verdict(&engine, "BV8", at - 8 * 86_400);
        engine.enqueue(&[feed("BV9", "九"), feed("BV8", "八")]);
        assert_eq!(queue_state(&engine, "BV9"), None, "fresh verdict deduped");
        assert_eq!(queue_state(&engine, "BV8").as_deref(), Some("pending"));

        // Re-enqueueing a pending row keeps one row and never resets attempts.
        engine.enqueue(&[feed("BV8", "八")]);
        let db = engine.lock_db().expect("db");
        let rows: i64 = db
            .query_row("SELECT COUNT(*) FROM queue WHERE bvid = 'BV8'", [], |row| {
                row.get(0)
            })
            .expect("rows");
        assert_eq!(rows, 1);
        drop(db);

        // A failed attempt increments attempts and parks the row in `error`.
        let job = Job {
            bvid: "BV8".to_string(),
            title: "八".to_string(),
            attempts: 0,
        };
        engine
            .store_error(&job, &anyhow!("mock failure"), Duration::from_millis(5))
            .expect("store error");
        assert_eq!(queue_state(&engine, "BV8").as_deref(), Some("error"));
        assert_eq!(queue_attempts(&engine, "BV8"), 1);
        engine
            .store_error(
                &job,
                &anyhow!("mock failure again"),
                Duration::from_millis(5),
            )
            .expect("store error");
        assert_eq!(queue_attempts(&engine, "BV8"), 2);
        assert_eq!(engine.snapshot().errors, 1);
        {
            let db = engine.lock_db().expect("db");
            let failed: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM verdicts WHERE bvid = 'BV8' AND error IS NOT NULL",
                    [],
                    |row| row.get(0),
                )
                .expect("failed rows");
            assert_eq!(failed, 2, "both failed attempts are recorded");
        }
        assert_eq!(
            engine.verdicts(10).expect("verdicts").len(),
            2,
            "the API only shows successful verdicts (BV8 stale + BV9 fresh)"
        );
        // `stats(days)` windows by `at`: BV9 is one hour old, BV8 is eight days.
        assert_eq!(engine.stats(0).expect("stats all").watched, 2);
        assert_eq!(engine.stats(3).expect("stats 3d").watched, 1);

        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn watched_ledger_marks_and_checks_a_video() {
        let path = temp_db("watched");
        let engine = FishEngine::open_at(&path).expect("open watched db");
        assert!(!engine.is_watched("BV1WATCH").expect("check"));
        engine
            .mark_watched("BV1WATCH", "manual")
            .expect("mark watched");
        assert!(engine.is_watched("BV1WATCH").expect("check again"));
        cleanup(&path);
    }

    #[test]
    fn enqueue_one_marks_the_row_as_queued() {
        let path = temp_db("enqueue-one");
        let engine = FishEngine::open_at(&path).expect("open");
        let item = feed("BV1ONE", "auto filler");
        assert!(!engine.is_queued("BV1ONE").expect("check"));
        assert!(engine.enqueue_one(&item).expect("enqueue"));
        assert!(engine.is_queued("BV1ONE").expect("check queued"));
        assert!(!engine.is_watched("BV1ONE").expect("check watched"));
        cleanup(&path);
    }

    #[test]
    fn newest_verdict_replaces_the_feed_row_and_history_is_kept() {
        let path = temp_db("supersede");
        let engine = FishEngine::open_at(&path).expect("open");
        let at = now();
        insert_verdict(&engine, "BV1SAME", at - 600);
        {
            // An upgraded run for the same video writes a second row.
            let db = engine.lock_db().expect("db");
            db.execute(
                "INSERT INTO verdicts (bvid, at, model, prompt_hash, score, verdict, one_line, \
                 channels, coverage, steps_json) \
                 VALUES ('BV1SAME', ?1, 'deepseek-flash', 'h2', 9, '看', '升级后的结论', \
                 'meta,subtitle,asr', 0.9, '[]')",
                params![at],
            )
            .expect("second verdict");
        }
        let feed = engine.verdicts(10).expect("verdicts");
        assert_eq!(feed.len(), 1, "the feed shows one row per video");
        assert_eq!(feed[0].one_line, "升级后的结论", "the newest row wins");
        assert_eq!(feed[0].evidence.coverage, 0.9);
        let stats = engine.stats(0).expect("stats");
        assert_eq!(
            stats.watched, 1,
            "stats count the video once, not the history"
        );
        let rows: i64 = {
            let db = engine.lock_db().expect("db");
            db.query_row(
                "SELECT COUNT(*) FROM verdicts WHERE bvid = 'BV1SAME'",
                [],
                |row| row.get(0),
            )
            .expect("rows")
        };
        assert_eq!(rows, 2, "the old verdict is kept as history");
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn danmaku_peaks_keep_the_busiest_minutes() {
        let mut items: Vec<crate::danmaku::Danmaku> = Vec::new();
        let mut push = |progress_ms: u32, text: &str| {
            items.push(crate::danmaku::Danmaku {
                progress_ms,
                text: text.to_string(),
                ..crate::danmaku::Danmaku::default()
            });
        };
        push(60_000, "一分钟的第一条");
        push(61_000, "一分钟的第二条");
        push(120_000, "两分钟的一条");
        push(180_000, "三分钟一");
        push(180_500, "三分钟二");
        push(181_000, "三分钟三");
        push(182_000, "三分钟四");
        push(183_000, ""); // empty text is ignored
        let peaks = danmaku_peaks(&items);
        assert_eq!(peaks.len(), 3);
        assert_eq!(peaks[0].minute, 3);
        assert_eq!(peaks[0].count, 4);
        assert_eq!(peaks[0].sample, "三分钟一");
        assert_eq!(peaks[1].minute, 1);
        assert_eq!(peaks[1].count, 2);
        assert_eq!(peaks[2].minute, 2);
        assert_eq!(danmaku_peaks(&[]), Vec::new());
    }

    #[test]
    fn presets_are_unique_and_fit_the_instruction_field() {
        let presets = super::presets();
        assert!(presets.len() >= 8, "the picker needs a real choice");
        let mut ids = std::collections::BTreeSet::new();
        for preset in presets {
            assert!(ids.insert(preset.id), "duplicate id {}", preset.id);
            assert!(!preset.name.trim().is_empty(), "{} has no name", preset.id);
            assert!(
                !preset.tagline.trim().is_empty(),
                "{} has no tagline",
                preset.id
            );
            assert!(
                preset.body.chars().count() <= 80,
                "{} body is too long for the instruction field",
                preset.id
            );
        }
    }

    #[test]
    fn active_preset_matches_a_body_exactly() {
        let first = super::presets().first().expect("a default preset");
        assert_eq!(
            super::active_preset(first.body).map(|preset| preset.id),
            Some(first.id)
        );
        // `settings` normalises whitespace at the edges; the match must too.
        assert_eq!(
            super::active_preset(&format!("  {}  ", first.body)).map(|preset| preset.id),
            Some(first.id)
        );
        assert!(super::active_preset("我自己的口味").is_none());
    }

    #[test]
    fn time_helpers_format_minutes_and_dates() {
        assert_eq!(mmss(0), "0:00");
        assert_eq!(mmss(754), "12:34");
        assert_eq!(mmss(3_725), "1:02:05");
        assert_eq!(ymd(0), "未知");
        assert_eq!(ymd(1_700_000_000), "2023-11-14");
        assert_eq!(ymd(86_400), "1970-01-02");
        assert_eq!(clip("一二三四五", 3), "一二三…");
        assert_eq!(clip("一二三", 3), "一二三");
        assert_eq!(score_bucket(8.4), 8);
        assert_eq!(score_bucket(8.6), 9);
        assert_eq!(score_bucket(99.0), 10);
        assert_eq!(score_bucket(f64::NAN), 0);
    }

    /// A verdict at `at`, for the calendar tests (the fields they read).
    fn view_at(bvid: &str, at: i64) -> VerdictView {
        VerdictView {
            bvid: bvid.to_string(),
            title: format!("{bvid} 的标题"),
            at,
            verdict: "看".to_string(),
            one_line: "值得看".to_string(),
            ..VerdictView::default()
        }
    }

    /// Insert one successful verdict with explicit numbers, so a window's
    /// counts can be asserted exactly.
    fn insert_row(
        engine: &FishEngine,
        bvid: &str,
        at: i64,
        verdict: &str,
        score: f64,
        tokens_in: i64,
        tokens_out: i64,
    ) {
        let db = engine.lock_db().expect("db");
        db.execute(
            "INSERT OR IGNORE INTO videos (bvid, title, first_seen, last_seen) VALUES (?1, ?1, ?2, ?2)",
            params![bvid, at],
        )
        .expect("video row");
        db.execute(
            "INSERT INTO verdicts (bvid, at, model, prompt_hash, score, verdict, one_line, \
             tokens_in, tokens_out) VALUES (?1, ?2, 'deepseek-flash', 'hash', ?3, ?4, '一句话', ?5, ?6)",
            params![bvid, at, score, verdict, tokens_in, tokens_out],
        )
        .expect("verdict row");
    }

    /// The calendar the 鱼缸 renders: 今天 / 昨天 / a dated day, grouped in that
    /// order, with the per-card time ladder — all from a fixed clock, so the
    /// test does not depend on the machine's date.
    #[test]
    fn calendar_groups_days_and_labels_cards_in_local_time() {
        // 2023-11-15 06:13:20 at UTC+8 (now is 2023-11-14 22:13:20 UTC).
        let now = 1_700_000_000;
        let offset = 8 * 3_600;
        assert_eq!(day_key(now, offset), days_from_civil(2023, 11, 15));
        assert_eq!(local_hm(now, offset), (6, 13));

        let today_at = now - 3_600; // 05:13:20 local, same day
        let yesterday_at = now - 86_400; // 2023-11-14 06:13:20 local
        let old_at = now - 8 * 86_400; // 2023-11-07 06:13:20 local
        assert_eq!(verdict_time_text(today_at, now, offset), "今天 05:13");
        assert_eq!(verdict_time_text(yesterday_at, now, offset), "昨天");
        assert_eq!(verdict_time_text(old_at, now, offset), "11-07 06:13");
        let last_year = now - 400 * 86_400;
        assert!(
            verdict_time_text(last_year, now, offset).starts_with("2022-10-11 "),
            "a different year keeps the year: {}",
            verdict_time_text(last_year, now, offset)
        );

        // Newest first, as `verdicts()` returns them: 2 today, 1 yesterday,
        // 1 eight days ago.
        let rows = vec![
            view_at("BV1TODAYA", today_at),
            view_at("BV1TODAYB", today_at - 600),
            view_at("BV1YESTER", yesterday_at),
            view_at("BV1WEEKOLD", old_at),
        ];
        let groups = group_by_day(rows, now, offset);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].label, "今天 · 2 条");
        assert_eq!(groups[0].count(), 2);
        assert_eq!(groups[1].label, "昨天 · 1 条");
        assert_eq!(groups[2].label, "11-07 周二 · 1 条");
        assert_eq!(groups[2].rows[0].bvid, "BV1WEEKOLD");
        // `今天 · 2 条` really is both today rows, in feed order.
        assert_eq!(groups[0].rows[0].bvid, "BV1TODAYA");
        assert_eq!(groups[0].rows[1].bvid, "BV1TODAYB");
    }

    /// Crossing local midnight must change what the page says without touching
    /// the data: the same verdict is 今天 at 23:59 and 昨天 after 00:00, which is
    /// why `apply_fish` keys its rebuild on the local day.
    #[test]
    fn the_same_verdict_becomes_yesterday_after_local_midnight() {
        let offset = 8 * 3_600;
        // 2023-11-15 06:13 local.
        let at = 1_700_000_000;
        let rows = vec![view_at("BV1LATE", at)];
        let before = group_by_day(rows.clone(), at + 17 * 3_600, offset);
        assert_eq!(before[0].label, "今天 · 1 条");
        assert_eq!(verdict_time_text(at, at + 17 * 3_600, offset), "今天 06:13");
        // 18 hours later it is 00:13 on the 16th: a new local day.
        let after = group_by_day(rows, at + 18 * 3_600, offset);
        assert_eq!(after[0].label, "昨天 · 1 条");
        assert_eq!(verdict_time_text(at, at + 18 * 3_600, offset), "昨天");
    }

    /// 今日 is a local calendar day, and 7 / 30 days are day windows that
    /// contain it — the header and the history can never disagree.
    #[test]
    fn dashboard_counts_today_separately_from_7_and_30_days() {
        let path = temp_db("dashboard");
        let engine = FishEngine::open_at(&path).expect("open");
        let (now, offset) = local_now();
        let today_start = day_key(now, offset) * 86_400 - offset;
        insert_row(&engine, "BV1A", today_start + 60, "看", 9.0, 1_000, 200);
        insert_row(&engine, "BV1B", today_start + 120, "不看", 3.0, 500, 100);
        insert_row(&engine, "BV1C", today_start + 180, "也许", 6.0, 250, 50);
        insert_row(&engine, "BV1D", today_start - 3_600, "看", 8.0, 0, 0);
        insert_row(&engine, "BV1E", today_start - 3_700, "不看", 2.0, 0, 0);
        // Eight days ago: outside the 7-day window, inside the 30-day one.
        insert_row(&engine, "BV1F", today_start - 8 * 86_400, "看", 7.0, 0, 0);

        let board = engine.dashboard().expect("dashboard");
        assert_eq!(board.today.watched, 3);
        assert_eq!(board.today.recommend, 1);
        assert_eq!(board.today.skip, 1);
        assert_eq!(board.today.maybe, 1);
        assert_eq!(board.today.tokens_in, 1_750);
        assert_eq!(board.today.tokens_out, 350);
        assert_eq!(board.today.tokens(), 2_100);

        assert_eq!(
            board.week.watched, 5,
            "today + yesterday, not the 8-day-old row"
        );
        assert_eq!(board.month.watched, 6);
        assert_eq!(board.month.recommend, 3);
        // The histogram/tags follow the 30-day window.
        assert_eq!(board.score_histogram[9], 1);
        drop(engine);
        cleanup(&path);
    }

    /// 清空推荐流: the queue goes to zero, every verdict row survives, and the
    /// marker is what the 推荐流 filters on.
    #[test]
    fn clear_queue_empties_the_queue_and_keeps_every_verdict() {
        let path = temp_db("clear");
        let engine = FishEngine::open_at(&path).expect("open");
        insert_verdict(&engine, "BV1KEEP1", now());
        insert_verdict(&engine, "BV1KEEP2", now() - 86_400);
        engine.enqueue(&[
            feed("BV1QUEUE1", "排队一"),
            feed("BV1QUEUE2", "排队二"),
            feed("BV1QUEUE3", "排队三"),
        ]);
        assert_eq!(engine.snapshot().queued, 3);
        assert_eq!(engine.cleared_at(), 0, "nothing cleared yet");

        let report = engine.clear_queue().expect("clear");
        assert_eq!(report.cleared, 3);
        assert_eq!(report.verdicts_kept, 2);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.queued, 0, "queue=0 after 清空");
        assert!(engine.cleared_at() > 0, "the marker is written");
        assert_eq!(
            engine.verdicts(10).expect("verdicts").len(),
            2,
            "history is untouched"
        );

        // A second clear is a no-op, not an error.
        let again = engine.clear_queue().expect("clear twice");
        assert_eq!(again.cleared, 0);
        assert_eq!(again.verdicts_kept, 2);
        drop(engine);
        cleanup(&path);
    }

    /// `stop` invalidates the generation (so a finishing worker cannot write),
    /// `pause_now` cancels the current run, and a cancelled `running` row goes
    /// back to `pending` without counting an attempt.
    #[test]
    fn stop_pause_now_and_requeue_are_generation_safe() {
        let path = temp_db("lifecycle");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.enqueue(&[feed("BV1STOP", "准备被停止")]);
        {
            let db = engine.lock_db().expect("db");
            db.execute("UPDATE queue SET state = 'running', attempts = 2", [])
                .expect("mark running");
        }
        assert!(!engine.worker_alive());
        let before = engine.generation.load(Ordering::SeqCst);

        engine.pause();
        assert_eq!(engine.snapshot().state, FishState::Paused);
        assert!(engine.cancel_current.load(Ordering::SeqCst) == false);

        engine.pause_now();
        assert_eq!(engine.snapshot().state, FishState::Paused);
        assert!(engine.cancel_current.load(Ordering::SeqCst));

        engine.stop();
        assert!(engine.generation.load(Ordering::SeqCst) > before);
        assert_eq!(engine.snapshot().state, FishState::Idle);
        assert!(!engine.worker_alive());
        assert!(engine.cancel_current.load(Ordering::SeqCst));

        engine
            .requeue(&Job {
                bvid: "BV1STOP".to_string(),
                title: "准备被停止".to_string(),
                attempts: 2,
            })
            .expect("requeue");
        assert_eq!(queue_state(&engine, "BV1STOP").as_deref(), Some("pending"));
        assert_eq!(queue_attempts(&engine, "BV1STOP"), 2);
        assert_eq!(engine.snapshot().queued, 1);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn step_progress_reaches_the_snapshot_and_the_push_hook() {
        use std::sync::Mutex;
        let path = temp_db("progress");
        let engine = FishEngine::open_at(&path).expect("open");
        let seen: Arc<Mutex<Vec<FishProgressView>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        engine.set_step_hook(Some(Arc::new(move |progress| {
            sink.lock().expect("progress lock").push(progress);
        })));

        let meta = crate::fishwatch::steps::StepId::Meta;
        engine.begin_progress("BV1PROG", "进度测试");
        engine.apply_watch_progress(StepProgress::running(meta, 1, 3, ""));
        engine.apply_watch_progress(StepProgress {
            step: meta,
            index: 1,
            total: 3,
            state: "ok",
            detail: "cid=1 · 3:00".to_string(),
            arguments: "{\"bvid\":\"BV1\"}".to_string(),
            output: "{\"cid\":1}".to_string(),
            ms: 12,
            bytes: 100,
            tokens: 0,
            coverage: 0.5,
            cost_ms: 12,
            cost_bytes: 100,
            cost_tokens: 0,
        });
        engine.finish_progress("done", "完成");

        let snapshot = engine.snapshot();
        let progress = snapshot.progress.expect("progress");
        assert_eq!(progress.bvid, "BV1PROG");
        assert_eq!(progress.state, "done");
        assert_eq!(progress.steps.len(), 1);
        assert_eq!(progress.steps[0].id, "meta");
        assert_eq!(progress.steps[0].state, "ok");
        assert_eq!(progress.steps[0].detail, "cid=1 · 3:00");
        assert_eq!(progress.coverage, 0.5);
        assert_eq!(progress.cost_ms, 12);
        assert_eq!(progress.cost_bytes, 100);
        let events = seen.lock().expect("progress lock");
        assert_eq!(events.len(), 4, "begin + running + finished + finish");
        assert_eq!(
            events.last().map(|event| event.state.as_str()),
            Some("done")
        );
        drop(events);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn queue_errors_are_listed_and_retry_moves_them_back_to_pending() {
        let path = temp_db("errors");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.enqueue(&[feed("BV1ERR", "会失败")]);
        {
            let db = engine.lock_db().expect("db");
            db.execute(
                "UPDATE queue SET state = 'error', attempts = 2, last_error = 'HTTP 500' \
                 WHERE bvid = 'BV1ERR'",
                [],
            )
            .expect("mark error");
        }
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.errors, 1);
        let errors = engine.errors(10).expect("errors");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].bvid, "BV1ERR");
        assert_eq!(errors[0].title, "会失败");
        assert_eq!(errors[0].attempts, 2);
        assert_eq!(errors[0].last_error, "HTTP 500");
        assert_eq!(engine.retry_errors().expect("retry"), 1);
        assert_eq!(engine.snapshot().errors, 0);
        assert_eq!(queue_state(&engine, "BV1ERR").as_deref(), Some("pending"));
        drop(engine);
        cleanup(&path);
    }

    // -- end to end --------------------------------------------------------
    /// A hand-written single-shot HTTP server (no test framework dependency).
    struct MockServer {
        port: u16,
        body: mpsc::Receiver<String>,
    }

    impl MockServer {
        fn start(reply: &str) -> Self {
            Self::start_n(reply, 1)
        }

        fn start_n(reply: &str, requests: usize) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let port = listener.local_addr().expect("addr").port();
            let (tx, rx) = mpsc::channel();
            let reply = reply.to_string();
            std::thread::spawn(move || {
                for _ in 0..requests {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut head: Vec<u8> = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(read) => head.extend_from_slice(&buf[..read]),
                            Err(_) => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    let content_length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body: Vec<u8> = Vec::new();
                    if let Some(split) = text.find("\r\n\r\n") {
                        body.extend_from_slice(&head[split + 4..]);
                    }
                    while body.len() < content_length {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(read) => body.extend_from_slice(&buf[..read]),
                            Err(_) => break,
                        }
                    }
                    let _ = tx.send(String::from_utf8_lossy(&body).to_string());
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            MockServer { port, body: rx }
        }

        fn endpoint(&self) -> String {
            format!("http://127.0.0.1:{}/chat/completions", self.port)
        }

        fn request_body(&self) -> String {
            self.body
                .recv_timeout(Duration::from_secs(5))
                .expect("mock server request body")
        }
    }

    fn mock_reply() -> String {
        let content = r#"{"score": 8, "verdict": "看", "one_line": "值得看", "reasons": ["讲得清楚"], "tags": ["Rust", "教程"], "quote": "所有权"}"#;
        serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "model": "deepseek-chat",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 1234, "completion_tokens": 56, "total_tokens": 1290 }
        })
        .to_string()
    }

    #[test]
    fn mock_run_writes_a_verdict_and_sends_the_instruction() {
        let path = temp_db("e2e");
        let server = MockServer::start(&mock_reply());
        let engine = FishEngine::open_at(&path).expect("open");
        engine.persist.store(false, Ordering::SeqCst);
        if let Ok(mut config) = engine.config.lock() {
            config.key = "sk-test-key".to_string();
            config.model = "deepseek-chat".to_string();
            config.interval_ms = 20;
            config.budget_videos = 10;
        }
        engine.set_instruction(TEST_INSTRUCTION);
        engine.enqueue(&[feed("BV1TEST", "Rust 所有权为什么这么难")]);

        let started = Instant::now();
        engine.start_for_test(
            Signals::Stub,
            EngineConfig {
                key: "sk-test-key".to_string(),
                model: "deepseek-chat".to_string(),
                instruction: TEST_INSTRUCTION.to_string(),
                budget_videos: 10,
                interval_ms: 20,
                autofill: false,
                endpoint: server.endpoint(),
                watch: WatchConfig::default(),
            },
        );
        let deadline = started + Duration::from_secs(20);
        loop {
            let snapshot = engine.snapshot();
            if snapshot.queued == 0 && snapshot.done > 0 && snapshot.state == FishState::Idle {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mock run timed out: {snapshot:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed_ms = started.elapsed().as_millis();
        let verdicts = engine.verdicts(5).expect("verdicts");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].bvid, "BV1TEST");
        assert_eq!(verdicts[0].verdict, "看");
        assert_eq!(verdicts[0].score, 8.0);
        assert_eq!(verdicts[0].tokens_in, 1234);
        assert_eq!(verdicts[0].tokens_out, 56);
        assert_eq!(verdicts[0].tags, vec!["Rust", "教程"]);

        let stats = engine.stats(30).expect("stats");
        assert_eq!(stats.watched, 1);
        assert_eq!(stats.recommend, 1);
        assert_eq!(stats.tokens_in, 1234);
        assert_eq!(stats.tokens_out, 56);
        assert_eq!(stats.score_histogram[8], 1);
        assert_eq!(
            stats.top_tags,
            vec![("Rust".to_string(), 1), ("教程".to_string(), 1)]
        );
        assert_eq!(queue_state(&engine, "BV1TEST").as_deref(), Some("done"));

        let snapshot = engine.snapshot();
        assert_eq!(snapshot.done, 1);
        assert_eq!(snapshot.tokens_in, 1234);
        assert!(snapshot.last.is_some());
        assert!(snapshot.current.is_none());
        assert_eq!(snapshot.state, FishState::Idle);
        let agent = snapshot.agent.expect("agent transcript");
        assert_eq!(agent.bvid, "BV1TEST");
        assert_eq!(agent.state, "done");
        assert_eq!(agent.tokens_in, 1234);
        assert_eq!(agent.reply.as_ref().map(|reply| reply.score), Some(8.0));
        assert!(agent.note.contains("看"));
        let thinking = agent
            .steps
            .iter()
            .find(|row| row.id == "deepseek")
            .expect("thinking row");
        assert_eq!(thinking.kind, "thinking");
        assert_eq!(thinking.state, "ok");
        assert_eq!(thinking.tokens, 1290);

        let body = server.request_body();
        assert!(
            body.contains(TEST_INSTRUCTION),
            "instruction missing: {body}"
        );
        assert!(body.contains("\"response_format\":{\"type\":\"json_object\"}"));
        assert!(body.contains("\"max_tokens\":800"));
        assert!(body.contains("\"thinking\":{\"type\":\"disabled\"}"));
        assert!(body.contains("\"temperature\":0.3"));
        assert!(body.contains("deepseek-chat"));
        assert!(body.contains("AI 字幕"));

        let signals: (String, String, String, i64) = {
            let db = engine.lock_db().expect("db");
            db.query_row(
                "SELECT summary, transcript, transcript_source, transcript_chars \
                 FROM signals WHERE bvid = 'BV1TEST'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("signals row")
        };
        assert_eq!(signals.0, "这是离线测试用的摘要。");
        assert_eq!(signals.2, "official");
        assert!(signals.3 > 0);

        eprintln!(
            "fish mock e2e: per-video {} ms (verdict row + signals written, one DeepSeek call)",
            elapsed_ms
        );
        drop(engine);
        cleanup(&path);
    }

    /// Five videos through the same worker, with the engine's own per-video
    /// timings read back from the debug log (`fish done ... ms=`).
    #[test]
    fn mock_run_reports_per_video_timings() {
        let path = temp_db("timings");
        let server = MockServer::start_n(&mock_reply(), 5);
        let log_path = path.parent().expect("temp dir").join("fish.log");
        std::env::set_var("BILI_DEBUG_LOG", &log_path);
        let engine = FishEngine::open_at(&path).expect("open");
        engine.persist.store(false, Ordering::SeqCst);
        let items: Vec<FeedItem> = (0..5)
            .map(|index| feed(&format!("BV1T{index}"), &format!("第 {index} 个视频")))
            .collect();
        engine.enqueue(&items);
        engine.start_for_test(
            Signals::Stub,
            EngineConfig {
                key: "sk-test-key".to_string(),
                model: "deepseek-chat".to_string(),
                instruction: TEST_INSTRUCTION.to_string(),
                budget_videos: 5,
                interval_ms: 10,
                autofill: false,
                endpoint: server.endpoint(),
                watch: WatchConfig::default(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let snapshot = engine.snapshot();
            if snapshot.done == 5 && snapshot.state == FishState::Idle {
                break;
            }
            assert!(Instant::now() < deadline, "timed out: {snapshot:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        let text = std::fs::read_to_string(&log_path).expect("debug log");
        // `BILI_DEBUG_LOG` is process-global and read per call, so a worker
        // thread from an earlier fish test can still append its own
        // `fish done` line to this file; only this run's five videos count.
        let bvids: Vec<String> = (0..5).map(|index| format!("BV1T{index}")).collect();
        let timings: Vec<u128> = text
            .lines()
            .filter(|line| line.contains("fish done"))
            .filter(|line| {
                bvids
                    .iter()
                    .any(|bvid| line.contains(&format!("bvid={bvid} ")))
            })
            .filter_map(|line| {
                line.split("ms=")
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse::<u128>()
                    .ok()
            })
            .collect();
        assert_eq!(timings.len(), 5, "one timing per video: {timings:?}");
        let total: u128 = timings.iter().sum();
        eprintln!(
            "fish mock per-video ms: {timings:?} (mean {} ms over 5 videos, interval 10 ms, \
             local mock server, no Bilibili traffic)",
            total / timings.len().max(1) as u128
        );
        std::env::remove_var("BILI_DEBUG_LOG");
        drop(engine);
        cleanup(&path);
    }

    /// Errors from DeepSeek are recorded as failed attempts, not verdicts.
    #[test]
    fn mock_run_records_http_errors_as_attempts() {
        let path = temp_db("e2e-error");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // Drain the whole request before answering: closing with unread
                // bytes makes Windows send an RST, and the client then reports
                // "connection reset" instead of the 401 this test is about.
                let mut head: Vec<u8> = Vec::new();
                let mut buf = [0u8; 2048];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(read) => head.extend_from_slice(&buf[..read]),
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let body_len = text
                    .split("\r\n")
                    .find_map(|line| {
                        let line = line.to_ascii_lowercase();
                        line.strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let mut read_body = text
                    .find("\r\n\r\n")
                    .map(|split| head.len() - (split + 4))
                    .unwrap_or(0);
                while read_body < body_len {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(read) => read_body += read,
                        Err(_) => break,
                    }
                }
                let body = "{\"error\":{\"message\":\"bad key\"}}";
                let response = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        let engine = FishEngine::open_at(&path).expect("open");
        engine.persist.store(false, Ordering::SeqCst);
        engine.enqueue(&[feed("BV1FAIL", "会失败")]);
        engine.start_for_test(
            Signals::Stub,
            EngineConfig {
                key: "sk-test-key".to_string(),
                model: "deepseek-chat".to_string(),
                instruction: TEST_INSTRUCTION.to_string(),
                budget_videos: 1,
                interval_ms: 10,
                autofill: false,
                endpoint: format!("http://127.0.0.1:{port}/chat/completions"),
                watch: WatchConfig::default(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if queue_state(&engine, "BV1FAIL").as_deref() == Some("error") {
                break;
            }
            assert!(Instant::now() < deadline, "error run timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(queue_attempts(&engine, "BV1FAIL"), 1);
        assert_eq!(engine.snapshot().errors, 1);
        assert!(engine.verdicts(5).expect("verdicts").is_empty());
        let agent = engine.snapshot().agent.expect("agent transcript");
        assert_eq!(agent.state, "error");
        assert!(agent.reply.is_none());
        assert!(agent.note.contains("401"), "agent note: {}", agent.note);
        let thinking = agent
            .steps
            .iter()
            .find(|row| row.id == "deepseek")
            .expect("thinking row");
        assert_eq!(thinking.state, "failed");
        let db = engine.lock_db().expect("db");
        let last_error: String = db
            .query_row(
                "SELECT last_error FROM queue WHERE bvid = 'BV1FAIL'",
                [],
                |row| row.get(0),
            )
            .expect("last_error");
        assert!(last_error.contains("401"), "unexpected error: {last_error}");
        drop(db);
        drop(engine);
        cleanup(&path);
    }

    // -- live smoke --------------------------------------------------------

    /// Real APIs, off by default: set `DEEPSEEK_API_KEY` and `BILI_FISH_LIVE=1`
    /// (optionally `BILI_FISH_BVID`) and run
    /// `cargo test --release -- --ignored live_smoke --nocapture`.
    // -- live smoke --------------------------------------------------------

    /// One real tier run through the whole engine (watch plan → DeepSeek →
    /// `fish.db`), with the evidence row read back.
    ///
    /// `BILI_FISH_BVID`, `BILI_FISH_TIER` (0–4), `BILI_FISH_ASR=1`,
    /// `BILI_FISH_FRAMES=1`; the key comes from `DEEPSEEK_API_KEY` or
    /// `settings.json` (read only, never written).
    #[test]
    #[ignore = "hits Bilibili + DeepSeek; needs a login token and a key"]
    fn live_watch_tier() {
        let Ok(bvid) = std::env::var("BILI_FISH_BVID") else {
            eprintln!("BILI_FISH_BVID absent: skipped");
            return;
        };
        let key = std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
            .unwrap_or_else(|| settings::load().deepseek_key);
        assert!(!key.trim().is_empty(), "no DeepSeek key");
        let tier = std::env::var("BILI_FISH_TIER")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(1);
        let prefs = settings::load();
        let mut watch = watch_config_from_settings(&prefs, &key, "deepseek-v4.1-flash", OPENCODE_GO_URL);
        watch.online = true;
        watch.selection = StepSelection::for_tier(tier);
        watch.asr.enabled = std::env::var("BILI_FISH_ASR").as_deref() == Ok("1");
        if std::env::var("BILI_FISH_FRAMES").as_deref() == Ok("1") {
            watch.selection.frames = true;
        }
        watch.model_dir = crate::paths::root().join("models/whisper");
        watch.audio_dir = crate::paths::root().join("cache/fishaudio");
        let selected = watch
            .selection
            .ids()
            .iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>();
        eprintln!(
            "tier={tier} selected={selected:?} asr_enabled={} frames={} bvid={bvid}",
            watch.asr.enabled, watch.selection.frames
        );

        let path = if std::env::var("BILI_FISH_DB").as_deref() == Ok("real") {
            crate::paths::root().join(DB_FILE)
        } else {
            temp_db("live-tier")
        };
        let real_db = std::env::var("BILI_FISH_DB").as_deref() == Ok("real");
        let engine = if real_db {
            FishEngine::open().expect("open real fish.db")
        } else {
            FishEngine::open_at(&path).expect("open")
        };
        engine.persist.store(false, Ordering::SeqCst);
        let session = runtime()
            .block_on(async {
                match crate::bilibili::load_token() {
                    Some(token) => crate::bilibili::Session::from_token(&token).await,
                    None => crate::bilibili::Session::new().await,
                }
            })
            .expect("bilibili session");
        if std::env::var("BILI_FISH_FORCE").as_deref() == Ok("1") {
            // QA seeding against the real `fish.db`: park other pending rows so
            // this one video is the job, not whatever the feed queued earlier.
            if let Ok(db) = engine.lock_db() {
                let _ = db.execute("DELETE FROM queue WHERE state = 'pending'", []);
            }
            engine.enqueue_forced(&[feed(&bvid, "live tier")]);
        } else {
            engine.enqueue(&[feed(&bvid, "live tier")]);
        }
        engine.start_for_test(
            Signals::Live(Arc::new(session)),
            EngineConfig {
                key: key.clone(),
                model: "deepseek-v4.1-flash".to_string(),
                instruction: settings::default_fish_instruction(),
                budget_videos: 1,
                interval_ms: 500,
                autofill: false,
                endpoint: OPENCODE_GO_URL.to_string(),
                watch,
            },
        );
        let started = Instant::now();
        let deadline = started + Duration::from_secs(2_400);
        while engine.snapshot().queued > 0 {
            assert!(Instant::now() < deadline, "live tier run timed out");
            std::thread::sleep(Duration::from_millis(500));
        }
        let verdicts = engine.verdicts(5).expect("verdicts");
        eprintln!("elapsed_ms={}", started.elapsed().as_millis());
        assert!(!verdicts.is_empty(), "live run produced no verdict");
        let verdict = &verdicts[0];
        eprintln!(
            "verdict={} score={:.1} one_line={} tokens={}+{} evidence={}",
            verdict.verdict,
            verdict.score,
            verdict.one_line,
            verdict.tokens_in,
            verdict.tokens_out,
            verdict.evidence.line()
        );
        eprintln!("evidence detail:\n{}", verdict.evidence.detail());
        let (channels, coverage, cost_ms, cost_bytes, cost_tokens, steps_json): (
            String,
            f64,
            i64,
            i64,
            i64,
            String,
        ) = {
            let db = engine.lock_db().expect("db");
            db.query_row(
                "SELECT channels, coverage, cost_ms, cost_bytes, cost_tokens, steps_json \
                 FROM verdicts WHERE bvid = ?1 AND error IS NULL ORDER BY at DESC LIMIT 1",
                params![bvid],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("evidence columns")
        };
        eprintln!(
            "db channels={channels} coverage={coverage:.2} cost_ms={cost_ms} cost_bytes={cost_bytes} cost_tokens={cost_tokens} steps_len={}",
            steps_json.len()
        );
        assert!(!channels.is_empty());
        assert!(cost_ms >= 0);
        assert!(!steps_json.is_empty());
        drop(engine);
        if !real_db {
            cleanup(&path);
        }
    }

    #[test]
    #[ignore = "hits DeepSeek and Bilibili; needs DEEPSEEK_API_KEY and BILI_FISH_LIVE=1"]
    fn live_smoke() {
        let Ok(key) = std::env::var("DEEPSEEK_API_KEY") else {
            eprintln!("DEEPSEEK_API_KEY absent: skipped");
            return;
        };
        if std::env::var("BILI_FISH_LIVE").unwrap_or_default() != "1" {
            eprintln!("BILI_FISH_LIVE != 1: skipped");
            return;
        }
        let bvid = std::env::var("BILI_FISH_BVID").unwrap_or_else(|_| "BV1GJ411x7h7".to_string());
        let path = temp_db("live");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.persist.store(false, Ordering::SeqCst);
        let session = runtime()
            .block_on(async {
                match crate::bilibili::load_token() {
                    Some(token) => crate::bilibili::Session::from_token(&token).await,
                    None => crate::bilibili::Session::new().await,
                }
            })
            .expect("bilibili session");
        engine.enqueue(&[feed(&bvid, "live smoke")]);
        engine.start_for_test(
            Signals::Live(Arc::new(session)),
            EngineConfig {
                key,
                model: "deepseek-chat".to_string(),
                instruction: settings::default_fish_instruction(),
                budget_videos: 1,
                interval_ms: 1_500,
                autofill: false,
                endpoint: OPENCODE_GO_URL.to_string(),
                watch: WatchConfig::default(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(180);
        while engine.snapshot().queued > 0 {
            assert!(Instant::now() < deadline, "live run timed out");
            std::thread::sleep(Duration::from_millis(500));
        }
        let verdicts = engine.verdicts(5).expect("verdicts");
        eprintln!(
            "live verdicts={} snapshot={:?}",
            verdicts.len(),
            engine.snapshot()
        );
        assert!(!verdicts.is_empty(), "live run produced no verdict");
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn debug_gate_waits_for_one_permit() {
        let path = temp_db("debug-gate");
        let engine = FishEngine::open_at(&path).expect("open");
        engine.persist.store(false, Ordering::SeqCst);
        engine.set_agent_debug(true);
        let generation = engine.generation.load(Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        let worker = engine.clone();
        std::thread::spawn(move || {
            let _ = tx.send(worker.wait_for_agent_step(generation));
        });
        std::thread::sleep(Duration::from_millis(150));
        let waiting = engine.snapshot();
        assert!(waiting.agent_debug);
        assert!(waiting.agent_waiting, "worker should park at the gate");
        assert!(engine.approve_agent_step());
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(true));
        assert!(!engine.snapshot().agent_waiting);
        engine.set_agent_debug(false);
        drop(engine);
        cleanup(&path);
    }

    #[test]
    fn truncated_rate_arguments_are_repaired() {        let raw = r#"{"score":8,"verdict":"看","one_line":"值得看","reasons":["讲得清楚","有实测"#;
        let value = parse_tool_arguments(raw).expect("repaired json");
        assert_eq!(value.get("score").and_then(|v| v.as_u64()), Some(8));
        assert_eq!(value.get("verdict").and_then(|v| v.as_str()), Some("看"));
        assert_eq!(
            value
                .get("reasons")
                .and_then(|v| v.as_array())
                .map(|rows| rows.len()),
            Some(2)
        );
    }

    #[test]
    fn truncated_quote_is_closed() {
        let raw = r#"{"score":7,"verdict":"看","one_line":"不错","quote":"这里讲得很好"#;
        let value = parse_tool_arguments(raw).expect("repaired json");
        assert_eq!(
            value.get("quote").and_then(|v| v.as_str()),
            Some("这里讲得很好")
        );
    }

}
