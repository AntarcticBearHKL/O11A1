//! 赛博松树: cut the current media source with the bundled FFmpeg and show a
//! native save dialog after the encode finishes.

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Controls::Dialogs::{
    GetSaveFileNameW, OPENFILENAMEW, OFN_EXPLORER, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindow, IsWindowVisible, SetForegroundWindow, SetWindowPos,
    GW_OWNER, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
};

use crate::format::format_time;
use crate::proc;
use crate::source::MediaSource;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipMode {
    Mp4,
    Gif,
}

impl ClipMode {
    pub fn extension(self) -> &'static str {
        match self {
            ClipMode::Mp4 => "mp4",
            ClipMode::Gif => "gif",
        }
    }
}

pub struct ClipRequest {
    pub title: String,
    pub bvid: Option<String>,
    pub video_url: String,
    pub audio_url: Option<String>,
    pub headers: Vec<(String, String)>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub mode: ClipMode,
    pub fps: u32,
}

pub enum ClipEvent {
    Progress(f32),
    Done(Result<PathBuf, String>),
}

pub struct ClipWorker {
    pub rx: Receiver<ClipEvent>,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl ClipWorker {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.child.lock() {
            if let Some(child) = slot.as_mut() {
                let _ = child.kill();
            }
        }
    }
}

/// One export running on a worker thread. Progress and the finished temp path
/// travel back to the engine tick; the save dialog stays on the UI thread.
pub fn start(request: ClipRequest) -> Result<ClipWorker> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let child = Arc::new(Mutex::new(None));
    let worker = ClipWorker {
        rx,
        cancel: cancel.clone(),
        child: child.clone(),
    };
    std::thread::Builder::new()
        .name("clip-export".into())
        .spawn(move || {
            let result = run(&request, &cancel, &child, &tx);
            let _ = tx.send(ClipEvent::Done(result));
        })
        .context("启动视频导出线程失败")?;
    Ok(worker)
}

fn run(
    request: &ClipRequest,
    cancel: &Arc<AtomicBool>,
    child: &Arc<Mutex<Option<Child>>>,
    tx: &Sender<ClipEvent>,
) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let temp = std::env::temp_dir().join(format!(
        "o11a1-clip-{stamp}.{}",
        request.mode.extension()
    ));
    let first = if request.mode == ClipMode::Mp4 {
        pick_encoder()
    } else {
        "gif"
    };
    crate::log::line(&format!(
        "clip export mode={:?} start_ms={} end_ms={} encoder={} source={}",
        request.mode,
        request.start_ms,
        request.end_ms,
        first,
        if request.video_url.starts_with("http://127.0.0.1")
            || !request.video_url.starts_with("http")
        {
            "cache"
        } else {
            "remote"
        }
    ));
    let result = run_once(request, first, cancel, child, tx, &temp);
    if request.mode == ClipMode::Mp4
        && result.is_err()
        && first != "libx264"
        && !cancel.load(Ordering::SeqCst)
    {
        crate::log::line(&format!("clip export fallback encoder=libx264 after={first}"));
        let _ = std::fs::remove_file(&temp);
        run_once(request, "libx264", cancel, child, tx, &temp)
    } else {
        result
    }
    .map_err(|error| error.to_string())?;
    Ok(temp)
}

fn run_once(
    request: &ClipRequest,
    encoder: &'static str,
    cancel: &Arc<AtomicBool>,
    child_slot: &Arc<Mutex<Option<Child>>>,
    tx: &Sender<ClipEvent>,
    temp: &Path,
) -> Result<()> {
    let duration_ms = request.end_ms.saturating_sub(request.start_ms).max(100);
    let duration_s = duration_ms as f64 / 1000.0;
    let start_s = request.start_ms as f64 / 1000.0;
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-progress".to_string(),
        "pipe:1".to_string(),
        "-nostats".to_string(),
        "-ss".to_string(),
        format!("{start_s:.3}"),
        // Input-side duration: keeps palettegen from reading the whole
        // remaining movie when only a short GIF was requested.
        "-t".to_string(),
        format!("{duration_s:.3}"),
    ];
    args.extend(input_header_args(&request.video_url, &request.headers));
    args.push("-i".to_string());
    args.push(request.video_url.clone());
    if request.mode == ClipMode::Gif {
        args.extend([
            "-vf".to_string(),
            format!(
                "fps={},scale=640:-2:flags=lanczos,format=rgb24,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,split[s0][s1];[s0]palettegen=max_colors=256:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=5",
                request.fps.clamp(1, 30)
            ),
            "-loop".to_string(),
            "0".to_string(),
        ]);
    } else {
        if let Some(audio) = request.audio_url.as_ref() {
            args.extend([
                "-ss".to_string(),
                format!("{start_s:.3}"),
                "-t".to_string(),
                format!("{duration_s:.3}"),
            ]);
            args.extend(input_header_args(audio, &request.headers));
            args.extend(["-i".to_string(), audio.clone()]);
            args.extend([
                "-map".to_string(),
                "0:v:0".to_string(),
                "-map".to_string(),
                "1:a:0".to_string(),
            ]);
        } else {
            args.extend(["-map".to_string(), "0:v:0".to_string()]);
        }
        args.extend(video_codec_args(encoder));
        args.extend([
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
        ]);
        if request.audio_url.is_some() {
            args.extend([
                "-c:a".to_string(),
                "aac".to_string(),
                "-b:a".to_string(),
                "192k".to_string(),
            ]);
        }
        args.extend([
            "-movflags".to_string(),
            "+faststart".to_string(),
        ]);
    }
    args.push(temp.to_string_lossy().to_string());

    let mut command = proc::command("ffmpeg.exe");
    command
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("启动 FFmpeg 失败")?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if let Ok(mut slot) = child_slot.lock() {
        *slot = Some(child);
    }

    let progress_tx = tx.clone();
    let progress_thread = stdout.map(|stdout| {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let Some(value) = line.strip_prefix("out_time_us=") else {
                    continue;
                };
                let Ok(micros) = value.trim().parse::<u64>() else {
                    continue;
                };
                let percent = ((micros as f64 / 1_000.0) / duration_ms as f64 * 100.0)
                    .clamp(0.0, 99.0) as f32;
                let _ = progress_tx.send(ClipEvent::Progress(percent));
            }
        })
    });
    let error_thread = stderr.map(|mut stderr| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });

    let mut status = None;
    loop {
        let current = child_slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.as_mut().and_then(|child| child.try_wait().ok().flatten()));
        if current.is_some() {
            status = current;
            break;
        }
        if cancel.load(Ordering::SeqCst) {
            if let Ok(mut slot) = child_slot.lock() {
                if let Some(child) = slot.as_mut() {
                    let _ = child.kill();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(45));
    }
    if let Ok(mut slot) = child_slot.lock() {
        let _ = slot.take();
    }
    if let Some(thread) = progress_thread {
        let _ = thread.join();
    }
    let stderr_text = error_thread
        .and_then(|thread| thread.join().ok())
        .unwrap_or_default();
    if cancel.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(temp);
        bail!("已取消");
    }
    let status = status.unwrap_or_default();
    if !status.success() {
        let _ = std::fs::remove_file(temp);
        let detail = stderr_text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        bail!(if detail.is_empty() {
            format!("FFmpeg 退出码 {:?}", status.code())
        } else {
            detail
        });
    }
    let _ = tx.send(ClipEvent::Progress(100.0));
    Ok(())
}

fn input_header_args(url: &str, headers: &[(String, String)]) -> Vec<String> {
    if url.starts_with("http://") || url.starts_with("https://") {
        header_args(headers)
    } else {
        Vec::new()
    }
}

fn header_args(headers: &[(String, String)]) -> Vec<String> {
    let user_agent = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.clone());
    let text = headers
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("user-agent"))
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    let mut args = Vec::new();
    if let Some(user_agent) = user_agent {
        args.push("-user_agent".to_string());
        args.push(user_agent);
    }
    if !text.is_empty() {
        args.push("-headers".to_string());
        args.push(text);
    }
    args
}

fn video_codec_args(encoder: &str) -> Vec<String> {
    match encoder {
        "h264_nvenc" => ["h264_nvenc", "p4", "20"]
            .iter()
            .enumerate()
            .flat_map(|(index, value)| {
                if index == 0 {
                    vec!["-c:v".to_string(), value.to_string()]
                } else if index == 1 {
                    vec!["-preset".to_string(), value.to_string()]
                } else {
                    vec![
                        "-cq".to_string(),
                        value.to_string(),
                        "-b:v".to_string(),
                        "0".to_string(),
                    ]
                }
            })
            .collect(),
        "h264_amf" => vec![
            "-c:v".to_string(),
            "h264_amf".to_string(),
            "-quality".to_string(),
            "speed".to_string(),
            "-qp_i".to_string(),
            "20".to_string(),
            "-qp_p".to_string(),
            "20".to_string(),
        ],
        "h264_qsv" => vec![
            "-c:v".to_string(),
            "h264_qsv".to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
            "-global_quality".to_string(),
            "20".to_string(),
        ],
        _ => vec![
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
            "-crf".to_string(),
            "20".to_string(),
        ],
    }
}

fn pick_encoder() -> &'static str {
    static ENCODER: OnceLock<String> = OnceLock::new();
    ENCODER
        .get_or_init(|| {
            let mut command = proc::command("ffmpeg.exe");
            command.args(["-hide_banner", "-encoders"]);
            let output = command.output();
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
        .as_str()
}

/// Prefer a local cache/file URL when this representation is already active or
/// complete; otherwise FFmpeg gets the original CDN URL.
pub fn source_urls(source: &MediaSource) -> (String, Option<String>) {
    let video = cache_url(source, false).unwrap_or_else(|| source.video_url.clone());
    let audio = if let Some(audio) = source.audio_url.as_ref() {
        cache_url(source, true).or_else(|| Some(audio.clone()))
    } else {
        None
    };
    (video, audio)
}

fn cache_url(source: &MediaSource, audio: bool) -> Option<String> {
    let key = crate::source::media_cache_key(source, audio)?;
    if crate::mediacache::progress(&key).is_none() && !crate::mediacache::is_complete_key(&key) {
        return None;
    }
    let url = if audio {
        source.audio_url.as_deref()?
    } else {
        &source.video_url
    };
    crate::mediacache::cached_url(url, &source.headers, &key)
}

pub fn preview_name(title: &str, start_ms: u64, end_ms: u64, mode: ClipMode) -> String {
    format!(
        "{}-{}-{}.{}",
        safe_name(title),
        format_time(start_ms).replace(':', "-"),
        format_time(end_ms).replace(':', "-"),
        mode.extension()
    )
}

pub fn save_temp(
    hwnd: HWND,
    temp: &Path,
    title: &str,
    bvid: Option<&str>,
    start_ms: u64,
    end_ms: u64,
    mode: ClipMode,
) -> Result<Option<PathBuf>> {
    let default_name = preview_name(title, start_ms, end_ms, mode);
    if let Ok(dir) = std::env::var("O11A1_CLIP_QA_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("创建测试导出目录 {} 失败", dir.display()))?;
        let path = dir.join(&default_name);
        std::fs::copy(temp, &path)
            .with_context(|| format!("保存到 {} 失败", path.display()))?;
        let _ = std::fs::remove_file(temp);
        return Ok(Some(path));
    }
    let Some(path) = save_dialog(hwnd, &default_name, mode) else {
        let _ = std::fs::remove_file(temp);
        return Ok(None);
    };
    std::fs::copy(temp, &path)
        .with_context(|| format!("保存到 {} 失败", path.display()))?;
    if !path.starts_with(o11a1::fishwatch::montage::amber_dir()) {
        match o11a1::fishwatch::montage::record_amber(
            &path,
            title,
            bvid,
            start_ms as f64 / 1000.0,
            end_ms as f64 / 1000.0,
        ) {
            Ok(lake) => crate::log::line(&format!(
                "clip amber added to lake path={}",
                lake.display()
            )),
            Err(error) => crate::log::line(&format!("clip amber lake copy failed err={error:#}")),
        }
    }
    let _ = std::fs::remove_file(temp);
    Ok(Some(path))
}

fn raise_save_dialog_when_ready(owner: HWND) {
    // The player is a layered, non-activating window; the common save dialog
    // can open behind the foreground app (or behind the player's own sidebar).
    // Raise it once it exists so the user actually sees where the file goes.
    let owner_raw = owner.0 as isize;
    std::thread::spawn(move || {
        let owner = HWND(owner_raw as *mut c_void);
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(50));
            let mut search = DialogSearch {
                owner,
                found: HWND(std::ptr::null_mut()),
            };
            unsafe {
                let _ = EnumWindows(
                    Some(find_save_dialog),
                    LPARAM(&mut search as *mut _ as isize),
                );
            }
            if !search.found.0.is_null() {
                unsafe {
                    let _ = SetWindowPos(
                        search.found,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    let _ = SetForegroundWindow(search.found);
                }
                crate::log::line("clip save dialog raised");
                return;
            }
        }
    });
}

struct DialogSearch {
    owner: HWND,
    found: HWND,
}

unsafe extern "system" fn find_save_dialog(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = unsafe { &mut *(lparam.0 as *mut DialogSearch) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let owner = match unsafe { GetWindow(hwnd, GW_OWNER) } {
        Ok(owner) => owner,
        Err(_) => return BOOL(1),
    };
    if owner != search.owner {
        return BOOL(1);
    }
    let mut class = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    if len > 0 && String::from_utf16_lossy(&class[..len as usize]) == "#32770" {
        search.found = hwnd;
        return BOOL(0);
    }
    BOOL(1)
}

fn save_dialog(hwnd: HWND, default_name: &str, mode: ClipMode) -> Option<PathBuf> {
    let filter: Vec<u16> = match mode {
        ClipMode::Gif => "GIF 动图\0*.gif\0所有文件\0*.*\0\0",
        ClipMode::Mp4 => "MP4 视频\0*.mp4\0所有文件\0*.*\0\0",
    }
    .encode_utf16()
    .collect();
    let extension: Vec<u16> = format!("{}\0", mode.extension()).encode_utf16().collect();
    let title: Vec<u16> = "保存赛博琥珀\0".encode_utf16().collect();
    let mut file: Vec<u16> = vec![0; 1024];
    for (index, value) in default_name.encode_utf16().take(file.len() - 1).enumerate() {
        file[index] = value;
    }
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrDefExt: PCWSTR(extension.as_ptr()),
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    raise_save_dialog_when_ready(hwnd);
    let accepted = unsafe { GetSaveFileNameW(&mut dialog).as_bool() };
    if !accepted {
        return None;
    }
    let end = file.iter().position(|value| *value == 0).unwrap_or(file.len());
    let value = String::from_utf16_lossy(&file[..end]);
    (!value.trim().is_empty()).then(|| PathBuf::from(value))
}

fn safe_name(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('_');
        } else {
            out.push(ch);
        }
        if out.chars().count() >= 72 {
            break;
        }
    }
    let out = out.trim();
    if out.is_empty() {
        "片段".to_string()
    } else {
        out.to_string()
    }
}
