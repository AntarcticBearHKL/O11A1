//! Resolve what to play: a Bilibili `bvid`/`cid` pair or a direct media URL,
//! plus the size, duration, frame rate and CDN headers the decoder needs.

use std::process::Stdio;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};

use crate::format::fit_capped;
use crate::hwdecode;
use crate::proc;
use crate::{log, PlayerConfig};

/// Hard decoder ceiling even in 原始分辨率 mode. 8K tracks are downscaled so the
/// NV12 pipe and the GPU upload stay bounded; 4K passes through untouched.
const DECODE_MAX_W: u32 = 3840;
const DECODE_MAX_H: u32 = 2160;

/// Decode size budget for one resolve.
///
/// `按屏幕分辨率解码` on: follow the stream up to 4K but never above the
/// display's own height. off: the 1080p cap. The picture now stays on the GPU
/// for conversion/interpolation/enhancement, so the cap is about the NV12
/// pipe, upload bandwidth and CPU, not decode capability.
fn decode_cap(native_size: bool) -> (u32, u32) {
    if native_size {
        (DECODE_MAX_W, DECODE_MAX_H)
    } else {
        (1920, 1080)
    }
}

fn decode_cap_for() -> (u32, u32) {
    decode_cap(o11a1::settings::load().player_native_size)
}

/// One selectable DASH video representation, copied out of `PlayInfo` so the
/// player can rebuild the 画质 menu without holding the whole playurl response.
#[derive(Clone, Debug, Default)]
pub struct VideoTrackInfo {
    pub qn: i64,
    pub codecid: i64,
    pub width: u32,
    pub height: u32,
    pub frame_rate: f64,
    /// `1080P · AVC` style menu label.
    pub label: String,
}

/// One selectable DASH audio track.
#[derive(Clone, Debug, Default)]
pub struct AudioTrackInfo {
    pub bandwidth: u64,
    /// `192K (30280)` style menu label.
    pub label: String,
}

/// One 画质 row: every tier the video advertises, including the 大会员 tiers a
/// non-VIP response does not return a stream for (`locked = true`).
#[derive(Clone, Debug, Default)]
pub struct QualityTierInfo {
    pub qn: i64,
    pub label: String,
    pub detail: String,
    pub locked: bool,
    pub note: String,
}

/// Source-side description handed to the decoder/engine.
#[derive(Clone, Debug)]
pub struct MediaSource {
    pub title: String,
    pub bvid: Option<String>,
    pub cid: Option<u64>,
    pub video_url: String,
    pub audio_url: Option<String>,
    pub headers: Vec<(String, String)>,
    pub duration_ms: u64,
    /// Position the window should start at when the caller did not ask for an
    /// explicit one. Filled from local watch progress or the official history
    /// entry; `None` means start from zero. Page and quality switches ignore
    /// it.
    pub resume_ms: Option<u64>,
    /// Selected video/audio stream bitrates in bits per second (0 when a
    /// direct URL did not advertise one).
    pub video_bitrate: u64,
    pub audio_bitrate: u64,
    /// Native size as declared by the manifest/probe.
    pub source_width: u32,
    pub source_height: u32,
    /// The size the decode pipe is scaled to (source unless capped).
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub qn: i64,
    /// DASH `codecid` of the selected video track (7 AVC, 12 HEVC, 13 AV1).
    pub codecid: i64,
    /// Index into [`MediaSource::audio_tracks`] of the selected audio stream.
    pub audio_index: usize,
    pub qn_label: String,
    pub audio_label: String,
    pub codec: String,
    /// The GPU decoder every session for this source must use
    /// (`h264_cuvid`, ...). Empty only for the loading placeholder; a real
    /// source without one is refused before a window can open.
    pub hw_decoder: String,
    /// Every playable video representation returned by `playurl`.
    pub video_tracks: Vec<VideoTrackInfo>,
    /// Every playable DASH audio track, high→low bitrate.
    pub audio_tracks: Vec<AudioTrackInfo>,
    /// The upload's advertised tier list (locked 大会员 rows included).
    pub quality_tiers: Vec<QualityTierInfo>,
    pub remote: bool,
}

impl MediaSource {
    /// Whether this source exposes a Bilibili playurl menu (`false` for 直链).
    pub fn has_track_menu(&self) -> bool {
        !self.video_tracks.is_empty()
    }
    /// The stand-in source the window opens with while `resolve` runs on a
    /// worker thread. It has no URL, so the engine skips the decoder and paints
    /// the loading card until [`crate::DeferredOpen`] replaces it.
    pub(crate) fn placeholder(title: String, bvid: Option<String>, cid: Option<u64>) -> Self {
        Self {
            title,
            bvid,
            cid,
            video_url: String::new(),
            audio_url: None,
            headers: Vec::new(),
            duration_ms: 0,
            resume_ms: None,
            video_bitrate: 0,
            audio_bitrate: 0,
            source_width: 1280,
            source_height: 720,
            width: 1280,
            height: 720,
            fps: 30.0,
            qn: 0,
            codecid: 0,
            audio_index: 0,
            qn_label: String::new(),
            audio_label: String::new(),
            codec: String::new(),
            hw_decoder: String::new(),
            video_tracks: Vec::new(),
            audio_tracks: Vec::new(),
            quality_tiers: Vec::new(),
            remote: true,
        }
    }

    /// True for the stand-in used before the real source is resolved.
    pub(crate) fn is_placeholder(&self) -> bool {
        self.video_url.is_empty()
    }
}

/// Stable identity for the disk cache. Bilibili sources key by video/cid and
/// the exact selected representation, so the same episode opened again (or
/// prefetched from the queue) reuses one complete file. Direct remote URLs
/// fall back to a URL hash; a combined audio+video URL deliberately shares the
/// video key so the file is not downloaded twice.
pub fn media_cache_key(source: &MediaSource, audio: bool) -> Option<String> {
    if !source.remote || source.video_url.trim().is_empty() {
        return None;
    }
    let base = source
        .bvid
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| source.cid.map(|cid| format!("cid{cid}")));
    if let Some(base) = base {
        let cid = source.cid.unwrap_or(0);
        return Some(if audio {
            format!(
                "{base}-{cid}-a{}-{}",
                source.audio_index, source.audio_bitrate
            )
        } else {
            format!(
                "{base}-{cid}-v{}-{}-{}x{}",
                source.qn, source.codecid, source.width, source.height
            )
        });
    }
    let (url, tag) = if audio {
        match source.audio_url.as_deref() {
            Some(url) if url != source.video_url => (url, "a"),
            _ => (source.video_url.as_str(), "v"),
        }
    } else {
        (source.video_url.as_str(), "v")
    };
    Some(format!("url-{:016x}-{tag}", fnv1a(url.as_bytes())))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The resolved media plus the session that resolved it. `Player::open` hands
/// the session to the danmaku fetch thread, so the comment pass inherits the
/// same login/cookies instead of re-authenticating.
pub struct ResolvedSource {
    pub source: MediaSource,
    pub session: Option<std::sync::Arc<o11a1::bilibili::Session>>,
}

/// `BILI_PLAYER_URL` wins over everything (direct URL or local path). Otherwise
/// `BILI_OPEN_BVID` / `config.bvid` / the brief's default bvid is resolved
/// through `video_view` + `playurl`.
pub fn resolve(config: &PlayerConfig) -> Result<ResolvedSource> {
    let direct = std::env::var("BILI_PLAYER_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            config
                .direct_url
                .clone()
                .filter(|value| !value.trim().is_empty())
        });
    if let Some(url) = direct {
        return resolve_direct(url.trim(), config);
    }
    let bvid = std::env::var("BILI_OPEN_BVID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| config.bvid.clone().filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| "BV1mhxo6BEG4".to_string());
    resolve_bilibili(&bvid, config)
}

fn resolve_direct(url: &str, config: &PlayerConfig) -> Result<ResolvedSource> {
    let remote = !proc::is_local(url);
    let mut headers = Vec::new();
    if remote {
        headers = vec![
            (
                "User-Agent".to_string(),
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36".to_string(),
            ),
            ("Referer".to_string(), "https://www.bilibili.com/".to_string()),
        ];
    }
    let probe = ffprobe(url, &headers, remote);
    let (source_width, source_height, mut duration_ms, fps, codec_name) = match &probe {
        Some(probe) => (
            probe.width,
            probe.height,
            probe.duration_ms,
            probe.fps,
            probe.codec_name.clone(),
        ),
        None => (1280, 720, 0, 30.0, String::new()),
    };
    if duration_ms == 0 && config.start_ms > 0 {
        duration_ms = 0;
    }
    // GPU-only: the codec decides whether this source exists at all. An
    // unrecognised or unsupported codec is refused here, before a decoder
    // process is spawned, so nothing can silently fall back to the CPU.
    let hw_decoder = hwdecode::decoder_for_codec_name(&codec_name).ok_or_else(|| {
        anyhow!(
            "该视频编码不支持 GPU 硬解（{}）",
            if codec_name.trim().is_empty() {
                "无法探测编码"
            } else {
                codec_name.as_str()
            }
        )
    })?;
    let cap = decode_cap_for();
    let (width, height) = fit_capped(source_width, source_height, cap.0, cap.1);
    let title = if !config.title.trim().is_empty() {
        config.title.clone()
    } else {
        url.rsplit(['/', '\\'])
            .next()
            .unwrap_or("本地视频")
            .to_string()
    };
    log::line(&format!(
        "source direct url={}{} codec={} decoder={hw_decoder} size={}x{} -> {}x{} fps={:.3} duration_ms={} remote={}",
        if remote { "" } else { "(local) " },
        short_url(url),
        if codec_name.is_empty() { "-" } else { codec_name.as_str() },
        source_width,
        source_height,
        width,
        height,
        fps,
        duration_ms,
        remote
    ));
    Ok(ResolvedSource {
        source: MediaSource {
            title,
            bvid: None,
            cid: None,
            video_url: url.to_string(),
            audio_url: Some(
                config
                    .direct_audio_url
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| url.to_string()),
            ),
            headers,
            duration_ms,
            resume_ms: None,
            video_bitrate: 0,
            audio_bitrate: 0,
            source_width,
            source_height,
            width,
            height,
            fps,
            qn: 0,
            codecid: 0,
            audio_index: 0,
            qn_label: "直链".to_string(),
            audio_label: "直链".to_string(),
            codec: "自动".to_string(),
            hw_decoder: hw_decoder.to_string(),
            video_tracks: Vec::new(),
            audio_tracks: Vec::new(),
            quality_tiers: Vec::new(),
            remote,
        },
        session: None,
    })
}

fn resolve_bilibili(bvid: &str, config: &PlayerConfig) -> Result<ResolvedSource> {
    let runtime =
        o11a1::bilibili::shared_runtime().ok_or_else(|| anyhow!("network runtime unavailable"))?;
    let bvid_owned = bvid.to_string();
    let account = o11a1::accounts::load();
    let logged_in = account.is_some();
    let account_mid = account.as_ref().map(|account| account.mid).unwrap_or(0);
    let resolve_started = Instant::now();
    let resolved: Result<(MediaSource, Option<std::sync::Arc<o11a1::bilibili::Session>>)> = runtime.block_on(async move {
        use std::sync::Arc;
        use o11a1::bilibili::Session;
        let session_started = Instant::now();
        // The sidecar already built the login session for its own API calls.
        // Reuse it instead of repeating cookie/fingerprint round-trips here.
        let session = match o11a1::bilibili::shared_session(account_mid) {
            Some(session) => session,
            None => {
                let built = match &account {
                    Some(account) => Session::from_token(&o11a1::accounts::to_token(account)).await?,
                    None => Session::new().await?,
                };
                let built = Arc::new(built);
                o11a1::bilibili::set_shared_session(account_mid, built.clone());
                built
            }
        };
        // The sidecar warms this in the background. Wait for that same gate
        // here so a very fast first click cannot start playurl before the
        // ticket is installed; after the warm it is a pure cookie check.
        let _ = session.ensure_fingerprints().await;
        let session_ms = session_started.elapsed().as_millis();
        let parallel_started = Instant::now();
        // A feed card already knows the cid. Start video metadata and playurl
        // together in that case: the old path waited for video_view before even
        // asking for the stream, which added half a second to every click.
        let known_cid = config.cid.filter(|cid| *cid > 0);
        let view_fut = session.video_view(&bvid_owned);
        let play_fut = async {
            match known_cid {
                Some(cid) => Some(session.playurl(&bvid_owned, cid).await),
                None => None,
            }
        };
        let resume_fut = async {
            match known_cid {
                Some(cid) if config.start_ms == 0 && !config.is_live => {
                    // The final duration is re-checked after playurl, exactly
                    // like the sequential path; passing `0` here only means the
                    // hint is not known yet.
                    resume_position(&session, &bvid_owned, cid, 0, logged_in).await
                }
                _ => None,
            }
        };
        let (view_result, play_result, mut remote_resume_ms) =
            tokio::join!(view_fut, play_fut, resume_fut);
        let parallel_ms = parallel_started.elapsed().as_millis();
        let detail = match view_result {
            Ok(detail) => detail,
            Err(error) => {
                // Deleted/private videos already carry a viewer-facing message;
                // do not wrap them in the technical `video_view BV...` prefix.
                let text = format!("{error:#}");
                if text.contains("视频不存在")
                    || text.contains("视频不可见")
                    || text.starts_with("稿件")
                    || text.starts_with("仅 UP")
                {
                    return Err(error);
                }
                return Err(error).with_context(|| format!("video_view {bvid_owned}"));
            }
        };
        let cid = known_cid.unwrap_or(detail.cid as u64);
        let mut fallback_play_ms = 0;
        let info = match play_result {
            Some(result) => result.with_context(|| format!("playurl {bvid_owned} cid={cid}"))?,
            None => {
                let play_started = Instant::now();
                let result = session
                    .playurl(&bvid_owned, cid)
                    .await
                    .with_context(|| format!("playurl {bvid_owned} cid={cid}"))?;
                fallback_play_ms = play_started.elapsed().as_millis();
                result
            }
        };
        if known_cid.is_none() && config.start_ms == 0 && !config.is_live {
            remote_resume_ms = resume_position(
                &session,
                &bvid_owned,
                cid,
                detail.duration.saturating_mul(1000),
                logged_in,
            )
            .await;
        }
        log::line(&format!(
            "source timing bvid={bvid_owned} session_ms={session_ms} parallel_ms={parallel_ms} fallback_play_ms={fallback_play_ms} history_resume_ms={remote_resume_ms:?}"
        ));
        // GPU-only: keep exactly the representations NVDEC accepted in this
        // process. The quality menu and the selection both read this list, so
        // an unsupported stream can neither be shown nor switched to.
        let tracks = supported_tracks(&info);
        if tracks.is_empty() {
            bail!(
                "该视频没有 GPU 可硬解的流（{}）",
                unsupported_codec_summary(&info)
            );
        }
        // `0` means automatic: pick the most efficient codec the GPU can
        // decode at the chosen resolution. Defaulting to AVC made a 4K stream
        // 22.4 Mbit/s when the HEVC representation of the same 4K picture is
        // 10.3 Mbit/s and AV1 is 9.8 Mbit/s. At 4K that difference is the
        // difference between a cache that keeps up and one that does not.
        let requested_codec = config.quality_codecid.unwrap_or(0);
        // A durl-only response has one muxed stream and no qn/height matrix;
        // pick it directly instead of asking the DASH selectors for 1080P.
        let durl_only = tracks.iter().all(|track| track.codecid == 0);
        let track = if durl_only {
            tracks.first().copied()
        } else if let Some(height) = config.quality_height {
            preferred_height_track(&tracks, height, requested_codec, Some((&bvid_owned, cid)))
        } else {
            let requested_qn = config.quality_qn.unwrap_or(80);
            track_for_qn(&tracks, requested_qn, requested_codec, Some((&bvid_owned, cid)))
                .or_else(|| {
                    track_for_qn(
                        &tracks,
                        info.default_qn,
                        requested_codec,
                        Some((&bvid_owned, cid)),
                    )
                })
                .or_else(|| tracks.first().copied())
        }
        .ok_or_else(|| anyhow!("playurl returned no supported video tracks"))?;
        let audio_index = match config.audio_index {
            Some(index) if index < info.audio_tracks.len() => index,
            _ => best_audio_index(&info),
        };
        let audio = info.audio_tracks.get(audio_index);
        // Bilibili returns one primary URL plus backup mirrors for the same
        // signature. Use a host the process already measured, but never block
        // the first frame on a network probe: a cold cache keeps the primary
        // and the cache retries/proxies if that edge is unhealthy.
        let video_backups: Vec<String> = track.urls.iter().skip(1).cloned().collect();
        let video_url = session
            .cached_choice(&track.url, &video_backups)
            .map(|choice| choice.url)
            .unwrap_or_else(|| track.url.clone());
        let audio_url = match audio {
            Some(track) => {
                let backups: Vec<String> = track.urls.iter().skip(1).cloned().collect();
                Some(
                    session
                        .cached_choice(&track.url, &backups)
                        .map(|choice| choice.url)
                        .unwrap_or_else(|| track.url.clone()),
                )
            }
            None => None,
        };
        let headers = session.media_headers();
        let duration_ms = if info.duration > 0 {
            info.duration * 1000
        } else {
            detail.duration * 1000
        };
        let title = if !config.title.trim().is_empty() {
            config.title.clone()
        } else {
            detail.title.clone()
        };
        let mut source_width = track.width;
        let mut source_height = track.height;
        let mut fps = track.frame_rate;
        let mut duration_ms = duration_ms;
        // A durl-only response has no codec metadata; the same probe that
        // fills the missing size also names the muxed stream's codec.
        let mut probed_codec = String::new();
        if source_width == 0 || source_height == 0 {
            if let Some(probe) = ffprobe(&video_url, &headers, true) {
                source_width = probe.width;
                source_height = probe.height;
                if fps <= 0.0 || !fps.is_finite() {
                    fps = probe.fps;
                }
                if duration_ms == 0 {
                    duration_ms = probe.duration_ms;
                }
                probed_codec = probe.codec_name;
            }
        }
        if !(fps.is_finite() && fps > 1.0) {
            fps = 30.0;
        }
        let (hw_decoder, resolved_codecid) = decoder_for_track(track, &probed_codec)?;
        // The duration is only final after `playurl`; re-check the hint with
        // the real duration so a finished video is not resumed into its end.
        let resume_ms =
            remote_resume_ms.and_then(|position| crate::watch::usable_resume(position, duration_ms));
        let cap = decode_cap_for();
        let (width, height) = fit_capped(source_width, source_height, cap.0, cap.1);
        let video_tracks = video_track_infos(&tracks, resolved_codecid);
        let audio_tracks = audio_track_infos(&info);
        let quality_tiers = quality_tier_infos(&bvid_owned, cid);
        log::line(&format!(
            "source bilibili bvid={} cid={cid} login={} title={:?} qn={} codec={} decoder={} size={}x{} -> {}x{} fps={:.3} duration_ms={} resume_ms={} audio={} audio_index={} tracks={} tiers={} headers={}",
            bvid_owned,
            u8::from(logged_in),
            title,
            track.id,
            o11a1::bilibili::codec_label(resolved_codecid),
            hw_decoder,
            source_width,
            source_height,
            width,
            height,
            fps,
            duration_ms,
            resume_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string()),
            audio
                .map(|track| format!("{}/{}", track.id, track.bandwidth))
                .unwrap_or_else(|| "-".to_string()),
            audio_index,
            video_tracks.len(),
            quality_tiers.len(),
            headers.len()
        ));
        Ok((
            MediaSource {
                title,
                bvid: Some(bvid_owned.clone()),
                cid: Some(cid),
                video_url,
                audio_url,
                headers,
                duration_ms,
                resume_ms,
                video_bitrate: track.bandwidth,
                audio_bitrate: audio.map(|track| track.bandwidth).unwrap_or(0),
                source_width,
                source_height,
                width,
                height,
                fps,
                qn: track.id,
                codecid: resolved_codecid,
                audio_index,
                qn_label: o11a1::bilibili::qn_label(track.id).to_string(),
                audio_label: audio
                    .map(|track| audio_menu_label(track.id, track.bandwidth, track.vip))
                    .unwrap_or_else(|| "无音轨".to_string()),
                codec: o11a1::bilibili::codec_label(resolved_codecid).to_string(),
                hw_decoder: hw_decoder.to_string(),
                video_tracks,
                audio_tracks,
                quality_tiers,
                remote: true,
            },
            Some(session),
        ))
    });
    let (source, session) = resolved?;
    log::line(&format!(
        "source resolve total bvid={bvid} elapsed_ms={}",
        resolve_started.elapsed().as_millis()
    ));
    Ok(ResolvedSource { source, session })
}

/// Start position for a video with watch history: this install's own progress
/// first, then Bilibili's history endpoint for a video it has never played.
/// Both use the shared 3 s / 5 s rule from [`crate::watch`].
async fn resume_position(
    session: &o11a1::bilibili::Session,
    bvid: &str,
    cid: u64,
    duration_ms: u64,
    logged_in: bool,
) -> Option<u64> {
    if let Some(position_ms) = crate::watch::lookup(bvid, cid, duration_ms) {
        log::line(&format!(
            "resume local bvid={bvid} cid={cid} position_ms={position_ms}"
        ));
        return Some(position_ms);
    }
    if !logged_in {
        return None;
    }
    // The history cursor runs beside `playurl`, so a normal answer is free.
    // If it is slower than this, start at zero instead of holding the first
    // frame; the player can still resume from its own local progress file.
    let history = match tokio::time::timeout(
        std::time::Duration::from_millis(800),
        session.history(0, 0, ""),
    )
    .await
    {
        Ok(Ok(page)) => page,
        Ok(Err(error)) => {
            log::line(&format!(
                "resume history failed bvid={bvid} cid={cid} err={error:#}"
            ));
            return None;
        }
        Err(_) => {
            log::line(&format!("resume history timeout bvid={bvid} cid={cid}"));
            return None;
        }
    };
    // A multi-part entry is only valid for the exact part it stopped on.
    // Rows without a cid are older single-part entries, where page 1 is the
    // only part the progress can belong to.
    let item = history
        .items
        .iter()
        .find(|item| item.bvid == bvid && item.cid == cid)
        .or_else(|| {
            history
                .items
                .iter()
                .find(|item| item.bvid == bvid && item.cid == 0 && item.page <= 1)
        })?;
    let position_ms = u64::try_from(item.progress.max(0))
        .ok()?
        .saturating_mul(1000);
    let position_ms = crate::watch::usable_resume(position_ms, duration_ms)?;
    log::line(&format!(
        "resume history bvid={bvid} cid={cid} page={} progress_ms={position_ms}",
        item.page
    ));
    Some(position_ms)
}

struct ProbeInfo {
    width: u32,
    height: u32,
    fps: f64,
    duration_ms: u64,
    /// ffprobe `codec_name` (`h264`, `hevc`, `av1`, `vp9`). Empty when the
    /// probe could not read it.
    codec_name: String,
}

/// The DASH audio track the initial open prefers: highest-bitrate non-VIP
/// stream, then the first non-VIP one, then whatever is left.
pub(crate) fn best_audio_index(info: &o11a1::bilibili::PlayInfo) -> usize {
    info.audio_tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| !track.vip && !track.dolby && !track.hi_res)
        .max_by_key(|(_, track)| track.bandwidth)
        .or_else(|| {
            info.audio_tracks
                .iter()
                .enumerate()
                .filter(|(_, track)| !track.vip)
                .max_by_key(|(_, track)| track.bandwidth)
        })
        .or_else(|| info.audio_tracks.iter().enumerate().next())
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn audio_menu_label(id: i64, bandwidth: u64, vip: bool) -> String {
    format!(
        "{} · {} kbps{}",
        o11a1::bilibili::audio_label(id, bandwidth),
        bandwidth / 1000,
        if vip { " · 大会员" } else { "" }
    )
}

fn preferred_height_track<'a>(
    tracks: &[&'a o11a1::bilibili::VideoTrack],
    height: u32,
    codec: i64,
    cache_base: Option<(&str, u64)>,
) -> Option<&'a o11a1::bilibili::VideoTrack> {
    if tracks.is_empty() {
        return None;
    }
    // `0` means the highest resolution the GPU accepted. Otherwise take the
    // highest row at or below the requested height, and fall back to the
    // smallest row when the request is below every stream.
    let chosen_height = if height == 0 {
        tracks.iter().map(|track| track.height).max()?
    } else {
        tracks
            .iter()
            .filter(|track| track.height <= height)
            .map(|track| track.height)
            .max()
            .or_else(|| tracks.iter().map(|track| track.height).min())?
    };
    let at_height = tracks.iter().filter(|track| track.height == chosen_height);
    if codec != 0 {
        if let Some(track) = at_height
            .clone()
            .filter(|track| track.codecid == codec)
            .max_by_key(|track| track.bandwidth)
        {
            return Some(*track);
        }
        // The requested codec is not available at this height; use the
        // automatic choice rather than dropping to a lower resolution.
    } else if let Some((bvid, cid)) = cache_base {
        // Reuse an already complete cache at this resolution before starting
        // a fresh download for a different codec. This keeps a video the user
        // already watched (possibly the old AVC cache) instant on upgrade,
        // while new videos still prefer the half-bitrate HEVC stream.
        for codecid in [13, 12, 7] {
            if let Some(track) = at_height.clone().find(|track| {
                track.codecid == codecid
                    && crate::mediacache::is_complete_key(&track_cache_key(
                        bvid, cid, track,
                    ))
            }) {
                return Some(track);
            }
        }
    }
    at_height
        .min_by_key(|track| (auto_codec_rank(track.codecid), track.bandwidth))
        .copied()
}

fn track_cache_key(bvid: &str, cid: u64, track: &o11a1::bilibili::VideoTrack) -> String {
    format!(
        "{bvid}-{cid}-v{}-{}-{}x{}",
        track.id, track.codecid, track.width, track.height
    )
}

/// AV1 first, then HEVC, then AVC. All three are hardware-decoded here; AV1's
/// 4K representation is usually the cheapest (about 6 Mbit/s for this source
/// versus 18 Mbit/s for AVC), which leaves the cache real headroom. A user who
/// explicitly picked a codec still wins over this order.
fn auto_codec_rank(codecid: i64) -> u8 {
    match codecid {
        13 => 0, // AV1
        12 => 1, // HEVC
        7 => 2,  // AVC
        _ => 3,
    }
}

/// The `PlayInfo::video_track_for` policy restricted to the streams this GPU
/// accepted: an explicit codec wins, otherwise the most efficient codec at
/// that quality (fewer stalls at the same picture).
fn track_for_qn<'a>(
    tracks: &[&'a o11a1::bilibili::VideoTrack],
    qn: i64,
    codec: i64,
    cache_base: Option<(&str, u64)>,
) -> Option<&'a o11a1::bilibili::VideoTrack> {
    if codec != 0 {
        if let Some(track) = tracks
            .iter()
            .filter(|track| track.id == qn && track.codecid == codec)
            .max_by_key(|track| track.bandwidth)
        {
            return Some(*track);
        }
    } else if let Some((bvid, cid)) = cache_base {
        let at_qn = tracks.iter().filter(|track| track.id == qn);
        for codecid in [13, 12, 7] {
            if let Some(track) = at_qn.clone().find(|track| {
                track.codecid == codecid
                    && crate::mediacache::is_complete_key(&track_cache_key(
                        bvid, cid, track,
                    ))
            }) {
                return Some(track);
            }
        }
    }
    tracks
        .iter()
        .filter(|track| track.id == qn)
        .min_by_key(|track| (auto_codec_rank(track.codecid), track.bandwidth))
        .copied()
}

/// Every playurl representation whose codec NVDEC accepted in this process.
fn supported_tracks(info: &o11a1::bilibili::PlayInfo) -> Vec<&o11a1::bilibili::VideoTrack> {
    hwdecode::prewarm(info.video_tracks.iter().map(|track| track.codecid));
    info.video_tracks
        .iter()
        // `codecid == 0` is the single muxed durl MP4/FLV some videos still
        // return (no DASH). It is probed after its URL is chosen instead of
        // being rejected as an unknown GPU codec.
        .filter(|track| track.codecid == 0 || hwdecode::supports_codecid(track.codecid))
        .collect()
}

/// `AVC/HEVC/AV1` list for the "nothing is decodable" error message.
fn unsupported_codec_summary(info: &o11a1::bilibili::PlayInfo) -> String {
    let mut labels: Vec<&str> = Vec::new();
    for track in &info.video_tracks {
        let label = o11a1::bilibili::codec_label(track.codecid);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    if labels.is_empty() {
        "播放地址未返回视频流".to_string()
    } else {
        format!("{} 均无 GPU 硬解", labels.join("/"))
    }
}

/// Bilibili DASH `codecid` for an ffprobe `codec_name`; `0` when unknown.
fn codecid_for_codec_name(name: &str) -> i64 {
    match name.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => 7,
        "hevc" | "h265" => 12,
        "av1" | "av01" => 13,
        "vp9" => 14,
        _ => 0,
    }
}

/// `AVC` / `HEVC` / `AV1` / `VP9` for a durl probe result.
fn codec_name_label(name: &str) -> &'static str {
    match codecid_for_codec_name(name) {
        7 => "AVC",
        12 => "HEVC",
        13 => "AV1",
        14 => "VP9",
        _ => "未知",
    }
}

/// The GPU decoder and effective DASH codecid for one selected track. A
/// durl-only response reports `codecid = 0`, so its real codec comes from the
/// ffprobe pass (`probed_codec`) instead of the track list.
fn decoder_for_track(
    track: &o11a1::bilibili::VideoTrack,
    probed_codec: &str,
) -> Result<(&'static str, i64)> {
    if track.codecid == 0 {
        let decoder = hwdecode::decoder_for_codec_name(probed_codec).ok_or_else(|| {
            anyhow!(
                "无法识别该视频的直链编码（{}），无法启用 GPU 硬解",
                if probed_codec.trim().is_empty() {
                    "探测失败"
                } else {
                    probed_codec
                }
            )
        })?;
        if !hwdecode::supports(decoder) {
            bail!(
                "该视频的 {} 直链流在当前 GPU 上无法硬解",
                codec_name_label(probed_codec)
            );
        }
        Ok((decoder, codecid_for_codec_name(probed_codec)))
    } else {
        let decoder = hwdecode::decoder_for_codecid(track.codecid)
            .ok_or_else(|| anyhow!("codec {} has no GPU decoder", track.codecid))?;
        Ok((decoder, track.codecid))
    }
}

fn video_track_infos(
    tracks: &[&o11a1::bilibili::VideoTrack],
    durl_codecid: i64,
) -> Vec<VideoTrackInfo> {
    tracks
        .iter()
        .map(|track| {
            let codecid = if track.codecid == 0 && durl_codecid != 0 {
                durl_codecid
            } else {
                track.codecid
            };
            VideoTrackInfo {
                qn: track.id,
                codecid,
                width: track.width,
                height: track.height,
                frame_rate: track.frame_rate,
                label: format!(
                    "{} · {}",
                    o11a1::bilibili::qn_label(track.id),
                    o11a1::bilibili::codec_label(codecid)
                ),
            }
        })
        .collect()
}

fn audio_track_infos(info: &o11a1::bilibili::PlayInfo) -> Vec<AudioTrackInfo> {
    info.audio_tracks
        .iter()
        .map(|track| AudioTrackInfo {
            bandwidth: track.bandwidth,
            label: audio_menu_label(track.id, track.bandwidth, track.vip),
        })
        .collect()
}

fn quality_tier_infos(bvid: &str, cid: u64) -> Vec<QualityTierInfo> {
    o11a1::bilibili::quality_tiers_for(bvid, cid)
        .unwrap_or_default()
        .into_iter()
        .map(|tier| {
            let note = tier.note().to_string();
            QualityTierInfo {
                qn: tier.qn,
                label: tier.label,
                detail: tier.detail,
                locked: tier.locked,
                note,
            }
        })
        .collect()
}

/// What a 画质/音轨 menu selection asks playurl for.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackRequest {
    pub qn: i64,
    pub codecid: i64,
    /// `Some` is strict (音轨): an unavailable index is an error. `None` lets a
    /// 画质 switch keep the best non-VIP audio the new response offers.
    pub audio_index: Option<usize>,
}

impl TrackRequest {
    pub fn quality(qn: i64, codecid: i64) -> Self {
        Self {
            qn,
            codecid,
            audio_index: None,
        }
    }

    pub fn audio(index: usize) -> Self {
        Self {
            qn: 0,
            codecid: 0,
            audio_index: Some(index),
        }
    }
}

/// Re-resolve playurl on the shared session for one menu selection.
///
/// Runs on the caller's background thread; the returned source is applied by
/// the player thread without ever blocking the presentation loop. `qn = 0`
/// keeps the currently playing quality (the 音轨 path), and a strict codec
/// match is required so a 大会员-only row cannot silently fall back to 1080P.
pub fn resolve_track_switch(
    session: &o11a1::bilibili::Session,
    bvid: &str,
    cid: u64,
    title: &str,
    current_qn: i64,
    current_codecid: i64,
    request: TrackRequest,
    fallback_duration_ms: u64,
) -> Result<MediaSource> {
    let runtime =
        o11a1::bilibili::shared_runtime().ok_or_else(|| anyhow!("network runtime unavailable"))?;
    let info = runtime
        .block_on(session.playurl(bvid, cid))
        .with_context(|| format!("playurl {bvid} cid={cid}"))?;
    let wanted_qn = if request.qn > 0 {
        request.qn
    } else {
        current_qn
    };
    let wanted_codecid = if request.qn > 0 {
        request.codecid
    } else {
        current_codecid
    };
    // GPU-only: the menu only ever shows supported rows, but the response is
    // re-resolved here, so filter again before choosing.
    let tracks = supported_tracks(&info);
    // A durl-only response has one muxed stream at `qn = 0`; every quality
    // switch and audio switch resolves to that same stream.
    let track = if tracks.iter().all(|track| track.codecid == 0) {
        tracks.first().copied()
    } else {
        tracks
            .iter()
            .filter(|track| {
                track.id == wanted_qn && (wanted_codecid == 0 || track.codecid == wanted_codecid)
            })
            .max_by_key(|track| track.bandwidth)
            .or_else(|| {
                // 音轨-only switch: keep the exact current representation.
                tracks
                    .iter()
                    .filter(|track| track.id == current_qn && track.codecid == current_codecid)
                    .max_by_key(|track| track.bandwidth)
            })
            .copied()
    }
    .ok_or_else(|| {
        anyhow!(
            "该画质不可用或没有 GPU 硬解（{} · {}）",
            o11a1::bilibili::qn_label(wanted_qn),
            o11a1::bilibili::codec_label(wanted_codecid)
        )
    })?;
    let audio_index = match request.audio_index {
        Some(index) if index < info.audio_tracks.len() => index,
        Some(_) => bail!("该音轨不可用（可能需要大会员）"),
        None => best_audio_index(&info),
    };
    let audio = info.audio_tracks.get(audio_index);
    let mut source_width = track.width;
    let mut source_height = track.height;
    let mut fps = track.frame_rate;
    let headers = session.media_headers();
    let mut probed_codec = String::new();
    if source_width == 0 || source_height == 0 {
        if let Some(probe) = ffprobe(&track.url, &headers, true) {
            source_width = probe.width;
            source_height = probe.height;
            if fps <= 0.0 || !fps.is_finite() {
                fps = probe.fps;
            }
            probed_codec = probe.codec_name;
        }
    }
    if !(fps.is_finite() && fps > 1.0) {
        fps = 30.0;
    }
    let (hw_decoder, resolved_codecid) = decoder_for_track(track, &probed_codec)?;
    let cap = decode_cap_for();
    let (width, height) = fit_capped(source_width, source_height, cap.0, cap.1);
    let duration_ms = if info.duration > 0 {
        info.duration * 1000
    } else {
        fallback_duration_ms
    };
    let source = MediaSource {
        title: title.to_string(),
        bvid: Some(bvid.to_string()),
        cid: Some(cid),
        video_url: track.url.clone(),
        audio_url: audio.map(|track| track.url.clone()),
        headers,
        duration_ms,
        // A quality switch continues from the live position, never from the
        // stored resume point.
        resume_ms: None,
        video_bitrate: track.bandwidth,
        audio_bitrate: audio.map(|track| track.bandwidth).unwrap_or(0),
        source_width,
        source_height,
        width,
        height,
        fps,
        qn: track.id,
        codecid: resolved_codecid,
        audio_index,
        qn_label: o11a1::bilibili::qn_label(track.id).to_string(),
        audio_label: audio
            .map(|track| audio_menu_label(track.id, track.bandwidth, track.vip))
            .unwrap_or_else(|| "无音轨".to_string()),
        codec: o11a1::bilibili::codec_label(resolved_codecid).to_string(),
        hw_decoder: hw_decoder.to_string(),
        video_tracks: video_track_infos(&tracks, resolved_codecid),
        audio_tracks: audio_track_infos(&info),
        quality_tiers: quality_tier_infos(bvid, cid),
        remote: true,
    };
    log::line(&format!(
        "source track switch bvid={bvid} cid={cid} qn={} codec={} audio_index={} audio={} size={}x{} -> {}x{} fps={:.3} duration_ms={}",
        source.qn,
        source.codec,
        source.audio_index,
        source.audio_label,
        source.source_width,
        source.source_height,
        source.width,
        source.height,
        source.fps,
        source.duration_ms
    ));
    Ok(source)
}

/// Best-effort ffprobe; a missing probe is not fatal (the manifest usually
/// already told us the size, and 720p is a safe fallback).
fn ffprobe(url: &str, headers: &[(String, String)], remote: bool) -> Option<ProbeInfo> {
    let mut command = proc::command("ffprobe.exe");
    command
        .arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("stream=codec_name,width,height,avg_frame_rate")
        .arg("-of")
        .arg("csv=p=0");
    if remote {
        let text = proc::header_string(headers);
        if !text.is_empty() {
            command.arg("-headers").arg(text);
        }
    }
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().find(|line| !line.trim().is_empty())?;
    let parts: Vec<&str> = first.trim().split(',').collect();
    let codec_name = parts.first()?.trim().to_string();
    let width: u32 = parts.get(1)?.trim().parse().ok()?;
    let height: u32 = parts.get(2)?.trim().parse().ok()?;
    let fps = parts
        .get(3)
        .and_then(|value| {
            let (num, den) = value.split_once('/')?;
            let num: f64 = num.parse().ok()?;
            let den: f64 = den.parse().ok()?;
            (den > 0.0).then_some(num / den)
        })
        .unwrap_or(30.0);
    // A second, tiny call for the container duration. `N/A` (live/fragmented)
    // is "unknown", never zero-duration evidence.
    let mut duration_command = proc::command("ffprobe.exe");
    duration_command
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("format=duration")
        .arg("-of")
        .arg("default=noprint_wrappers=1:nokey=1");
    if remote {
        let text = proc::header_string(headers);
        if !text.is_empty() {
            duration_command.arg("-headers").arg(text);
        }
    }
    duration_command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let duration_ms = duration_command
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(|seconds| (seconds * 1000.0).round() as u64)
        })
        .unwrap_or(0);
    Some(ProbeInfo {
        width: width.max(2),
        height: height.max(2),
        fps: if fps.is_finite() && fps > 1.0 {
            fps
        } else {
            30.0
        },
        duration_ms,
        codec_name,
    })
}

fn short_url(url: &str) -> String {
    if url.len() <= 96 {
        return url.to_string();
    }
    format!("{}…", &url[..96])
}

#[cfg(test)]
mod tests {
    use super::*;
    use o11a1::bilibili::{AudioTrack, PlayInfo};

    fn audio(id: i64, bandwidth: u64, vip: bool, hi_res: bool) -> AudioTrack {
        AudioTrack {
            id,
            bandwidth,
            url: format!("https://example.invalid/{id}"),
            urls: Vec::new(),
            vip,
            dolby: false,
            hi_res,
        }
    }

    fn play_info(audio_tracks: Vec<AudioTrack>) -> PlayInfo {
        PlayInfo {
            video_tracks: Vec::new(),
            qualities: Vec::new(),
            default_qn: 80,
            audio_tracks,
            duration: 0,
        }
    }

    #[test]
    fn best_audio_skips_vip_and_prefers_the_highest_bitrate() {
        let info = play_info(vec![
            audio(30216, 64_000, false, false),
            audio(30280, 192_000, false, false),
            audio(30251, 1_500_000, true, true),
        ]);
        assert_eq!(best_audio_index(&info), 1);
    }

    #[test]
    fn all_vip_audio_still_selects_the_first_stream() {
        let info = play_info(vec![
            audio(30250, 448_000, true, false),
            audio(30251, 1_500_000, true, true),
        ]);
        assert_eq!(best_audio_index(&info), 0);
        assert_eq!(best_audio_index(&play_info(vec![])), 0);
    }

    #[test]
    fn track_requests_are_strict_only_for_audio() {
        let quality = TrackRequest::quality(116, 12);
        assert_eq!(quality.qn, 116);
        assert_eq!(quality.codecid, 12);
        assert_eq!(quality.audio_index, None);
        let audio = TrackRequest::audio(2);
        assert_eq!(audio.qn, 0);
        assert_eq!(audio.audio_index, Some(2));
    }
}
