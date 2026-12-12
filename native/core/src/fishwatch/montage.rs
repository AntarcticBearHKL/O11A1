//! 赛博湖泊: cut several ranges from one video and join them into one MP4
//! with 0.6 s fade-through-black seams and a short "why this cut" caption.
//! The final pass follows the player's current 插帧 / 画面增强 settings and
//! burns danmaku after interpolation, so the overlay moves at the output rate.
//! The worker runs in the engine so quick analysis and the Agent can produce a
//! montage without a player window; the UI only polls status and lists the
//! finished files.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::bilibili::Session;
use crate::fish::runtime;
use crate::fishwatch::proc;

pub const TRANSITION_S: f64 = 0.6;
pub const MIN_TRANSITION_S: f64 = 0.2;
pub const MAX_TRANSITION_S: f64 = 1.0;
pub const CAPTION_S: f64 = 3.2;
pub const MAX_TOTAL_S: f64 = 90.0;
pub const MAX_SEGMENTS: usize = 6;
pub const MIN_SEGMENT_S: f64 = 1.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MontageSegment {
    pub start_s: f64,
    pub end_s: f64,
    /// Why this segment is worth watching. Burned as the transition caption
    /// for every segment after the first; empty means no caption.
    #[serde(default)]
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MontageRequest {
    pub bvid: String,
    #[serde(default)]
    pub cid: Option<u64>,
    #[serde(default)]
    pub title: String,
    pub segments: Vec<MontageSegment>,
    #[serde(default = "default_transition")]
    pub transition_s: f64,
    #[serde(default = "default_true")]
    pub danmaku: bool,
}

#[derive(Clone, Copy)]
struct RenderPlan {
    /// `0` keeps the source frame rate; otherwise the blended output rate.
    target_fps: u32,
    source_fps: f64,
    /// 0 = off, 1 = CAS, 2 = Anime4K stand-in.
    enhance: u32,
    width: u32,
    height: u32,
}

fn default_transition() -> f64 {
    TRANSITION_S
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MontageEntry {
    pub id: String,
    /// `montage` or `amber`.
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub bvid: String,
    pub path: String,
    pub duration_s: f64,
    #[serde(default)]
    pub segments: Vec<MontageSegment>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MontageStatus {
    pub running: bool,
    pub progress: u32,
    pub note: String,
    pub error: String,
    pub job: Option<MontageEntry>,
}

struct Runner {
    status: Mutex<MontageStatus>,
    cancel: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

static RUNNER: OnceLock<Arc<Runner>> = OnceLock::new();

fn runner() -> &'static Arc<Runner> {
    RUNNER.get_or_init(|| {
        Arc::new(Runner {
            status: Mutex::new(MontageStatus::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
        })
    })
}

pub fn status() -> MontageStatus {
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
            status.note = "正在取消混剪…".to_string();
        }
    }
}

pub fn lake_root() -> PathBuf {
    crate::paths::root().join("cyber_lake")
}

pub fn montage_dir() -> PathBuf {
    lake_root().join("montages")
}

pub fn amber_dir() -> PathBuf {
    lake_root().join("ambers")
}

/// Start one montage. Only one runs at a time; the quick-analysis path and the
/// Agent tool both call this.
pub fn start(session: Arc<Session>, ffmpeg: String, request: MontageRequest) -> Result<()> {
    let status = status();
    if status.running {
        bail!("赛博湖泊正在生成另一条混剪，请等它完成");
    }
    let segments = normalise_segments(&request.segments, &request.bvid)?;
    if segments.len() < 1 {
        bail!("至少需要一段画面");
    }
    let transition = request
        .transition_s
        .clamp(MIN_TRANSITION_S, MAX_TRANSITION_S);
    let request = MontageRequest {
        segments,
        transition_s: transition,
        ..request
    };
    let runner = runner().clone();
    runner.cancel.store(false, Ordering::SeqCst);
    if let Ok(mut status) = runner.status.lock() {
        *status = MontageStatus {
            running: true,
            progress: 0,
            note: "准备素材与缓存…".to_string(),
            error: String::new(),
            job: None,
        };
    }
    let runner_thread = runner.clone();
    let spawned = std::thread::Builder::new()
        .name("cyber-lake".into())
        .spawn(move || {
            let result = build(&session, &ffmpeg, &request, &runner_thread);
            if let Ok(mut status) = runner_thread.status.lock() {
                status.running = false;
                match result {
                    Ok(entry) => {
                        status.progress = 100;
                        status.note = format!("已生成 {} · {}", entry.duration_s, entry.title);
                        status.job = Some(entry);
                    }
                    Err(error) => {
                        let text = format!("{error:#}");
                        if text.contains("已取消") {
                            status.note = "已取消".to_string();
                            status.error.clear();
                        } else {
                            status.note = "混剪生成失败".to_string();
                            status.error = text;
                        }
                    }
                }
            }
        });
    if let Err(error) = spawned {
        if let Ok(mut status) = runner.status.lock() {
            status.running = false;
            status.error = format!("启动赛博湖泊线程失败：{error}");
        }
        bail!("启动赛博湖泊线程失败：{error}");
    }
    Ok(())
}

/// Record one single-range export. The native player calls this after the user
/// chooses where to save; the lake keeps its own copy for later montage work.
pub fn record_amber(
    source: &Path,
    title: &str,
    bvid: Option<&str>,
    start_s: f64,
    end_s: f64,
) -> Result<PathBuf> {
    let dir = amber_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建赛博湖泊目录失败：{}", dir.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let ext = source
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("mp4");
    let id = format!("amber-{stamp}");
    let path = dir.join(format!("{id}.{ext}"));
    std::fs::copy(source, &path)
        .with_context(|| format!("收进赛博湖泊失败：{}", path.display()))?;
    let duration_s = (end_s - start_s).max(0.0);
    let entry = MontageEntry {
        id,
        kind: "amber".to_string(),
        title: title.trim().to_string(),
        bvid: bvid.unwrap_or_default().to_string(),
        path: path.to_string_lossy().to_string(),
        duration_s,
        segments: vec![MontageSegment {
            start_s: start_s.max(0.0),
            end_s: end_s.max(start_s),
            title: title.trim().to_string(),
        }],
        created_at: now_secs(),
    };
    if let Err(error) = write_sidecar(&entry) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

pub fn list() -> Vec<MontageEntry> {
    let mut out = Vec::new();
    for dir in [montage_dir(), amber_dir()] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in entries.flatten() {
            let path = item.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(entry) = serde_json::from_str::<MontageEntry>(&text) else {
                continue;
            };
            if !Path::new(&entry.path).is_file() {
                continue;
            }
            out.push(entry);
        }
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out.dedup_by(|a, b| a.id == b.id);
    out.truncate(120);
    out
}

pub fn delete(id: &str) -> Result<()> {
    let id = id.trim();
    if id.is_empty() {
        bail!("缺少湖泊条目 id");
    }
    if let Ok(status) = runner().status.lock() {
        if status.running && status.job.as_ref().map(|job| job.id.as_str()) == Some(id) {
            bail!("混剪还在生成，不能删除");
        }
    }
    let Some(entry) = list().into_iter().find(|entry| entry.id == id) else {
        bail!("湖泊条目不存在");
    };
    let path = PathBuf::from(&entry.path);
    let sidecar = path.with_extension("json");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&sidecar);
    Ok(())
}

fn write_sidecar(entry: &MontageEntry) -> Result<()> {
    let path = PathBuf::from(&entry.path);
    let sidecar = path.with_extension("json");
    std::fs::write(&sidecar, serde_json::to_string_pretty(entry)?)
        .with_context(|| format!("写入湖泊索引失败：{}", sidecar.display()))?;
    Ok(())
}

fn build(
    session: &Arc<Session>,
    ffmpeg: &str,
    request: &MontageRequest,
    runner: &Arc<Runner>,
) -> Result<MontageEntry> {
    if !ffmpeg_available(ffmpeg) {
        bail!("找不到 ffmpeg，无法生成混剪");
    }
    set_progress(runner, 2, "读取视频源…");
    let meta = runtime().block_on(session.fish_meta(&request.bvid))?;
    let cid = request.cid.unwrap_or(meta.cid);
    let info = runtime().block_on(session.playurl(&request.bvid, cid))?;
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
    let video_url = track
        .urls
        .first()
        .cloned()
        .unwrap_or_else(|| track.url.clone());
    if video_url.trim().is_empty() {
        bail!("没有可用的视频 CDN");
    }
    let audio = info
        .audio_tracks
        .iter()
        .find(|track| !track.vip && !track.dolby && !track.hi_res)
        .or_else(|| info.audio_tracks.first());
    let audio_urls: Vec<String> = audio.map(audio_track_urls).unwrap_or_default();
    let referer = format!("https://www.bilibili.com/video/{}", request.bvid);
    let headers = session.ffmpeg_headers(&referer);

    // The montage follows the player's current 插帧 / 画面增强 settings. The
    // target frame rate matters twice: it paces the interpolated video and it
    // is the rate at which libass draws the danmaku after interpolation.
    let settings = crate::settings::load();
    let source_fps = track.frame_rate;
    let plan = RenderPlan {
        target_fps: montage_target_fps(&settings, source_fps),
        source_fps,
        enhance: settings.player_enhance.min(2),
        width: track.width,
        height: track.height,
    };
    crate::debug_log(&format!(
        "montage render source_fps={source_fps:.3} target_fps={} enhance={} transition={:.2}",
        plan.target_fps, plan.enhance, request.transition_s
    ));

    let mut segments = Vec::new();
    let mut total = 0.0f64;
    for item in &request.segments {
        let start = item.start_s.max(0.0);
        let end = if duration_s > 0.0 {
            item.end_s.min(duration_s)
        } else {
            item.end_s
        };
        if end - start < MIN_SEGMENT_S {
            continue;
        }
        let mut length = end - start;
        if total + length > MAX_TOTAL_S {
            length = MAX_TOTAL_S - total;
        }
        if length < MIN_SEGMENT_S {
            break;
        }
        segments.push(MontageSegment {
            start_s: start,
            end_s: start + length,
            title: item.title.trim().to_string(),
        });
        total += length;
        if segments.len() >= MAX_SEGMENTS {
            break;
        }
    }
    if segments.is_empty() {
        bail!("没有有效的片段");
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let temp = std::env::temp_dir().join(format!("o11a1-montage-{stamp}"));
    std::fs::create_dir_all(&temp)?;
    let segment_paths: Vec<PathBuf> = (0..segments.len())
        .map(|index| temp.join(format!("seg-{index}.mp4")))
        .collect();
    let count = segments.len();
    for (index, (segment, path)) in segments.iter().zip(segment_paths.iter()).enumerate() {
        if runner.cancel.load(Ordering::SeqCst) {
            cleanup_dir(&temp);
            bail!("已取消");
        }
        let progress = 8 + (index as u32 * 58 / count.max(1) as u32);
        set_progress(
            runner,
            progress,
            format!("剪切第 {}/{} 段…", index + 1, count),
        );
        let mut last_error = None;
        let videos = track_urls(track);
        let audios: Vec<Option<&str>> = if audio_urls.is_empty() {
            vec![None]
        } else {
            audio_urls.iter().map(|url| Some(url.as_str())).collect()
        };
        'sources: for video in &videos {
            for audio in &audios {
                match cut_segment(
                    ffmpeg,
                    video,
                    *audio,
                    &headers,
                    segment.start_s,
                    segment.end_s - segment.start_s,
                    path,
                    &temp,
                    runner,
                ) {
                    Ok(()) => {
                        last_error = None;
                        break 'sources;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
        }
        if let Some(error) = last_error {
            cleanup_dir(&temp);
            return Err(error);
        }
    }

    set_progress(runner, 68, "生成转场字幕与弹幕…");
    let ass_name = match write_montage_ass(
        session,
        cid,
        track.width,
        track.height,
        &segments,
        request.transition_s,
        request.danmaku,
        &temp,
    ) {
        Ok(name) => name,
        Err(error) => {
            crate::debug_log(&format!("montage ass skipped err={error:#}"));
            None
        }
    };
    let render_note = if plan.target_fps > 0 {
        format!(
            "按 {} fps 插帧{}合成…",
            plan.target_fps,
            if plan.enhance > 0 {
                " + 画面增强"
            } else {
                ""
            }
        )
    } else {
        "拼接片段…".to_string()
    };
    set_progress(runner, 72, render_note);
    let id = format!("montage-{stamp}");
    let out_dir = montage_dir();
    std::fs::create_dir_all(&out_dir)?;
    let output = out_dir.join(format!("{id}.mp4"));
    combine(
        ffmpeg,
        &segment_paths,
        &segments,
        request.transition_s,
        ass_name.as_deref(),
        plan,
        &temp,
        &output,
        runner,
    )?;
    set_progress(runner, 96, "写入湖泊索引…");
    let entry = MontageEntry {
        id,
        kind: "montage".to_string(),
        title: if request.title.trim().is_empty() {
            format!("{} · 值得看混剪", meta.title.trim())
        } else {
            request.title.trim().to_string()
        },
        bvid: request.bvid.clone(),
        path: output.to_string_lossy().to_string(),
        duration_s: segments.iter().map(|item| item.end_s - item.start_s).sum::<f64>()
            - (segments.len().saturating_sub(1) as f64 * request.transition_s),
        segments,
        created_at: now_secs(),
    };
    write_sidecar(&entry)?;
    cleanup_dir(&temp);
    Ok(entry)
}

fn track_urls(track: &crate::bilibili::VideoTrack) -> Vec<String> {
    let mut urls = track.urls.clone();
    if urls.is_empty() {
        urls.push(track.url.clone());
    }
    urls
}

fn audio_track_urls(track: &crate::bilibili::AudioTrack) -> Vec<String> {
    let mut urls = track.urls.clone();
    if urls.is_empty() {
        urls.push(track.url.clone());
    }
    urls
}

fn cut_segment(
    ffmpeg: &str,
    video_url: &str,
    audio_url: Option<&str>,
    headers: &str,
    start_s: f64,
    length_s: f64,
    output: &Path,
    workdir: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let header_args = input_header_args(headers);
    let mut command = proc::command(ffmpeg);
    command.current_dir(workdir);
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
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "18",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-fps_mode",
        "cfr",
        "-movflags",
        "+faststart",
        output.to_string_lossy().as_ref(),
    ]);
    run_child(command, runner).with_context(|| format!("剪切片段失败：{}", output.display()))
}

/// Build the danmaku events for one segment, shifted onto the montage
/// timeline. `offset` is the output time where this segment first appears
/// (the start of the crossfade), so scrolling text keeps moving through the
/// transition instead of restarting at the cut.
fn danmaku_events(
    session: &Session,
    cid: u64,
    width: u32,
    height: u32,
    segment: &MontageSegment,
    offset: f32,
) -> (String, usize) {
    if cid == 0 {
        return (String::new(), 0);
    }
    let items = runtime().block_on(session.danmaku_range(
        cid,
        segment.start_s.max(0.0) as u64,
        segment.end_s.max(segment.start_s) as u64 + 1,
    ));
    if items.is_empty() {
        return (String::new(), 0);
    }
    let width = width.max(640) as f32;
    let height = height.max(360) as f32;
    let lane_h = (height * 0.052).max(34.0);
    let lanes = (((height * 0.78) / lane_h).floor() as usize).clamp(4, 18);
    let mut lanes_free = vec![0.0f32; lanes];
    let mut top_free = vec![0.0f32; 3];
    let mut bottom_free = vec![0.0f32; 3];
    let segment_len = (segment.end_s - segment.start_s).max(0.0) as f32;
    let mut events = String::new();
    let mut count = 0usize;
    let buckets = (segment_len.ceil() as usize + 2).clamp(1, 200);
    let mut per_second = vec![0u8; buckets];
    for item in items {
        if count >= 300 {
            break;
        }
        if item.text.trim().is_empty() {
            continue;
        }
        let at = item.progress_ms as f32 / 1000.0 - segment.start_s as f32;
        if at < -0.5 || at > segment_len + 0.5 {
            continue;
        }
        let start = at.max(0.0);
        let bucket = start as usize;
        if bucket < per_second.len() && per_second[bucket] >= 5 {
            continue;
        }
        let text = ass_text(&item.text);
        if text.is_empty() {
            continue;
        }
        let font = (item.fontsize.max(18) as f32 * (height / 720.0) * 1.15)
            .clamp(30.0, 100.0);
        let units: f32 = text
            .chars()
            .map(|ch| if ch.is_ascii() { 0.58 } else { 1.0 })
            .sum();
        let text_w = (units * font + 16.0).max(40.0);
        let color = ass_color(item.color);
        let outline = ass_outline(item.color);
        match item.mode {
            1 | 2 | 3 => {
                let Some(lane) = lanes_free.iter().position(|free| *free <= start) else {
                    continue;
                };
                let duration = 8.0f32;
                let speed = (width + text_w + 20.0) / duration;
                lanes_free[lane] = start + (text_w + 20.0) / speed + 0.15;
                let y = 8.0 + lane as f32 * lane_h;
                let end = start + duration;
                let gstart = offset + start;
                let gend = (offset + end).min(offset + segment_len);
                if gend <= gstart + 0.15 {
                    continue;
                }
                let _ = write!(
                    events,
                    "Dialogue: 0,{},{},DM,,0,0,0,,{{\\an7\\move({:.0},{:.0},{:.0},{:.0})\\fs{:.0}\\c{}\\3c{}\\bord1.2\\shad0\\q2}}{}\n",
                    ass_time(gstart),
                    ass_time(gend),
                    width + 10.0,
                    y,
                    -text_w - 10.0,
                    y,
                    font,
                    color,
                    outline,
                    text
                );
                if let Some(slot) = per_second.get_mut(bucket) { *slot += 1; }
                count += 1;
            }
            4 | 5 => {
                let top = item.mode == 5;
                let slots = if top { &mut top_free } else { &mut bottom_free };
                let Some(lane) = slots.iter().position(|free| *free <= start) else {
                    continue;
                };
                let duration = 4.0f32;
                slots[lane] = start + duration;
                let y = if top {
                    8.0 + lane as f32 * lane_h
                } else {
                    height - 8.0 - lane as f32 * lane_h
                };
                let align = if top { "\\an8" } else { "\\an2" };
                let end = start + duration;
                let gstart = offset + start;
                let gend = (offset + end).min(offset + segment_len);
                if gend <= gstart + 0.15 {
                    continue;
                }
                let _ = write!(
                    events,
                    "Dialogue: 0,{},{},DM,,0,0,0,,{{{}\\pos({:.0},{:.0})\\fs{:.0}\\c{}\\3c{}\\bord1.2\\shad0\\q2}}{}\n",
                    ass_time(gstart),
                    ass_time(gend),
                    align,
                    width * 0.5,
                    y,
                    font,
                    color,
                    outline,
                    text
                );
                if let Some(slot) = per_second.get_mut(bucket) { *slot += 1; }
                count += 1;
            }
            _ => {}
        }
    }
    (events, count)
}

/// Output start of each segment on the xfade timeline. The first starts at 0;
/// every later one begins `transition_s` before the preceding segment ends.
fn segment_starts(segments: &[MontageSegment], transition_s: f64) -> Vec<f64> {
    let mut starts = Vec::with_capacity(segments.len());
    let mut at = 0.0f64;
    for (index, segment) in segments.iter().enumerate() {
        starts.push(at.max(0.0));
        at += (segment.end_s - segment.start_s).max(0.0);
        if index + 1 < segments.len() {
            at -= transition_s;
        }
    }
    starts
}

/// Follow the player's 插帧 setting. `0` means leave the source frame rate
/// alone; a positive value is the output rate for the blended frames (and the
/// rate at which libass draws danmaku afterwards).
fn montage_target_fps(settings: &crate::settings::Settings, source_fps: f64) -> u32 {
    if settings.interp_mode == 0 {
        return 0;
    }
    let target = if settings.interp_hz == 0 {
        60
    } else {
        settings.interp_hz
    }
    .clamp(30, 240);
    if target as f64 > source_fps.max(1.0) * 1.01 {
        target
    } else {
        0
    }
}

/// Bits per second for the final encode. 120 fps needs more than a 30 fps
/// montage, but leaving NVENC at `-cq 20 -b:v 0` produced 80+ Mbps and could
/// fill a gigabyte for a 90-second mix. Scale with pixels × fps and keep a
/// sensible floor for 720p.
fn montage_bitrate_mbps(width: u32, height: u32, fps: u32) -> f64 {
    let pixels = (width.max(640) as f64) * (height.max(360) as f64);
    (pixels * (fps.max(30) as f64) * 0.08 / 1_000_000.0).clamp(12.0, 90.0)
}

/// FFmpeg stand-ins for the native player's enhancement pipeline. Anime4K is
/// a D3D11 CNN pass and cannot run inside ffmpeg; a light unsharp + CAS chain
/// keeps its line/edge emphasis without a multi-second-per-frame CNN.
fn enhancement_filter(mode: u32) -> &'static str {
    match mode {
        1 => "cas=strength=0.55",
        2 => "unsharp=5:5:0.9:3:3:0.35,cas=strength=0.35",
        _ => "",
    }
}

fn write_montage_ass(
    session: &Session,
    cid: u64,
    width: u32,
    height: u32,
    segments: &[MontageSegment],
    transition_s: f64,
    danmaku: bool,
    dir: &Path,
) -> Result<Option<String>> {
    let width = width.max(640) as f32;
    let height = height.max(360) as f32;
    let starts = segment_starts(segments, transition_s);
    let mut events = String::new();
    let mut total = 0usize;
    if danmaku {
        for (index, segment) in segments.iter().enumerate() {
            if let Some(offset) = starts.get(index) {
                let (part, count) = danmaku_events(
                    session,
                    cid,
                    width as u32,
                    height as u32,
                    segment,
                    *offset as f32,
                );
                events.push_str(&part);
                total += count;
            }
        }
    }
    // A short caption at each seam explains why the next segment was chosen.
    if segments.len() > 1 {
        let body_font = (height * 0.028).clamp(26.0, 40.0);
        for (index, segment) in segments.iter().enumerate().skip(1) {
            let reason = segment.title.trim();
            if reason.is_empty() {
                continue;
            }
            let Some(offset) = starts.get(index) else {
                continue;
            };
            let length = (segment.end_s - segment.start_s).max(0.0);
            let start = offset + transition_s * 0.65;
            let end = (start + CAPTION_S).min(offset + length - 0.15);
            if end <= start + 0.6 {
                continue;
            }
            let mut clean: String = reason.chars().take(36).collect();
            if reason.chars().count() > 36 {
                clean.push('…');
            }
            let text = ass_text(&clean);
            if text.is_empty() {
                continue;
            }
            let _ = write!(
                events,
                "Dialogue: 0,{},{},Cap,,0,0,0,,{{\\an2\\pos({:.0},{:.0})\\fad(180,220)\\fs{:.0}\\c&H00C4D5E8&}}为什么转过来 · {{\\c&H00FFFFFF&}}{}\n",
                ass_time(start as f32),
                ass_time(end as f32),
                width * 0.5,
                height - 180.0,
                body_font,
                text
            );
            total += 1;
        }
    }
    if total == 0 {
        return Ok(None);
    }
    let file = "montage.ass".to_string();
    let header = format!(
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: {:.0}\n\
         PlayResY: {:.0}\n\
         WrapStyle: 2\n\
         ScaledBorderAndShadow: yes\n\
         \n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: DM,Microsoft YaHei,42,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1.2,0,7,0,0,0,1\n\
         Style: Cap,Microsoft YaHei,32,&H00FFFFFF,&H000000FF,&H9815110F,&H9815110F,0,0,0,0,100,100,0.4,0,3,10,0,2,80,80,54,1\n\
         \n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        width, height
    );
    std::fs::write(dir.join(&file), format!("{header}{events}"))?;
    Ok(Some(file))
}

fn ass_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text
        .replace('\r', " ")
        .replace('\n', " ")
        .chars()
        .take(80)
    {
        match ch {
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\\' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn ass_color(color: u32) -> String {
    let red = (color >> 16) & 0xff;
    let green = (color >> 8) & 0xff;
    let blue = color & 0xff;
    format!("&H00{blue:02X}{green:02X}{red:02X}&")
}

fn ass_outline(color: u32) -> &'static str {
    let red = (color >> 16) & 0xff;
    let green = (color >> 8) & 0xff;
    let blue = color & 0xff;
    if red + green + blue < 240 {
        "&H00FFFFFF&"
    } else {
        "&H00000000&"
    }
}

fn ass_time(seconds: f32) -> String {
    let cs = (seconds.max(0.0) * 100.0).round() as u64;
    let hours = cs / 360_000;
    let minutes = (cs / 6_000) % 60;
    let secs = (cs / 100) % 60;
    let centis = cs % 100;
    format!("{hours}:{minutes:02}:{secs:02}.{centis:02}")
}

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

fn combine(
    ffmpeg: &str,
    inputs: &[PathBuf],
    segments: &[MontageSegment],
    transition_s: f64,
    ass: Option<&str>,
    plan: RenderPlan,
    workdir: &Path,
    output: &Path,
    runner: &Arc<Runner>,
) -> Result<()> {
    let mut command = proc::command(ffmpeg);
    command.current_dir(workdir);
    command.args(["-y", "-hide_banner", "-loglevel", "error"]);
    for input in inputs {
        command.args(["-i", input.to_string_lossy().as_ref()]);
    }
    let mut filter = String::new();
    for index in 0..inputs.len() {
        filter.push_str(&format!(
            "[{index}:v]setpts=PTS-STARTPTS[v{index}];[{index}:a]asetpts=PTS-STARTPTS[a{index}];"
        ));
    }
    let mut video_chain = "v0".to_string();
    let mut audio_chain = "a0".to_string();
    let mut elapsed = segments.first().map(|item| item.end_s - item.start_s).unwrap_or(0.0);
    for index in 1..inputs.len() {
        let next_video = if index + 1 == inputs.len() {
            "vout".to_string()
        } else {
            format!("vx{index}")
        };
        let next_audio = if index + 1 == inputs.len() {
            "aout".to_string()
        } else {
            format!("ax{index}")
        };
        let offset = (elapsed - transition_s).max(0.0);
        filter.push_str(&format!(
            "[{video_chain}][v{index}]xfade=transition=fadeblack:duration={transition_s:.3}:offset={offset:.3}[{next_video}];"
        ));
        filter.push_str(&format!(
            "[{audio_chain}][a{index}]acrossfade=d={transition_s:.3}:c1=qsin:c2=qsin[{next_audio}];"
        ));
        video_chain = next_video;
        audio_chain = next_audio;
        elapsed += segments
            .get(index)
            .map(|item| item.end_s - item.start_s)
            .unwrap_or(0.0)
            - transition_s;
    }
    let mut video_final = video_chain.clone();
    // Enhancement runs at the source rate, before the blend pass: sharpening
    // 30 frames and then interpolating is much cheaper than sharpening 120.
    let enhance_filter = enhancement_filter(plan.enhance);
    if !enhance_filter.is_empty() {
        filter.push_str(&format!("[{video_final}]{enhance_filter}[venh];"));
        video_final = "venh".to_string();
    }
    if plan.target_fps > 0 {
        filter.push_str(&format!(
            "[{video_final}]framerate=fps={}:interp_start=0:interp_end=255:scene=100:flags=0[vfps];",
            plan.target_fps
        ));
        video_final = "vfps".to_string();
    }
    if let Some(ass) = ass {
        filter.push_str(&format!("[{video_final}]ass={ass}[vfinal];"));
        video_final = "vfinal".to_string();
    }
    let filter = filter.trim_end_matches(';').to_string();
    let vmap = format!("[{video_final}]");
    let amap = format!("[{audio_chain}]");
    command.args([
        "-filter_complex",
        &filter,
        "-map",
        &vmap,
        "-map",
        &amap,
    ]);
    if plan.target_fps > 0 {
        let fps_arg = plan.target_fps.to_string();
        command.args(["-r", &fps_arg]);
    }
    let output_fps = if plan.target_fps > 0 {
        plan.target_fps
    } else {
        plan.source_fps.round().clamp(24.0, 240.0) as u32
    };
    let mbps = montage_bitrate_mbps(plan.width, plan.height, output_fps);
    let bitrate = format!("{mbps:.0}M");
    let maxrate = format!("{:.0}M", mbps * 1.3);
    let bufsize = format!("{:.0}M", mbps * 2.0);
    let encoder = pick_encoder(ffmpeg);
    match encoder.as_str() {
        "h264_nvenc" => command.args([
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "24",
            "-b:v",
            &bitrate,
            "-maxrate",
            &maxrate,
            "-bufsize",
            &bufsize,
        ]),
        "h264_amf" => command.args([
            "-c:v",
            "h264_amf",
            "-quality",
            "speed",
            "-qp_i",
            "20",
            "-qp_p",
            "20",
        ]),
        "h264_qsv" => command.args([
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
            "-global_quality",
            "20",
        ]),
        _ => command.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-maxrate",
            &maxrate,
            "-bufsize",
            &bufsize,
        ]),
    };
    command.args([
        "-pix_fmt",
        "yuv420p",
        "-fps_mode",
        "cfr",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        "-shortest",
        output.to_string_lossy().as_ref(),
    ]);
    run_child(command, runner).with_context(|| format!("拼接混剪失败：{}", output.display()))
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
        std::thread::sleep(Duration::from_millis(80));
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

fn pick_encoder(ffmpeg: &str) -> String {
    static ENCODER: OnceLock<String> = OnceLock::new();
    ENCODER
        .get_or_init(|| {
            let output = proc::command(ffmpeg)
                .args(["-hide_banner", "-encoders"])
                .output();
            let text = output
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            if text.contains("h264_nvenc") {
                "h264_nvenc".to_string()
            } else if text.contains("h264_amf") {
                "h264_amf".to_string()
            } else if text.contains("h264_qsv") {
                "h264_qsv".to_string()
            } else {
                "libx264".to_string()
            }
        })
        .clone()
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

fn normalise_segments(segments: &[MontageSegment], bvid: &str) -> Result<Vec<MontageSegment>> {
    if bvid.trim().is_empty() {
        bail!("缺少视频 BV 号");
    }
    let mut out = Vec::new();
    let mut total = 0.0;
    for segment in segments.iter().take(MAX_SEGMENTS) {
        let start = segment.start_s.max(0.0);
        let end = segment.end_s.max(start);
        let length = end - start;
        if length < MIN_SEGMENT_S {
            continue;
        }
        let length = length.min(MAX_TOTAL_S - total);
        if length < MIN_SEGMENT_S {
            break;
        }
        out.push(MontageSegment {
            start_s: start,
            end_s: start + length,
            title: segment.title.trim().to_string(),
        });
        total += length;
        if total >= MAX_TOTAL_S {
            break;
        }
    }
    if out.is_empty() {
        bail!("至少需要一段 1 秒以上的画面");
    }
    Ok(out)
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

    #[test]
    fn normalise_skips_short_ranges_and_caps_the_total() {
        let rows: Vec<MontageSegment> = (0..8)
            .map(|index| MontageSegment {
                start_s: index as f64 * 20.0,
                end_s: index as f64 * 20.0 + 20.0,
                title: String::new(),
            })
            .collect();
        let out = normalise_segments(&rows, "BV1XyWw6WEjb").expect("ranges");
        assert_eq!(out.len(), 5);
        let total: f64 = out.iter().map(|row| row.end_s - row.start_s).sum();
        assert!((total - MAX_TOTAL_S).abs() < 0.01);
        assert!((TRANSITION_S - 0.6).abs() < 0.001);

        let tiny = normalise_segments(
            &[MontageSegment {
                start_s: 2.0,
                end_s: 2.2,
                title: String::new(),
            }],
            "BV1XyWw6WEjb",
        );
        assert!(tiny.is_err());
    }

    #[test]
    fn transitions_overlap_on_the_output_timeline() {
        let rows = [
            MontageSegment { start_s: 10.0, end_s: 13.0, title: String::new() },
            MontageSegment { start_s: 30.0, end_s: 34.0, title: String::new() },
            MontageSegment { start_s: 50.0, end_s: 55.0, title: String::new() },
        ];
        let starts = segment_starts(&rows, 0.6);
        assert_eq!(starts.len(), 3);
        assert!((starts[0] - 0.0).abs() < 0.001);
        assert!((starts[1] - 2.4).abs() < 0.001);
        assert!((starts[2] - 5.8).abs() < 0.001);
    }

    #[test]
    fn montage_fps_follows_interpolation_settings() {
        let off = crate::settings::Settings { interp_mode: 0, interp_hz: 120, ..Default::default() };
        assert_eq!(montage_target_fps(&off, 30.0), 0);
        let on = crate::settings::Settings { interp_mode: 1, interp_hz: 120, ..Default::default() };
        assert_eq!(montage_target_fps(&on, 30.0), 120);
        assert_eq!(montage_target_fps(&on, 120.0), 0);
        let auto = crate::settings::Settings { interp_mode: 1, interp_hz: 0, ..Default::default() };
        assert_eq!(montage_target_fps(&auto, 30.0), 60);
    }

    #[test]
    fn enhancement_modes_map_to_ffmpeg_filters() {
        assert!(enhancement_filter(0).is_empty());
        assert!(enhancement_filter(1).contains("cas"));
        assert!(enhancement_filter(2).contains("unsharp"));
        assert!(enhancement_filter(9).is_empty());
    }

    #[test]
    fn bitrate_stays_sane_at_high_frame_rates() {
        let hd = montage_bitrate_mbps(1920, 1080, 120);
        assert!(hd > 15.0 && hd < 25.0);
        let uhd = montage_bitrate_mbps(3840, 2160, 120);
        assert!(uhd > 70.0 && uhd <= 90.0);
        let small = montage_bitrate_mbps(1280, 720, 120);
        assert!((small - 12.0).abs() < 0.01);
    }
}
