//! 画报: turn one video into a readable article.
//!
//! A poster is a small folder under `O11A1_HOME/cyber_lake/posters/<id>`:
//! `poster.json` carries ordered text / clip / image blocks, while clips and
//! frames live beside it. Text blocks summarise the slow parts; clip blocks
//! are short, playable moments; image blocks are single striking frames.
//! The Agent supplies the structure, this module downloads the media and
//! writes the manifest, and the renderer displays each poster as its own page.

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::bilibili::Session;
use crate::fish::runtime;
use crate::fishwatch::proc;

const POSTER_FILE: &str = "poster.json";
const MAX_BLOCKS: usize = 12;
const MAX_CLIPS: usize = 5;
const MAX_IMAGES: usize = 6;
const MAX_CLIP_S: f64 = 20.0;
const MIN_CLIP_S: f64 = 1.0;

/// The owner does not care which second of the source says something. These
/// patterns are a hard backstop even if the model ignores the prompt: clock
/// stamps and "第 X 分钟 / X 分 Y 秒" never reach the visible poster.
static MOMENT_CLOCK: OnceLock<Regex> = OnceLock::new();
static MOMENT_CHINESE: OnceLock<Regex> = OnceLock::new();
static EMPTY_BRACKETS: OnceLock<Regex> = OnceLock::new();

fn strip_moment_refs(text: &str) -> String {
    let clock = MOMENT_CLOCK.get_or_init(|| {
        Regex::new(r"(?i)(?:[0-9]{1,2}:)?[0-9]{1,2}:[0-9]{2}(?:[.,][0-9]+)?")
            .expect("clock regex")
    });
    let chinese = MOMENT_CHINESE.get_or_init(|| {
        Regex::new(
            r"(?:第\s*[0-9一二三四五六七八九十百零两]+\s*(?:分钟|分|秒)|[0-9]+\s*分\s*[0-9]+\s*秒|[0-9]+\s*分钟(?:处|左右|附近|的时候|时))",
        )
        .expect("moment regex")
    });
    let brackets = EMPTY_BRACKETS
        .get_or_init(|| Regex::new(r"【\s*】|\[\s*\]|（\s*）|\(\s*\)").expect("brackets regex"));
    let text = clock.replace_all(text, "");
    let text = chinese.replace_all(&text, "");
    let text = brackets.replace_all(&text, "");
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        line = line
            .trim_matches(|c: char| " \t，。；：、,.!?;:—-".contains(c))
            .to_string();
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines.join("\n")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PosterBlockDraft {
    Text {
        #[serde(default)]
        title: String,
        text: String,
    },
    Clip {
        start_s: f64,
        end_s: f64,
        #[serde(default)]
        title: String,
        #[serde(default)]
        text: String,
    },
    Image {
        at_s: f64,
        #[serde(default)]
        title: String,
        #[serde(default)]
        caption: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PosterAction {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub items: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PosterDraft {
    #[serde(default)]
    pub bvid: String,
    #[serde(default)]
    pub cid: Option<u64>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_cover_s")]
    pub cover_s: f64,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Primary content type: knowledge / recipe / game / story / lifestyle /
    /// performance / news / other. Drives the UI sections and the extractor.
    #[serde(default)]
    pub content_type: String,
    /// One sentence that tells the reader what this poster gives them.
    #[serde(default)]
    pub value_note: String,
    /// The narrator's one-sentence verdict / feeling after watching. First
    /// person, with a point of view; not a neutral summary.
    #[serde(default)]
    pub take: String,
    /// Key results, especially for knowledge / recipe / game / how-to.
    #[serde(default)]
    pub takeaways: Vec<String>,
    /// Directly usable blocks: recipe, game build/rotation, checklist, steps.
    #[serde(default)]
    pub actionables: Vec<PosterAction>,
    /// Pure-appreciation note for performance / dance / music. No forced facts.
    #[serde(default)]
    pub appreciation: String,
    /// One recommendation question and its concrete choices.
    #[serde(default)]
    pub next_question: String,
    #[serde(default)]
    pub next_options: Vec<String>,
    pub blocks: Vec<PosterBlockDraft>,
}

fn default_cover_s() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PosterBlock {
    Text {
        title: String,
        text: String,
    },
    Clip {
        title: String,
        text: String,
        path: String,
        thumb: String,
        duration_s: f64,
    },
    Image {
        title: String,
        caption: String,
        path: String,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PosterFeedback {
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub rating: u8,
    #[serde(default)]
    pub likes: Vec<String>,
    #[serde(default)]
    pub dislikes: Vec<String>,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Poster {
    pub id: String,
    pub bvid: String,
    pub title: String,
    pub author: String,
    pub summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub value_note: String,
    #[serde(default)]
    pub take: String,
    #[serde(default)]
    pub takeaways: Vec<String>,
    #[serde(default)]
    pub actionables: Vec<PosterAction>,
    #[serde(default)]
    pub appreciation: String,
    #[serde(default)]
    pub next_question: String,
    #[serde(default)]
    pub next_options: Vec<String>,
    #[serde(default)]
    pub next_choice: String,
    #[serde(default)]
    pub next_choice_at: i64,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub source_url: String,
    pub blocks: Vec<PosterBlock>,
    pub created_at: i64,
    #[serde(default)]
    pub feedback: Option<PosterFeedback>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PosterSummary {
    pub id: String,
    pub bvid: String,
    pub title: String,
    pub author: String,
    pub summary: String,
    pub cover: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub value_note: String,
    pub created_at: i64,
    pub block_count: usize,
    pub clip_count: usize,
    pub image_count: usize,
}

impl From<&Poster> for PosterSummary {
    fn from(poster: &Poster) -> Self {
        Self {
            id: poster.id.clone(),
            bvid: poster.bvid.clone(),
            title: poster.title.clone(),
            author: poster.author.clone(),
            summary: poster.summary.clone(),
            cover: poster.cover.clone(),
            tags: poster.tags.clone(),
            content_type: poster.content_type.clone(),
            value_note: poster.value_note.clone(),
            created_at: poster.created_at,
            block_count: poster.blocks.len(),
            clip_count: poster
                .blocks
                .iter()
                .filter(|block| matches!(block, PosterBlock::Clip { .. }))
                .count(),
            image_count: poster
                .blocks
                .iter()
                .filter(|block| matches!(block, PosterBlock::Image { .. }))
                .count(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PosterStatus {
    pub running: bool,
    pub progress: u32,
    pub note: String,
    pub error: String,
    pub job: Option<PosterSummary>,
}

struct Runner {
    status: Mutex<PosterStatus>,
    cancel: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

static RUNNER: OnceLock<Arc<Runner>> = OnceLock::new();

fn runner() -> &'static Arc<Runner> {
    RUNNER.get_or_init(|| {
        Arc::new(Runner {
            status: Mutex::new(PosterStatus::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
        })
    })
}

pub fn status() -> PosterStatus {
    runner()
        .status
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn cancel() {
    let runner = runner();
    runner.cancel.store(true, Ordering::SeqCst);
    if let Ok(mut slot) = runner.child.lock() {
        if let Some(child) = slot.as_mut() {
            let _ = child.kill();
        }
    }
    if let Ok(mut status) = runner.status.lock() {
        if status.running {
            status.note = "正在取消画报…".to_string();
        }
    }
}

pub fn poster_root() -> PathBuf {
    crate::paths::root().join("cyber_lake").join("posters")
}

fn poster_dir(id: &str) -> PathBuf {
    poster_root().join(id)
}

fn poster_file(id: &str) -> PathBuf {
    poster_dir(id).join(POSTER_FILE)
}

pub fn list() -> Vec<PosterSummary> {
    let root = poster_root();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let file = entry.path().join(POSTER_FILE);
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(poster) = serde_json::from_str::<Poster>(&text) else {
            continue;
        };
        out.push(PosterSummary::from(&poster));
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out.truncate(120);
    out
}

pub fn get(id: &str) -> Result<Poster> {
    let id = safe_id(id)?;
    let path = poster_file(id);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取画报失败：{}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("画报格式错误：{}", path.display()))
}

/// Store one reader feedback on the poster itself. The value is also folded
/// into the knowledge base and taste memory by the engine; keeping it in
/// `poster.json` makes the page reopen with the previous choice.
pub fn set_feedback(
    id: &str,
    verdict: &str,
    rating: u8,
    likes: Vec<String>,
    dislikes: Vec<String>,
    comment: &str,
) -> Result<(Poster, PosterFeedback)> {
    let id = safe_id(id)?;
    let verdict = verdict.trim();
    if !matches!(verdict, "like" | "neutral" | "dislike") {
        bail!("画报评价状态不正确：{verdict}");
    }
    let path = poster_file(id);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取画报失败：{}", path.display()))?;
    let mut poster: Poster =
        serde_json::from_str(&text).with_context(|| format!("画报格式错误：{}", path.display()))?;
    let now = now_secs();
    let created_at = poster
        .feedback
        .as_ref()
        .map(|feedback| feedback.created_at)
        .filter(|value| *value > 0)
        .unwrap_or(now);
    let feedback = PosterFeedback {
        verdict: verdict.to_string(),
        rating: rating.min(5),
        likes: clean_feedback_tags(likes),
        dislikes: clean_feedback_tags(dislikes),
        comment: comment.trim().chars().take(2_000).collect(),
        created_at,
        updated_at: now,
    };
    poster.feedback = Some(feedback.clone());
    let text = serde_json::to_string_pretty(&poster)?;
    std::fs::write(&path, text)
        .with_context(|| format!("写入画报评价失败：{}", path.display()))?;
    Ok((poster, feedback))
}

/// Record one recommendation choice from the end-of-poster question. The
/// option must be one of the generated `next_options`, so a stale UI cannot
/// write arbitrary preference text.
pub fn set_next_choice(id: &str, choice: &str) -> Result<(Poster, String)> {
    let id = safe_id(id)?;
    let choice = choice.trim();
    if choice.is_empty() {
        bail!("没有选择推荐方向");
    }
    let path = poster_file(id);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取画报失败：{}", path.display()))?;
    let mut poster: Poster =
        serde_json::from_str(&text).with_context(|| format!("画报格式错误：{}", path.display()))?;
    if !poster.next_options.iter().any(|option| option == choice) {
        bail!("推荐选项不存在");
    }
    poster.next_choice = choice.to_string();
    poster.next_choice_at = now_secs();
    let text = serde_json::to_string_pretty(&poster)?;
    std::fs::write(&path, text)
        .with_context(|| format!("写入画报推荐选择失败：{}", path.display()))?;
    Ok((poster, choice.to_string()))
}

fn clean_feedback_tags(tags: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            continue;
        }
        let tag: String = tag.chars().take(24).collect();
        if out.iter().any(|item| item == &tag) {
            continue;
        }
        out.push(tag);
        if out.len() >= 8 {
            break;
        }
    }
    out
}

pub fn delete(id: &str) -> Result<()> {
    let id = safe_id(id)?;
    if status().running {
        bail!("画报正在生成，请等它完成或先取消");
    }
    let dir = poster_dir(id);
    if !dir.exists() {
        bail!("画报不存在：{id}");
    }
    std::fs::remove_dir_all(&dir)
        .with_context(|| format!("删除画报失败：{}", dir.display()))?;
    Ok(())
}

/// Start one poster build. Only one runs at a time. The Agent tool and any
/// future quick-analysis path both call this.
pub fn start(session: Arc<Session>, ffmpeg: String, draft: PosterDraft) -> Result<()> {
    if status().running {
        bail!("画报正在生成另一份，请等它完成");
    }
    let draft = normalise_draft(draft)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let id = format!("poster-{stamp}");
    let dir = poster_dir(&id);
    let runner = runner().clone();
    runner.cancel.store(false, Ordering::SeqCst);
    if let Ok(mut status) = runner.status.lock() {
        *status = PosterStatus {
            running: true,
            progress: 0,
            note: "准备画报素材…".to_string(),
            error: String::new(),
            job: None,
        };
    }
    let thread_runner = runner.clone();
    let thread_dir = dir.clone();
    let spawned = std::thread::Builder::new()
        .name("cyber-poster".into())
        .spawn(move || {
            let result = build(&session, &ffmpeg, &draft, &id, &thread_dir, &thread_runner);
            if result.is_err() {
                cleanup_dir(&thread_dir);
            }
            if let Ok(mut status) = thread_runner.status.lock() {
                status.running = false;
                match result {
                    Ok(poster) => {
                        status.progress = 100;
                        status.note = format!("已生成画报 · {}", poster.title);
                        status.job = Some(PosterSummary::from(&poster));
                    }
                    Err(error) => {
                        let text = format!("{error:#}");
                        if text.contains("已取消") {
                            status.note = "已取消".to_string();
                            status.error.clear();
                        } else {
                            status.note = "画报生成失败".to_string();
                            status.error = text;
                        }
                    }
                }
            }
        });
    if let Err(error) = spawned {
        cleanup_dir(&dir);
        if let Ok(mut status) = runner.status.lock() {
            status.running = false;
            status.error = format!("启动画报线程失败：{error}");
        }
        bail!("启动画报线程失败：{error}");
    }
    Ok(())
}

fn build(
    session: &Arc<Session>,
    ffmpeg: &str,
    draft: &PosterDraft,
    id: &str,
    dir: &Path,
    runner: &Arc<Runner>,
) -> Result<Poster> {
    if !ffmpeg_available(ffmpeg) {
        bail!("找不到 ffmpeg，无法生成画报");
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("创建画报目录失败：{}", dir.display()))?;
    set_progress(runner, 2, "读取视频信息…");
    let meta = runtime().block_on(session.fish_meta(&draft.bvid))?;
    let cid = draft.cid.unwrap_or(meta.cid);
    let info = runtime().block_on(session.playurl(&draft.bvid, cid))?;
    let duration_s = if info.duration > 0 {
        info.duration as f64
    } else {
        meta.duration_s as f64
    };
    let track = info
        .video_track_for(80, 0)
        .or_else(|| info.video_track_for(64, 0))
        .or_else(|| info.video_tracks.first())
        .ok_or_else(|| anyhow::anyhow!("没有可用的视频流"))?;
    let video_urls = track_urls(track);
    if video_urls.is_empty() {
        bail!("没有可用的视频 CDN");
    }
    let audio = info
        .audio_tracks
        .iter()
        .find(|track| !track.vip && !track.dolby && !track.hi_res)
        .or_else(|| info.audio_tracks.first());
    let audio_urls = audio.map(audio_track_urls).unwrap_or_default();
    let referer = format!("https://www.bilibili.com/video/{}", draft.bvid);
    let sources = Sources {
        video: video_urls,
        audio: audio_urls,
        headers: session.ffmpeg_headers(&referer),
    };

    set_progress(runner, 6, "截取画报封面…");
    let cover = dir.join("cover.jpg");
    let cover_at = draft.cover_s.clamp(0.0, (duration_s - 0.1).max(0.0));
    let cover_path = match extract_frame_with_sources(ffmpeg, &sources, cover_at, &cover, runner) {
        Ok(()) => cover.to_string_lossy().to_string(),
        Err(error) => {
            crate::debug_log(&format!("poster cover skipped err={error:#}"));
            String::new()
        }
    };

    let mut blocks = Vec::with_capacity(draft.blocks.len());
    let mut clip_index = 0usize;
    let mut image_index = 0usize;
    let total = draft.blocks.len().max(1);
    for (index, block) in draft.blocks.iter().enumerate() {
        if runner.cancel.load(Ordering::SeqCst) {
            bail!("已取消");
        }
        let progress = 10 + (index as u32 * 82 / total as u32);
        match block {
            PosterBlockDraft::Text { title, text } => {
                set_progress(
                    runner,
                    progress,
                    format!("整理第 {}/{} 段文字…", index + 1, total),
                );
                blocks.push(PosterBlock::Text {
                    title: title.clone(),
                    text: text.clone(),
                });
            }
            PosterBlockDraft::Clip {
                start_s,
                end_s,
                title,
                text,
            } => {
                clip_index += 1;
                let length = (end_s - start_s).max(MIN_CLIP_S);
                set_progress(
                    runner,
                    progress,
                    format!("切割第 {} 段关键画面…", clip_index),
                );
                let name = format!("clip-{clip_index}.mp4");
                let output = dir.join(&name);
                cut_clip_with_sources(
                    ffmpeg,
                    &sources,
                    *start_s,
                    length,
                    &output,
                    runner,
                )?;
                let thumb_name = format!("clip-{clip_index}.jpg");
                let thumb = dir.join(&thumb_name);
                let thumb_at = (*start_s + 0.1).min((*end_s - 0.05).max(*start_s));
                let thumb_path =
                    match extract_frame_with_sources(ffmpeg, &sources, thumb_at, &thumb, runner) {
                        Ok(()) => thumb.to_string_lossy().to_string(),
                        Err(error) => {
                            crate::debug_log(&format!(
                                "poster clip thumb skipped idx={clip_index} err={error:#}"
                            ));
                            String::new()
                        }
                    };
                blocks.push(PosterBlock::Clip {
                    title: title.clone(),
                    text: text.clone(),
                    path: output.to_string_lossy().to_string(),
                    thumb: thumb_path,
                    duration_s: length,
                });
            }
            PosterBlockDraft::Image {
                at_s,
                title,
                caption,
            } => {
                image_index += 1;
                set_progress(
                    runner,
                    progress,
                    format!("截取第 {} 张关键图…", image_index),
                );
                let name = format!("image-{image_index}.jpg");
                let output = dir.join(&name);
                extract_frame_with_sources(ffmpeg, &sources, *at_s, &output, runner)?;
                blocks.push(PosterBlock::Image {
                    title: title.clone(),
                    caption: caption.clone(),
                    path: output.to_string_lossy().to_string(),
                });
            }
        }
    }

    let title = if draft.title.trim().is_empty() {
        format!("{} · 画报", meta.title.trim())
    } else {
        draft.title.trim().to_string()
    };
    let poster = Poster {
        id: id.to_string(),
        bvid: draft.bvid.clone(),
        title,
        author: meta.up_name.clone(),
        summary: draft.summary.trim().to_string(),
        tags: draft.tags.clone(),
        content_type: draft.content_type.clone(),
        value_note: draft.value_note.clone(),
        take: draft.take.clone(),
        takeaways: draft.takeaways.clone(),
        actionables: draft.actionables.clone(),
        appreciation: draft.appreciation.clone(),
        next_question: draft.next_question.clone(),
        next_options: draft.next_options.clone(),
        next_choice: String::new(),
        next_choice_at: 0,
        cover: cover_path,
        source_url: format!("https://www.bilibili.com/video/{}", draft.bvid),
        blocks,
        created_at: now_secs(),
        feedback: None,
    };
    set_progress(runner, 96, "写入画报索引…");
    let text = serde_json::to_string_pretty(&poster)?;
    std::fs::write(poster_file(id), text)
        .with_context(|| format!("写入画报失败：{}", poster_file(id).display()))?;
    Ok(poster)
}

struct Sources {
    video: Vec<String>,
    audio: Vec<String>,
    headers: String,
}

fn track_urls(track: &crate::bilibili::VideoTrack) -> Vec<String> {
    let mut urls = track.urls.clone();
    if urls.is_empty() {
        urls.push(track.url.clone());
    }
    urls.into_iter()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .collect()
}

fn audio_track_urls(track: &crate::bilibili::AudioTrack) -> Vec<String> {
    let mut urls = track.urls.clone();
    if urls.is_empty() {
        urls.push(track.url.clone());
    }
    urls.into_iter()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .collect()
}

fn cut_clip_with_sources(
    ffmpeg: &str,
    sources: &Sources,
    start_s: f64,
    length_s: f64,
    output: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let mut last_error = None;
    for video in &sources.video {
        if sources.audio.is_empty() {
            match cut_clip(
                ffmpeg,
                video,
                None,
                &sources.headers,
                start_s,
                length_s,
                output,
                runner,
            ) {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
            continue;
        }
        for audio in &sources.audio {
            match cut_clip(
                ffmpeg,
                video,
                Some(audio),
                &sources.headers,
                start_s,
                length_s,
                output,
                runner,
            ) {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("没有可用的视频源")))
}

fn cut_clip(
    ffmpeg: &str,
    video_url: &str,
    audio_url: Option<&str>,
    headers: &str,
    start_s: f64,
    length_s: f64,
    output: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let header_args = input_header_args(headers);
    let mut command = proc::command(ffmpeg);
    command.args(["-y", "-hide_banner", "-loglevel", "error"]);
    command.args(["-ss", &format!("{start_s:.3}"), "-t", &format!("{length_s:.3}")]);
    command.args(&header_args);
    command.args(["-i", video_url]);
    if let Some(audio_url) = audio_url {
        command.args(["-ss", &format!("{start_s:.3}"), "-t", &format!("{length_s:.3}")]);
        command.args(&header_args);
        command.args(["-i", audio_url]);
        command.args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        command.args([
            "-f",
            "lavfi",
            "-t",
            &format!("{length_s:.3}"),
            "-i",
            "anullsrc=r=48000:cl=stereo",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-shortest",
        ]);
    }
    command.args([
        "-vf",
        "scale=1280:-2",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "160k",
        "-fps_mode",
        "cfr",
        "-movflags",
        "+faststart",
        output.to_string_lossy().as_ref(),
    ]);
    run_child(command, runner)
        .with_context(|| format!("切割画报视频失败：{}", output.display()))
}

fn extract_frame_with_sources(
    ffmpeg: &str,
    sources: &Sources,
    at_s: f64,
    output: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let mut last_error = None;
    for video in &sources.video {
        match extract_frame(
            ffmpeg,
            video,
            &sources.headers,
            at_s,
            output,
            runner,
        ) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("没有可用的视频源")))
}

fn extract_frame(
    ffmpeg: &str,
    video_url: &str,
    headers: &str,
    at_s: f64,
    output: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let header_args = input_header_args(headers);
    let mut command = proc::command(ffmpeg);
    command.args(["-y", "-hide_banner", "-loglevel", "error"]);
    command.args(["-ss", &format!("{:.3}", at_s.max(0.0))]);
    command.args(&header_args);
    command.args(["-i", video_url]);
    command.args([
        "-frames:v",
        "1",
        "-vf",
        "scale=1280:-2",
        "-q:v",
        "2",
        "-an",
        output.to_string_lossy().as_ref(),
    ]);
    run_child(command, runner)
        .with_context(|| format!("截取画报画面失败：{}", output.display()))
}

/// FFmpeg adds its own `User-Agent` when one is supplied through `-headers`;
/// the CDN then sees two and answers 403. Pass the browser UA through
/// `-user_agent` and keep only Referer/Cookie in the CRLF header block.
fn input_header_args(headers: &str) -> Vec<String> {
    let mut user_agent = None;
    let mut rest = String::new();
    for line in headers.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("User-Agent:") {
            if !value.trim().is_empty() {
                user_agent = Some(value.trim().to_string());
            }
            continue;
        }
        rest.push_str(line);
        rest.push_str("\r\n");
    }
    let mut args = Vec::new();
    if let Some(user_agent) = user_agent {
        args.push("-user_agent".to_string());
        args.push(user_agent);
    }
    if !rest.is_empty() {
        args.push("-headers".to_string());
        args.push(rest);
    }
    args
}

fn run_child(mut command: std::process::Command, runner: &Arc<Runner>) -> Result<()> {
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().context("启动 FFmpeg 失败")?;
    let stderr = child.stderr.take();
    if let Ok(mut slot) = runner.child.lock() {
        *slot = Some(child);
    }
    let status = loop {
        let current = runner
            .child
            .lock()
            .ok()
            .and_then(|mut slot| slot.as_mut().and_then(|child| child.try_wait().ok().flatten()));
        if let Some(status) = current {
            break Some(status);
        }
        if runner.cancel.load(Ordering::SeqCst) {
            if let Ok(mut slot) = runner.child.lock() {
                if let Some(child) = slot.as_mut() {
                    let _ = child.kill();
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    };
    if let Ok(mut slot) = runner.child.lock() {
        let _ = slot.take();
    }
    let detail = stderr
        .map(|mut stream| {
            let mut text = String::new();
            use std::io::Read;
            let _ = stream.read_to_string(&mut text);
            text
        })
        .unwrap_or_default();
    if runner.cancel.load(Ordering::SeqCst) {
        bail!("已取消");
    }
    let status = status.unwrap_or_default();
    if !status.success() {
        bail!(
            "{}",
            detail
                .lines()
                .filter(|line| !line.trim().is_empty())
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    Ok(())
}

fn ffmpeg_available(ffmpeg: &str) -> bool {
    proc::command(ffmpeg)
        .args(["-version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn set_progress(runner: &Arc<Runner>, progress: u32, note: impl Into<String>) {
    if let Ok(mut status) = runner.status.lock() {
        status.progress = progress.min(99);
        status.note = note.into();
    }
}

fn normalise_draft(mut draft: PosterDraft) -> Result<PosterDraft> {
    draft.bvid = draft.bvid.trim().to_string();
    if draft.bvid.is_empty() {
        bail!("画报缺少视频 BV 号");
    }
    draft.content_type = normalise_content_type(&draft.content_type);
    if draft.blocks.is_empty() && draft.content_type == "performance" {
        let appreciation = draft.appreciation.trim();
        if !appreciation.is_empty() {
            draft.blocks.push(PosterBlockDraft::Text {
                title: "欣赏提示".to_string(),
                text: appreciation.chars().take(800).collect(),
            });
        }
    }
    if draft.blocks.is_empty() {
        bail!("画报至少需要一段文字、视频或图片");
    }
    if draft.blocks.len() > MAX_BLOCKS {
        bail!("画报最多 {MAX_BLOCKS} 个内容块");
    }
    let mut clips = 0usize;
    let mut images = 0usize;
    for block in &mut draft.blocks {
        match block {
            PosterBlockDraft::Text { title, text } => {
                *title = strip_moment_refs(title.trim()).chars().take(60).collect();
                *text = strip_moment_refs(text.trim()).chars().take(4000).collect();
                if text.is_empty() {
                    *text = "这段只做背景补充。".to_string();
                }
            }
            PosterBlockDraft::Clip {
                start_s,
                end_s,
                title,
                text,
            } => {
                clips += 1;
                if clips > MAX_CLIPS {
                    bail!("画报最多 {MAX_CLIPS} 段视频");
                }
                let start = start_s.max(0.0);
                let end = end_s.max(start);
                let length = end - start;
                if length < MIN_CLIP_S || length > MAX_CLIP_S {
                    bail!("关键视频需在 {MIN_CLIP_S:.0}–{MAX_CLIP_S:.0} 秒之间");
                }
                *start_s = start;
                *end_s = end;
                *title = strip_moment_refs(title.trim()).chars().take(60).collect();
                if title.is_empty() {
                    *title = "关键片段".to_string();
                }
                *text = strip_moment_refs(text.trim()).chars().take(800).collect();
                if text.is_empty() {
                    *text = "看这段是为了把过程看清楚。".to_string();
                }
            }
            PosterBlockDraft::Image {
                at_s,
                title,
                caption,
            } => {
                images += 1;
                if images > MAX_IMAGES {
                    bail!("画报最多 {MAX_IMAGES} 张图片");
                }
                *at_s = at_s.max(0.0);
                *title = strip_moment_refs(title.trim()).chars().take(60).collect();
                *caption = strip_moment_refs(caption.trim()).chars().take(400).collect();
            }
        }
    }
    draft.title = strip_moment_refs(draft.title.trim())
        .chars()
        .take(120)
        .collect();
    draft.summary = strip_moment_refs(draft.summary.trim())
        .chars()
        .take(600)
        .collect();
    if !draft.cover_s.is_finite() || draft.cover_s <= 0.0 {
        draft.cover_s = default_cover_s();
    }
    draft.tags = draft
        .tags
        .into_iter()
        .map(|tag| tag.trim().chars().take(24).collect::<String>())
        .filter(|tag| !tag.is_empty())
        .take(8)
        .collect();
    draft.value_note = strip_moment_refs(draft.value_note.trim())
        .chars()
        .take(240)
        .collect();
    draft.take = strip_moment_refs(draft.take.trim())
        .chars()
        .take(300)
        .collect();
    draft.takeaways = clean_lines(draft.takeaways, 6, 180);
    draft.actionables = draft
        .actionables
        .into_iter()
        .filter_map(|action| {
            let title = strip_moment_refs(action.title.trim())
                .chars()
                .take(60)
                .collect::<String>();
            if title.is_empty() {
                return None;
            }
            let items = clean_lines(action.items, 12, 300);
            let note = strip_moment_refs(action.note.trim())
                .chars()
                .take(300)
                .collect::<String>();
            if items.is_empty() && note.is_empty() {
                return None;
            }
            Some(PosterAction { title, note, items })
        })
        .take(3)
        .collect();
    draft.appreciation = strip_moment_refs(draft.appreciation.trim())
        .chars()
        .take(1_000)
        .collect();
    if draft.content_type == "performance" {
        // Pure appreciation must not be turned into a forced knowledge list.
        draft.takeaways.clear();
        draft.actionables.clear();
        if draft.appreciation.is_empty() {
            draft.appreciation = draft.summary.clone();
        }
    }
    draft.next_question = strip_moment_refs(draft.next_question.trim())
        .chars()
        .take(120)
        .collect();
    draft.next_options = clean_lines(draft.next_options, 4, 60);
    Ok(draft)
}

fn normalise_content_type(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "recipe" | "food" | "cooking" | "菜谱" | "做饭" | "美食" => "recipe",
        "game" | "gaming" | "游戏" | "游戏教程" | "攻略" => "game",
        "story" | "narrative" | "故事" | "剧情" | "影视" => "story",
        "lifestyle" | "vlog" | "生活" | "日常" | "体验" => "lifestyle",
        "performance" | "dance" | "music" | "表演" | "舞蹈" | "音乐" | "舞台" => {
            "performance"
        }
        "news" | "opinion" | "资讯" | "观点" | "时事" => "news",
        "knowledge" | "explainer" | "知识" | "科普" | "教程" => "knowledge",
        _ => "other",
    }
    .to_string()
}

fn clean_lines(items: Vec<String>, limit: usize, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let text = strip_moment_refs(item.trim())
            .chars()
            .take(max_chars)
            .collect::<String>();
        if text.is_empty() || out.iter().any(|existing| existing == &text) {
            continue;
        }
        out.push(text);
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn safe_id(id: &str) -> Result<&str> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 80
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        bail!("画报 id 不合法");
    }
    Ok(id)
}

fn cleanup_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(blocks: Vec<PosterBlockDraft>) -> PosterDraft {
        PosterDraft {
            bvid: "BV1XyWw6WEjb".to_string(),
            cid: None,
            title: String::new(),
            summary: String::new(),
            cover_s: 1.0,
            tags: Vec::new(),
            content_type: String::new(),
            value_note: String::new(),
            take: String::new(),
            takeaways: Vec::new(),
            actionables: Vec::new(),
            appreciation: String::new(),
            next_question: String::new(),
            next_options: Vec::new(),
            blocks,
        }
    }

    #[test]
    fn moment_refs_are_removed_from_visible_text() {
        let mut draft = draft(vec![PosterBlockDraft::Text {
            title: "4:42 的转折".to_string(),
            text: "在 4:42 他说行业不行了。真正的原因是政策收紧。".to_string(),
        }]);
        draft.take = "看到第 3 分钟我就明白了，这期值得看。".to_string();
        draft.takeaways = vec![
            "第 3 分钟给出一组关键数字".to_string(),
            "政策收紧是主因".to_string(),
        ];
        let value = normalise_draft(draft).expect("poster");
        let text = serde_json::to_string(&value).expect("json");
        assert!(!text.contains("4:42"), "clock timestamp leaked: {text}");
        assert!(!text.contains("第 3 分钟"), "ordinal timestamp leaked: {text}");
        assert!(text.contains("政策收紧"), "real content was lost");
    }

    #[test]
    fn text_only_poster_is_valid() {
        let value = normalise_draft(draft(vec![PosterBlockDraft::Text {
            title: "总结".to_string(),
            text: "这一段只需要文字。".to_string(),
        }]))
        .expect("text");
        assert_eq!(value.blocks.len(), 1);
    }

    #[test]
    fn clips_and_images_are_limited() {
        let mut blocks = Vec::new();
        for index in 0..=MAX_CLIPS {
            blocks.push(PosterBlockDraft::Clip {
                start_s: 0.0,
                end_s: 4.0,
                title: format!("片段 {index}"),
                text: String::new(),
            });
        }
        assert!(normalise_draft(draft(blocks)).is_err());

        let mut images = Vec::new();
        for index in 0..=MAX_IMAGES {
            images.push(PosterBlockDraft::Image {
                at_s: index as f64,
                title: String::new(),
                caption: String::new(),
            });
        }
        assert!(normalise_draft(draft(images)).is_err());
    }

    #[test]
    fn ids_cannot_escape_the_poster_root() {
        assert!(safe_id("poster-123").is_ok());
        assert!(safe_id("../poster-123").is_err());
        assert!(safe_id("a/b").is_err());
    }
}
