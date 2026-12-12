//! The Direct2D/DirectWrite overlay: title, progress bar, controls and stats.
//!
//! Everything is drawn into the premultiplied UI swapchain on demand (a state
//! change, a resize, or 5 Hz for the clock readout) — never once per video
//! frame. The video layer underneath is a separate swapchain; DirectComposition
//! blends the two.

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F,
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN,
    D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Brush, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1Geometry, ID2D1GeometrySink,
    ID2D1Image, ID2D1PathGeometry1,
    ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_OPTIONS, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_BRUSH_PROPERTIES, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_LINE_JOIN_ROUND,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES1,
    D2D1_STROKE_TRANSFORM_TYPE_NORMAL, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_LINE_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM, DWRITE_PIXEL_GEOMETRY_RGB,
    DWRITE_RENDERING_MODE_GDI_CLASSIC,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN,
};
use windows::Win32::Graphics::Dxgi::{IDXGISurface, IDXGISwapChain1};
use windows::Win32::Graphics::Gdi::{
    AddFontResourceExW, RemoveFontResourceExW, FONT_RESOURCE_CHARACTERISTICS, FR_NOT_ENUM,
};
use windows_numerics::{Matrix3x2, Vector2};

use crate::enhance::EnhanceMode;
use crate::format::format_time;
use crate::gdi_text;
use crate::gpu::{present_ui, AspectMode, Gpu};
use crate::interp::InterpMode;

use crate::audiofx::FxSettings;

// ------------------------------------------------------------------ layout

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }
    pub fn height(&self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

/// Which right-strip page is showing.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarTab {
    #[default]
    Info = 0,
    Episodes = 1,
    Related = 2,
    Comments = 3,
    Performance = 4,
    Settings = 5,
    /// Legacy danmaku-history body; no longer a tab in the Rust strip.
    History = 6,
}

impl SidebarTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "信息",
            Self::Episodes => "选集",
            Self::Related => "相关",
            Self::Comments => "评论",
            Self::Performance => "性能",
            Self::Settings => "设置",
            Self::History => "历史",
        }
    }

    pub fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Episodes,
            2 => Self::Related,
            3 => Self::Comments,
            4 => Self::Performance,
            5 => Self::Settings,
            _ => Self::Info,
        }
    }

    /// Slot in the six-tab strip. The legacy history body belongs to 评论.
    pub fn tab_index(self) -> Option<usize> {
        match self {
            Self::Info => Some(0),
            Self::Episodes => Some(1),
            Self::Related => Some(2),
            Self::Comments | Self::History => Some(3),
            Self::Performance => Some(4),
            Self::Settings => Some(5),
        }
    }
}

/// The 设置 tab's rows, in draw/hit-test order.
pub const SETTINGS_ROWS: usize = 8;

/// Right-side 赛博松树 editor page. It is wider than the normal sidebar so
/// the timeline and option chips have room to breathe.
pub const CLIP_PAGE_W: f32 = 420.0;
pub const CLIP_RESOLUTIONS: [u32; 5] = [0, 2160, 1080, 720, 480];
pub const CLIP_FPS_OPTIONS: [u32; 4] = [24, 30, 60, 120];

pub fn clip_resolution_label(height: u32) -> &'static str {
    match height {
        0 => "原始",
        2160 => "2160P",
        1080 => "1080P",
        720 => "720P",
        480 => "480P",
        _ => "原始",
    }
}

/// Opening-quality choices. `0` means the highest stream the source has.
pub const DEFAULT_QUALITY_HEIGHTS: [u32; 7] = [0, 2160, 1440, 1080, 720, 480, 360];

pub fn quality_height_label(height: u32) -> &'static str {
    match height {
        0 => "最高",
        2160 => "2160P",
        1440 => "1440P",
        1080 => "1080P",
        720 => "720P",
        480 => "480P",
        360 => "360P",
        _ => "自定义",
    }
}

/// Inline 设置 menu metrics. The menu is part of the list flow: it starts at
/// the parent row's bottom, pushes every later row down by exactly this height
/// and uses the same row typography as the settings list.
pub const SETTINGS_MENU_ROW_H: f32 = 40.0;

pub fn settings_menu_height(scale: f32, count: usize) -> f32 {
    (4.0 + count as f32 * SETTINGS_MENU_ROW_H + 6.0) * scale.max(0.75)
}

/// Which 设置 submenu is open over the tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsMenu {
    /// Persistent opening-quality preference (highest / manual height).
    DefaultQuality,
    Quality,
    Audio,
    Interp,
    Enhance,
}

/// Focused text box in the 赛博松树 panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipFocus {
    #[default]
    None,
    Start,
    End,
    Fps,
}

/// One playable 画质 row in the open menu.
#[derive(Clone, Default)]
pub struct QualityRowUi {
    pub qn: i64,
    pub codecid: i64,
    pub label: String,
    pub detail: String,
    pub locked: bool,
    pub current: bool,
}

/// One 音轨 row in the open menu.
#[derive(Clone, Default)]
pub struct AudioRowUi {
    pub index: usize,
    pub label: String,
    pub detail: String,
    pub current: bool,
}

/// One 插帧 / 画质增强 choice row in the open menu.
#[derive(Clone, Default)]
pub struct ChoiceRowUi {
    pub index: usize,
    pub label: String,
    pub detail: String,
    pub current: bool,
}

/// One decoded storyboard cell the progress hover is showing.
#[derive(Clone, Default)]
pub struct StoryboardCellUi {
    pub time_ms: u64,
    pub image: ImageData,
}

/// An RGBA image downloaded on the data thread. The overlay converts/caches it
/// as a D2D bitmap keyed by `id`; the engine never touches D3D.
#[derive(Clone, Default)]
pub struct ImageData {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// One frame of a comment image/GIF. `delay_ms` is zero for still images.
#[derive(Clone, Default)]
pub struct MediaFrame {
    pub rgba: Arc<Vec<u8>>,
    pub delay_ms: u32,
}

/// A comment picture kept as every decoded frame so GIFs can animate without a
/// second download. The overlay caches one D2D bitmap per (id, frame).
#[derive(Clone, Default)]
pub struct MediaImageData {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub frames: Arc<Vec<MediaFrame>>,
}

#[derive(Clone, Default)]
pub struct PageUi {
    pub cid: u64,
    pub title: String,
    pub duration: u64,
    /// Last stored position for this part (0 = never watched). The active row
    /// uses the live playback clock instead so its bar moves while playing.
    pub progress_ms: u64,
}

/// One card in the sidebar's 相关推荐 list.
#[derive(Clone, Default)]
pub struct RelatedVideoUi {
    pub bvid: String,
    /// First-part cid from the related payload; 0 lets the resolver re-fetch it.
    pub cid: u64,
    pub title: String,
    pub owner: String,
    pub views: u64,
    /// Duration in seconds.
    pub duration: u64,
    pub cover: Option<ImageData>,
}

/// One row's progress after merging the stored ledger with the live clock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct EpisodeWatch {
    position_ms: u64,
    duration_ms: u64,
    finished: bool,
}

fn episode_watch(
    page: &PageUi,
    active: bool,
    live_position_ms: u64,
    live_duration_ms: u64,
) -> EpisodeWatch {
    let duration_ms = if active && live_duration_ms > 0 {
        live_duration_ms
    } else {
        page.duration.saturating_mul(1000)
    };
    let clamp = |value: u64| {
        if duration_ms > 0 {
            value.min(duration_ms)
        } else {
            value
        }
    };
    // The active part follows the player. Before its first frame (or after a
    // fresh open at zero) fall back to the stored position so the row does not
    // briefly drop its progress bar.
    let position_ms = if active && live_position_ms > 0 {
        clamp(live_position_ms)
    } else {
        clamp(page.progress_ms)
    };
    EpisodeWatch {
        position_ms,
        duration_ms,
        finished: crate::watch::finished(position_ms, duration_ms),
    }
}

/// One reply in a comment's 楼中楼 thread. The list endpoint inlines a few
/// previews; the detail worker can fetch the rest page by page.
#[derive(Clone, Default)]
pub struct ReplyUi {
    pub rpid: i64,
    pub user: String,
    pub message: String,
    pub likes: u64,
    pub ctime: i64,
    pub avatar_url: String,
    pub avatar: Option<ImageData>,
    pub emotes: Vec<CommentEmoteUi>,
    pub pictures: Vec<CommentPictureUi>,
}

/// One emote token (`"[笑哭]"`) and its loaded image.
#[derive(Clone, Default)]
pub struct CommentEmoteUi {
    pub token: String,
    pub url: String,
    pub image: Option<ImageData>,
}

/// One image/GIF attachment. `image` holds every decoded frame.
#[derive(Clone, Default)]
pub struct CommentPictureUi {
    pub src: String,
    pub width: u32,
    pub height: u32,
    pub animated: bool,
    pub image: Option<MediaImageData>,
}

#[derive(Clone, Default)]
pub struct CommentUi {
    pub rpid: i64,
    pub user: String,
    pub message: String,
    pub likes: u64,
    /// Unix seconds; the list shows a relative time next to the author.
    pub ctime: i64,
    pub pinned: bool,
    /// Total replies on Bilibili, including those not in `replies` yet.
    pub reply_count: i64,
    pub avatar_url: String,
    pub avatar: Option<ImageData>,
    /// Inline preview replies from the list endpoint, or the loaded thread.
    pub replies: Vec<ReplyUi>,
    /// Highest reply page loaded (0 until the thread is requested).
    pub replies_page: i64,
    pub replies_end: bool,
    pub replies_loading: bool,
    pub expanded: bool,
    pub emotes: Vec<CommentEmoteUi>,
    pub pictures: Vec<CommentPictureUi>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentAction {
    /// Expand / collapse the thread.
    Toggle,
    /// Fetch the next page of an already expanded thread.
    More,
    /// Open one image/GIF attachment in the full-window preview.
    Preview(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct CommentHit {
    pub rpid: i64,
    pub action: CommentAction,
}

#[derive(Clone, Default)]
struct CommentLinkLayout {
    rect: Rect,
    action: CommentAction,
}

impl Default for CommentAction {
    fn default() -> Self {
        Self::Toggle
    }
}

#[derive(Clone, Default)]
struct ReplyRowLayout {
    reply_index: usize,
    top: f32,
    height: f32,
    lines: Vec<String>,
    picture_hits: Vec<(Rect, usize)>,
}

#[derive(Clone, Default)]
struct CommentRowLayout {
    rpid: i64,
    top: f32,
    height: f32,
    body_lines: Vec<String>,
    replies: Vec<ReplyRowLayout>,
    links: Vec<CommentLinkLayout>,
    /// Header + body area. A click anywhere here toggles the thread when the
    /// comment has replies; the reply rows and bottom links stay excluded.
    toggle: Rect,
    /// Image thumbnails inside this row, row-relative top and absolute left.
    picture_hits: Vec<(Rect, usize)>,
}

#[derive(Clone, Default)]
pub struct OwnerUi {
    pub mid: i64,
    pub name: String,
    pub face: Option<ImageData>,
    /// `UP主` / `参演` / `策划` from a joint submission; empty for a normal video.
    pub role: String,
}

#[derive(Clone, Default)]
pub struct InfoUi {
    pub title: String,
    /// BV id for regular videos, or `av<aid>` when only the numeric id is
    /// known. Empty for a direct/local source.
    pub video_id: String,
    pub owner: String,
    pub owner_mid: i64,
    pub owner_face: Option<ImageData>,
    /// All collaborators, primary owner first. Empty for local/direct sources.
    pub owners: Vec<OwnerUi>,
    /// Index of the owner currently shown in the uploader card.
    pub owner_index: usize,
    pub views: u64,
    pub pubdate: i64,
    pub likes: u64,
    pub coins: u64,
    pub favorites: u64,
    pub cover: Option<ImageData>,
    pub description: String,
    pub pages: Vec<PageUi>,
    pub current_page: usize,
}

/// Hit and visual slots for the owner pager dots at the bottom of the uploader
/// card. The count comes from the detail payload, so this cannot live in
/// `Layout`; the overlay and the engine's hit test both call it.
pub fn owner_dot_rects(rect: Rect, s: f32, count: usize) -> Vec<Rect> {
    if count < 2 {
        return Vec::new();
    }
    let inner = (rect.width() - 24.0 * s).max(1.0);
    let hit = (14.0 * s).min((inner / count as f32).max(8.0 * s));
    let gap = ((inner - hit * count as f32) / (count as f32 - 1.0)).clamp(0.0, 6.0 * s);
    let total = hit * count as f32 + gap * (count as f32 - 1.0);
    let start = rect.left + (rect.width() - total) * 0.5;
    let center_y = rect.bottom - 13.0 * s;
    (0..count)
        .map(|index| {
            let left = start + index as f32 * (hit + gap);
            Rect {
                left,
                top: center_y - hit * 0.5,
                right: left + hit,
                bottom: center_y + hit * 0.5,
            }
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct FavFolderUi {
    pub id: i64,
    pub name: String,
    pub count: u32,
    pub member: bool,
    /// A toggle for this row is in flight; the row dims and ignores clicks.
    pub busy: bool,
}

/// The in-sidebar favourite drawer. The engine owns this state so clicks and
/// network replies can update it without rebuilding the whole overlay.
#[derive(Clone, Default)]
pub struct FavPickerUi {
    pub folders: Vec<FavFolderUi>,
    pub loading: bool,
    pub error: Option<String>,
    pub scroll: f32,
    /// The centred new-folder dialog is open.
    pub creating: bool,
    pub create_busy: bool,
    pub create_error: Option<String>,
    pub name: String,
    pub name_focus: bool,
}

#[derive(Clone, Default)]
pub struct ToastUi {
    pub text: String,
    pub error: bool,
}

/// One companion cue shown over the picture: a 吐槽 / 高能 / 提问 note or a
/// time-sensitive 跳过 offer. The card lives on the video layer instead of the
/// toolbar, so it survives chrome auto-hide and reads like a note from the
/// Agent. `enter` eases the slide-in; `progress` drains the auto-hide line.
#[derive(Clone, Default)]
pub struct CueUi {
    pub kind: String,
    pub text: String,
    pub at_ms: u64,
    /// End of the suggested skip range, when this is a `skip_offer`.
    pub skip_ms: Option<u64>,
    pub enter: f32,
    /// 1 at arrival, 0 when the card is about to leave.
    pub progress: f32,
    pub queued: usize,
}

/// Hit regions for the cue card, shared by the painter and the input handler.
#[derive(Clone, Copy, Default)]
pub struct CueLayout {
    pub card: Rect,
    pub close: Rect,
    pub skip: Rect,
    pub keep: Rect,
}

/// One open danmaku context menu. `x`/`y` are the pointer coordinates in client
/// pixels; the geometry helper clamps the panel into the window.
#[derive(Clone, Default)]
pub struct DanmakuMenuUi {
    pub x: f32,
    pub y: f32,
    pub dmid: String,
    pub mid_hash: String,
    pub text: String,
    pub submenu: bool,
}

/// The 3 s 撤销 toast shown after 屏蔽该用户.
#[derive(Clone, Default)]
pub struct UndoToastUi {
    pub text: String,
}

pub const DM_MENU_LABELS: [&str; 4] = ["点赞", "举报", "屏蔽该用户", "复制内容"];
pub const DM_REPORT_LABELS: [&str; 5] = ["垃圾广告", "色情", "引战", "剧透", "其他"];
pub const DM_MENU_LIKE: usize = 0;
pub const DM_MENU_REPORT: usize = 1;
pub const DM_MENU_BLOCK: usize = 2;
pub const DM_MENU_COPY: usize = 3;
const DM_MENU_ROW_H: f32 = 34.0;
const DM_MENU_PAD: f32 = 4.0;
const DM_MENU_WIDTH: f32 = 158.0;
const DM_REPORT_WIDTH: f32 = 150.0;

fn menu_panel_size(rows: usize, width: f32, scale: f32) -> (f32, f32) {
    (
        width * scale,
        (rows as f32 * DM_MENU_ROW_H + DM_MENU_PAD * 2.0) * scale,
    )
}

/// Clamp the context menu into the client near `(anchor_x, anchor_y)`.
pub fn dm_menu_rect(anchor_x: f32, anchor_y: f32, width: f32, height: f32, scale: f32) -> Rect {
    let s = scale.max(0.75);
    let (menu_w, menu_h) = menu_panel_size(DM_MENU_LABELS.len(), DM_MENU_WIDTH, s);
    let margin = 8.0 * s;
    let left = (anchor_x + 6.0 * s)
        .min(width - menu_w - margin)
        .max(margin);
    let top = (anchor_y + 6.0 * s)
        .min(height - menu_h - margin)
        .max(margin);
    Rect {
        left,
        top,
        right: (left + menu_w).min(width - margin),
        bottom: (top + menu_h).min(height - margin),
    }
}

pub fn dm_menu_row(menu: Rect, index: usize, scale: f32) -> Rect {
    let s = scale.max(0.75);
    let top = menu.top + (DM_MENU_PAD + index as f32 * DM_MENU_ROW_H) * s;
    Rect {
        left: menu.left + DM_MENU_PAD * s,
        top,
        right: menu.right - DM_MENU_PAD * s,
        bottom: top + (DM_MENU_ROW_H - 2.0) * s,
    }
}

/// Report reasons open beside the context menu, flipping left when the right
/// edge is too close.
pub fn dm_report_rect(menu: Rect, width: f32, height: f32, scale: f32) -> Rect {
    let s = scale.max(0.75);
    let (report_w, report_h) = menu_panel_size(DM_REPORT_LABELS.len(), DM_REPORT_WIDTH, s);
    let margin = 8.0 * s;
    let mut left = menu.right + 4.0 * s;
    if left + report_w > width - margin {
        left = menu.left - report_w - 4.0 * s;
    }
    let left = left.max(margin);
    let top = menu.top.min(height - report_h - margin).max(margin);
    Rect {
        left,
        top,
        right: (left + report_w).min(width - margin),
        bottom: (top + report_h).min(height - margin),
    }
}

pub fn dm_report_row(menu: Rect, index: usize, scale: f32) -> Rect {
    dm_menu_row(menu, index, scale)
}

/// Every hit region the engine and the renderer must agree on.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub scale: f32,
    pub width: f32,
    pub height: f32,
    /// The picture area: the whole client, with no frame inset. The sidebar
    /// covers its right edge instead of taking width away. Fit makes the video
    /// touch two opposite edges; the blurred cover copy fills the leftover
    /// letterbox / pillarbox axis when the window and source ratios differ.
    pub stage: Rect,
    /// Custom title strip; height 0 in fullscreen.
    pub top_bar: Rect,
    pub top_close: Rect,
    /// Right strip (360 logical px) when open.
    pub sidebar: Rect,
    pub sidebar_tabs: [Rect; 6],
    pub sidebar_content: Rect,
    /// 历史 tab: 实时弹幕 row and date rows start below it.
    pub history_live: Rect,
    /// Rust floating pill: seek band over a 36px control row.
    pub panel: Rect,
    /// 22px seek band inside the pill.
    pub track: Rect,
    pub loop_btn: Rect,
    pub toolbar_buttons: [Rect; 10],
    pub divider1: Rect,
    pub divider2: Rect,
    /// Danmaku / video-info separator, with the same side padding as the two
    /// group dividers.
    pub divider3: Rect,
    /// 播放结束行为 menu (原地暂停 / 循环播放 / 下一首或关闭 / 下一分P).
    pub loop_menu: Rect,
    pub loop_rows: [Rect; 4],
    /// 弹幕 settings popover.
    pub popup: Rect,
    /// Send row inside the popup: time point, text and the send button.
    pub popup_time: Rect,
    pub popup_text: Rect,
    pub popup_send: Rect,
    /// Full first row; clicking anywhere on it toggles the danmaku layer.
    pub popup_toggle: Rect,
    /// Slider tracks (4px high), centered in their 40px rows.
    pub popup_opacity: Rect,
    pub popup_font: Rect,
    pub popup_speed: Rect,
    pub popup_area: [Rect; 4],
    pub popup_blocks: [Rect; 3],
    pub popup_density: Rect,
    pub info_actions: [Rect; 4],
    /// Info tab hero: full-width cover, title, uploader row and stats.
    pub info_cover: Rect,
    pub info_title: Rect,
    pub info_owner: Rect,
    pub info_stats: Rect,
    /// Video id field (whole row is a copy target) and its copy affordance.
    pub info_id: Rect,
    pub info_id_copy: Rect,
    /// Description body below the 简介 header.
    pub info_description: Rect,
    /// In-sidebar favourite drawer: scrim, card, close button, scroll list,
    /// new-folder row and the centred create dialog.
    pub fav_picker: Rect,
    pub fav_picker_close: Rect,
    pub fav_picker_list: Rect,
    pub fav_picker_new: Rect,
    pub fav_create_card: Rect,
    pub fav_create_input: Rect,
    pub fav_create_cancel: Rect,
    pub fav_create_submit: Rect,
    /// Sticky comments header: title/count on the left, sort segments right.
    pub comments_header: Rect,
    /// The two 28px sort segments (最热 / 最新).
    pub comments_sort: [Rect; 2],
    /// Composer pinned to the bottom of the comments tab.
    pub comments_compose: Rect,
    pub comments_input: Rect,
    pub comments_send: Rect,
    /// Retry button inside the centered error card.
    pub error_retry: Rect,
    pub stats: Rect,
    /// 3 s undo toast (屏蔽该用户) and its 撤销 button.
    pub undo_toast: Rect,
    pub undo_button: Rect,
    /// Right-click precision seek panel: heatmap, A/B loop and frame wheel.
    pub precision: Rect,
    pub precision_track: Rect,
    pub precision_wheel: Rect,
    /// Speed panel: one full-width speed ruler, same form as the precision
    /// frame wheel.
    pub speed_panel: Rect,
    pub speed_wheel: Rect,
    pub hints_y: f32,
}

pub const TB_PRECISION: usize = 0;
pub const TB_SPEED: usize = 1;
pub const TB_MUTE: usize = 2;
pub const TB_DANMAKU: usize = 3;
pub const TB_CLIP: usize = 4;
pub const TB_INFO: usize = 5;
pub const TB_COMMENTS: usize = 6;
pub const TB_SERIES: usize = 7;
pub const TB_PERF: usize = 8;
pub const TB_SETTINGS: usize = 9;

impl Layout {
    pub fn new(
        width: f32,
        height: f32,
        scale: f32,
        sidebar_open: bool,
        fullscreen: bool,
        sidebar_external: bool,
    ) -> Self {
        let s = scale.max(0.75);
        let top_h = if fullscreen { 0.0 } else { 44.0 * s };
        // Windowed mode puts the lane in a separate window outside the video;
        // fullscreen is the only mode that overlays it, because there is no
        // outside space. The picture always keeps the whole stage and the
        // toolbar stays centred in the window in both modes.
        let side_w = 360.0 * s;
        let ui_w = width.max(320.0 * s);
        // No uniform frame: the picture is fitted edge-to-edge in one axis and
        // the blurred video backdrop fills the other axis when ratios differ.
        let stage = Rect {
            left: 0.0,
            top: 0.0,
            right: width.max(1.0),
            bottom: height.max(1.0),
        };
        // Window controls stay in the uncovered part so the lane never hides
        // the close button.
        let top_bar = Rect {
            left: 0.0,
            top: 0.0,
            right: ui_w.max(1.0),
            bottom: top_h,
        };
        // Rust floating pill: 10 | 22 seek | 8 | 36 controls | 10 = 86 tall.
        let bar_cell = 36.0 * s;
        let bar_gap = 8.0 * s;
        let bar_pad_x = 12.0 * s;
        let bar_pad_y = 10.0 * s;
        let bar_seek_h = 22.0 * s;
        let bar_sep_w = s;
        let bar_sep_pad = 10.0 * s;
        let bar_sep = bar_sep_pad * 2.0 + bar_sep_w;
        // Compact row: loop, precision, speed | mute, danmaku | info, comments,
        // series | perf, settings, 赛博松树. No play cell (spacebar), no clock
        // column, no volume slider.
        let bar_content_w = bar_cell * 11.0 + bar_gap * 7.0 + bar_sep * 3.0;
        let bar_w = (bar_pad_x * 2.0 + bar_content_w).min((ui_w - 8.0 * s).max(320.0 * s));
        let bar_h = bar_pad_y * 2.0 + bar_cell + bar_seek_h + bar_gap;
        let bar_top = (height - 112.0 * s).max(0.0);
        let toolbar = Rect {
            left: (ui_w - bar_w) * 0.5,
            top: bar_top,
            right: (ui_w + bar_w) * 0.5,
            bottom: bar_top + bar_h,
        };
        let track = Rect {
            left: toolbar.left + bar_pad_x,
            top: toolbar.top + bar_pad_y,
            right: toolbar.right - bar_pad_x,
            bottom: toolbar.top + bar_pad_y + bar_seek_h,
        };
        let row_top = track.bottom + bar_gap;
        let loop_btn = Rect {
            left: toolbar.left + bar_pad_x,
            top: row_top,
            right: toolbar.left + bar_pad_x + bar_cell,
            bottom: row_top + bar_cell,
        };
        let mut toolbar_buttons = [Rect::default(); 10];
        let mut x = loop_btn.right + bar_gap;
        for (index, rect) in toolbar_buttons.iter_mut().enumerate() {
            *rect = Rect {
                left: x,
                top: row_top,
                right: x + bar_cell,
                bottom: row_top + bar_cell,
            };
            let gap = match index {
                TB_SPEED | TB_CLIP | TB_SERIES => bar_sep,
                _ => bar_gap,
            };
            x += bar_cell + gap;
        }
        let divider1 = Rect {
            left: toolbar_buttons[TB_SPEED].right + bar_sep_pad,
            top: row_top + (bar_cell - 14.0 * s) * 0.5,
            right: toolbar_buttons[TB_SPEED].right + bar_sep_pad + bar_sep_w,
            bottom: row_top + (bar_cell + 14.0 * s) * 0.5,
        };
        let divider2 = Rect {
            left: toolbar_buttons[TB_SERIES].right + bar_sep_pad,
            top: divider1.top,
            right: toolbar_buttons[TB_SERIES].right + bar_sep_pad + bar_sep_w,
            bottom: divider1.bottom,
        };
        let divider3 = Rect {
            left: toolbar_buttons[TB_CLIP].right + bar_sep_pad,
            top: divider1.top,
            right: toolbar_buttons[TB_CLIP].right + bar_sep_pad + bar_sep_w,
            bottom: divider1.bottom,
        };
        let menu_row_h = 34.0 * s;
        let menu_bottom = toolbar.top - 12.0 * s;
        // End-of-video menu anchored over the loop cell. Four rows so the
        // pause / loop / next / next-part choices are explicit.
        let loop_menu_w = 132.0 * s;
        let loop_menu_h = menu_row_h * 4.0 + 12.0 * s;
        let loop_left = ((loop_btn.left + loop_btn.right) * 0.5 - loop_menu_w * 0.5)
            .clamp(8.0 * s, (ui_w - loop_menu_w - 8.0 * s).max(8.0 * s));
        let loop_menu = Rect {
            left: loop_left,
            top: menu_bottom - loop_menu_h,
            right: loop_left + loop_menu_w,
            bottom: menu_bottom,
        };
        let mut loop_rows = [Rect::default(); 4];
        for (index, rect) in loop_rows.iter_mut().enumerate() {
            *rect = Rect {
                left: loop_menu.left + 6.0 * s,
                top: loop_menu.top + 6.0 * s + index as f32 * menu_row_h,
                right: loop_menu.right - 6.0 * s,
                bottom: loop_menu.top + 6.0 * s + (index + 1) as f32 * menu_row_h,
            };
        }
        // Windowed: a separate lane just outside the video window. Fullscreen:
        // the lane covers the right edge because there is no outside space.
        let sidebar_left = if sidebar_external {
            width.max(0.0)
        } else {
            (width - side_w).max(0.0)
        };
        let sidebar = Rect {
            left: sidebar_left,
            top: 0.0,
            right: sidebar_left + side_w,
            bottom: height,
        };
        let tab_left = sidebar.left + 18.0 * s;
        let tab_top = 12.0 * s;
        // Six equal tabs across the content width; the old close cell is gone.
        let tab_w = ((side_w - 36.0 * s) / 6.0).max(44.0 * s);
        let mut sidebar_tabs = [Rect::default(); 6];
        for (index, rect) in sidebar_tabs.iter_mut().enumerate() {
            let left = tab_left + index as f32 * tab_w;
            *rect = Rect {
                left,
                top: tab_top,
                right: left + tab_w,
                bottom: tab_top + 36.0 * s,
            };
        }
        let sidebar_content = Rect {
            left: sidebar.left + 18.0 * s,
            top: 56.0 * s,
            right: sidebar.right - 18.0 * s,
            bottom: sidebar.bottom - 16.0 * s,
        };
        let history_live = Rect {
            left: sidebar_content.left,
            top: sidebar_content.top + 30.0 * s,
            right: sidebar_content.right,
            bottom: sidebar_content.top + 62.0 * s,
        };
        let popup_w = (420.0 * s).min((ui_w - 32.0 * s).max(300.0 * s));
        // 40px title + 44px send row + 8px gap + seven 40px rows + 14px pad.
        let popup_h = 386.0 * s;
        let popup_bottom = (toolbar.top - 18.0 * s).max(popup_h + 8.0 * s);
        let popup = Rect {
            left: (ui_w - popup_w) * 0.5,
            top: popup_bottom - popup_h,
            right: (ui_w + popup_w) * 0.5,
            bottom: popup_bottom,
        };
        let popup_pad = 16.0 * s;
        let send_top = popup.top + 40.0 * s;
        let popup_time = Rect {
            left: popup.left + popup_pad,
            top: send_top + 4.0 * s,
            right: popup.left + popup_pad + 92.0 * s,
            bottom: send_top + 40.0 * s,
        };
        let popup_send = Rect {
            left: popup.right - popup_pad - 52.0 * s,
            top: send_top + 4.0 * s,
            right: popup.right - popup_pad,
            bottom: send_top + 40.0 * s,
        };
        let popup_text = Rect {
            left: popup_time.right + 8.0 * s,
            top: send_top + 4.0 * s,
            right: popup_send.left - 8.0 * s,
            bottom: send_top + 40.0 * s,
        };
        let row_top = send_top + 52.0 * s;
        let row_h = 40.0 * s;
        let control_left = popup.left + 104.0 * s;
        let control_right = popup.right - popup_pad;
        let chip_h = 28.0 * s;
        let chip_gap = 8.0 * s;
        let row_rect = |index: usize| Rect {
            left: popup.left + popup_pad,
            top: row_top + index as f32 * row_h,
            right: control_right,
            bottom: row_top + (index + 1) as f32 * row_h,
        };
        let chip_top = |index: usize| row_top + index as f32 * row_h + (row_h - chip_h) * 0.5;
        let popup_toggle = row_rect(0);
        let track_top = |index: usize| row_top + index as f32 * row_h + (row_h - 4.0 * s) * 0.5;
        let popup_opacity = Rect {
            left: control_left,
            top: track_top(1),
            right: control_right - 52.0 * s,
            bottom: track_top(1) + 4.0 * s,
        };
        let popup_speed = Rect {
            left: control_left,
            top: track_top(3),
            right: control_right - 52.0 * s,
            bottom: track_top(3) + 4.0 * s,
        };
        let popup_font = Rect {
            left: control_left,
            top: track_top(2),
            right: control_right - 52.0 * s,
            bottom: track_top(2) + 4.0 * s,
        };
        let area_w = (control_right - control_left).max(1.0);
        let mut popup_area = [Rect::default(); 4];
        let area_w4 = (area_w - chip_gap * 3.0) / 4.0;
        for (index, rect) in popup_area.iter_mut().enumerate() {
            let left = control_left + index as f32 * (area_w4 + chip_gap);
            *rect = Rect {
                left,
                top: chip_top(4),
                right: left + area_w4,
                bottom: chip_top(4) + chip_h,
            };
        }
        let mut popup_blocks = [Rect::default(); 3];
        let block_w = (area_w - chip_gap * 2.0) / 3.0;
        for (index, rect) in popup_blocks.iter_mut().enumerate() {
            let left = control_left + index as f32 * (block_w + chip_gap);
            *rect = Rect {
                left,
                top: chip_top(5),
                right: left + block_w,
                bottom: chip_top(5) + chip_h,
            };
        }
        let popup_density = row_rect(6);
        let mut info_actions = [Rect::default(); 4];
        let info_cover = Rect {
            left: sidebar_content.left,
            top: sidebar_content.top,
            right: sidebar_content.right,
            bottom: sidebar_content.top
                + (sidebar_content.width() * 9.0 / 16.0)
                    .min(sidebar_content.height() * 0.24)
                    .max(120.0 * s),
        };
        // The title box is two 19px lines; a tighter owner gap keeps a
        // one-line title from leaving a blank paragraph above the UP card.
        let info_title_top = info_cover.bottom + 10.0 * s;
        let info_title = Rect {
            left: sidebar_content.left,
            top: info_title_top,
            right: sidebar_content.right,
            bottom: info_title_top + 46.0 * s,
        };
        let info_owner = Rect {
            left: sidebar_content.left,
            top: info_title.bottom + 4.0 * s,
            right: sidebar_content.right,
            bottom: info_title.bottom + 4.0 * s + 108.0 * s,
        };
        let info_stats = Rect {
            left: sidebar_content.left,
            top: info_owner.bottom + 8.0 * s,
            right: sidebar_content.right,
            bottom: info_owner.bottom + 30.0 * s,
        };
        // BVID + copy stay together at the left edge; the play count and date
        // own the right edge instead of the id field stretching across.
        let info_id = Rect {
            left: sidebar_content.left,
            top: info_stats.top,
            right: sidebar_content.left + 112.0 * s,
            bottom: info_stats.bottom,
        };
        // The copy affordance is a square sitting inside the 22px meta row, so
        // the whole line shares one vertical centre instead of the icon using
        // a taller hit box than the text.
        let copy_side = 18.0 * s;
        let copy_top = info_stats.top + (info_stats.height() - copy_side) * 0.5;
        let info_id_copy = Rect {
            left: info_id.right - copy_side,
            top: copy_top,
            right: info_id.right,
            bottom: copy_top + copy_side,
        };
        // A four-cell action card, matching the mobile detail page: like,
        // coin, favourite and share share one equal row.
        let action_top = info_stats.bottom + 14.0 * s;
        let action_w = (sidebar_content.width() - 18.0 * s) / 4.0;
        for (index, rect) in info_actions.iter_mut().enumerate() {
            let left = sidebar_content.left + index as f32 * (action_w + 6.0 * s);
            *rect = Rect {
                left,
                top: action_top,
                right: left + action_w,
                bottom: action_top + 76.0 * s,
            };
        }
        let info_description = Rect {
            left: sidebar_content.left,
            top: info_actions[0].bottom + 14.0 * s,
            right: sidebar_content.right,
            bottom: sidebar_content.bottom,
        };
        // Favourite drawer anchored inside the lane. The create dialog is
        // centred over it, like the iOS alert.
        let fav_picker = Rect {
            left: sidebar_content.left + 4.0 * s,
            top: sidebar_content.top + 18.0 * s,
            right: sidebar_content.right - 4.0 * s,
            bottom: sidebar_content.bottom - 4.0 * s,
        };
        let fav_picker_close = Rect {
            left: fav_picker.right - 40.0 * s,
            top: fav_picker.top + 10.0 * s,
            right: fav_picker.right - 12.0 * s,
            bottom: fav_picker.top + 38.0 * s,
        };
        let fav_picker_list = Rect {
            left: fav_picker.left + 8.0 * s,
            top: fav_picker.top + 58.0 * s,
            right: fav_picker.right - 8.0 * s,
            bottom: fav_picker.bottom - 56.0 * s,
        };
        let fav_picker_new = Rect {
            left: fav_picker.left + 10.0 * s,
            top: fav_picker.bottom - 48.0 * s,
            right: fav_picker.right - 10.0 * s,
            bottom: fav_picker.bottom - 8.0 * s,
        };
        let create_w = (300.0 * s).min((sidebar_content.width() - 16.0 * s).max(220.0 * s));
        let create_h = 198.0 * s;
        let create_left = (sidebar_content.left + sidebar_content.right - create_w) * 0.5;
        let create_top = (sidebar_content.top + sidebar_content.bottom - create_h) * 0.5;
        let fav_create_card = Rect {
            left: create_left,
            top: create_top,
            right: create_left + create_w,
            bottom: create_top + create_h,
        };
        let fav_create_input = Rect {
            left: fav_create_card.left + 16.0 * s,
            top: fav_create_card.top + 52.0 * s,
            right: fav_create_card.right - 16.0 * s,
            bottom: fav_create_card.top + 92.0 * s,
        };
        let create_btn_w = (fav_create_card.width() - 42.0 * s) * 0.5;
        let create_btn_top = fav_create_card.bottom - 58.0 * s;
        let fav_create_cancel = Rect {
            left: fav_create_card.left + 16.0 * s,
            top: create_btn_top,
            right: fav_create_card.left + 16.0 * s + create_btn_w,
            bottom: create_btn_top + 42.0 * s,
        };
        let fav_create_submit = Rect {
            left: fav_create_cancel.right + 10.0 * s,
            top: create_btn_top,
            right: fav_create_card.right - 16.0 * s,
            bottom: create_btn_top + 42.0 * s,
        };
        let comments_header = Rect {
            left: sidebar_content.left,
            top: sidebar_content.top,
            right: sidebar_content.right,
            bottom: sidebar_content.top + 48.0 * s,
        };
        let sort_top = comments_header.top + 10.0 * s;
        let sort_w = 58.0 * s;
        let sort_left = comments_header.right - sort_w * 2.0;
        let comments_sort = [
            Rect {
                left: sort_left,
                top: sort_top,
                right: sort_left + sort_w,
                bottom: sort_top + 28.0 * s,
            },
            Rect {
                left: sort_left + sort_w,
                top: sort_top,
                right: comments_header.right,
                bottom: sort_top + 28.0 * s,
            },
        ];
        // The composer owns a fixed strip at the bottom of the lane; the list
        // scrolls above it and never paints underneath.
        let compose_h = 58.0 * s;
        let comments_compose = Rect {
            left: sidebar_content.left,
            top: sidebar_content.bottom - compose_h,
            right: sidebar_content.right,
            bottom: sidebar_content.bottom,
        };
        let comments_send = Rect {
            left: comments_compose.right - 54.0 * s,
            top: comments_compose.top + 10.0 * s,
            right: comments_compose.right,
            bottom: comments_compose.bottom - 10.0 * s,
        };
        let comments_input = Rect {
            left: comments_compose.left,
            top: comments_compose.top + 10.0 * s,
            right: comments_send.left - 8.0 * s,
            bottom: comments_compose.bottom - 10.0 * s,
        };
        let error_h = 156.0 * s;
        let error_top = (height * 0.5 - error_h * 0.5).max(top_h + 8.0 * s);
        let content_right = if sidebar_open {
            sidebar.left.min(stage.right)
        } else {
            stage.right
        };
        let error_cx = (stage.left + content_right) * 0.5;
        let error_retry = Rect {
            left: error_cx - 48.0 * s,
            top: error_top + error_h - 48.0 * s,
            right: error_cx + 48.0 * s,
            bottom: error_top + error_h - 16.0 * s,
        };
        let undo_w = (330.0 * s).min((ui_w - 24.0 * s).max(220.0 * s));
        let undo_bottom = (toolbar.top - 16.0 * s).max(64.0 * s);
        let undo_toast = Rect {
            left: (ui_w - undo_w) * 0.5,
            top: undo_bottom - 40.0 * s,
            right: (ui_w + undo_w) * 0.5,
            bottom: undo_bottom,
        };
        let undo_button = Rect {
            left: undo_toast.right - 86.0 * s,
            top: undo_toast.top + 6.0 * s,
            right: undo_toast.right - 8.0 * s,
            bottom: undo_toast.bottom - 6.0 * s,
        };
        // Precision panel: the toolbar grows upward from one fixed bottom
        // anchor. It is noticeably wider than the compact toolbar and morphs
        // out of the pill on the same centre line. Two rows only: a
        // full-width energy/progress bar, then a full-width time ruler. No
        // header, A/B row or frame-step field. A tight 12/14px rim keeps the
        // two rows close to the paper edge.
        let precision_h = 112.0 * s;
        let precision_w = (760.0 * s).min((ui_w - 8.0 * s).max(320.0 * s));
        let precision_cx = (toolbar.left + toolbar.right) * 0.5;
        let precision_left = (precision_cx - precision_w * 0.5)
            .clamp(8.0 * s, (ui_w - precision_w - 8.0 * s).max(8.0 * s));
        let precision = Rect {
            left: precision_left,
            top: toolbar.bottom - precision_h,
            right: precision_left + precision_w,
            bottom: toolbar.bottom,
        };
        let p = 14.0 * s;
        let content_left = precision.left + p;
        let content_right = precision.right - p;
        let precision_track = Rect {
            left: content_left,
            top: precision.top + 12.0 * s,
            right: content_right,
            bottom: precision.top + 42.0 * s,
        };
        let wheel_top = precision.top + 52.0 * s;
        let precision_wheel = Rect {
            left: content_left,
            top: wheel_top,
            right: content_right,
            bottom: wheel_top + 48.0 * s,
        };

        // Speed panel: the toolbar itself becomes one flat horizontal picker
        // wheel. One surface, no inset chip and no second border.
        let speed_panel = toolbar;
        let speed_wheel = toolbar;
        Self {
            scale: s,
            width,
            height,
            stage,
            top_bar,
            top_close: Rect {
                left: ui_w - 8.0 * s - 36.0 * s,
                top: 8.0 * s,
                right: ui_w - 8.0 * s,
                bottom: 8.0 * s + 34.0 * s,
            },
            sidebar,
            sidebar_tabs,
            sidebar_content,
            history_live,
            panel: toolbar,
            track,
            loop_btn,
            toolbar_buttons,
            divider1,
            divider2,
            divider3,
            loop_menu,
            loop_rows,
            popup,
            popup_time,
            popup_text,
            popup_send,
            popup_toggle,
            popup_opacity,
            popup_font,
            popup_speed,
            popup_area,
            popup_blocks,
            popup_density,
            info_actions,
            info_cover,
            info_title,
            info_owner,
            info_stats,
            info_id,
            info_id_copy,
            info_description,
            fav_picker,
            fav_picker_close,
            fav_picker_list,
            fav_picker_new,
            fav_create_card,
            fav_create_input,
            fav_create_cancel,
            fav_create_submit,
            comments_header,
            comments_sort,
            comments_compose,
            comments_input,
            comments_send,
            error_retry,
            stats: sidebar_content,
            undo_toast,
            undo_button,
            precision,
            precision_track,
            precision_wheel,
            speed_panel,
            speed_wheel,
            hints_y: 0.0,
        }
    }

    /// Right edge of the part the open sidebar does not cover. Windowed mode
    /// already ends the stage there; fullscreen keeps the picture behind the
    /// lane, so UI that must stay visible uses this edge instead of
    /// `stage.right`.
    pub fn uncovered_right(&self, sidebar_open: bool) -> f32 {
        if sidebar_open {
            self.sidebar.left.min(self.stage.right)
        } else {
            self.stage.right
        }
    }

    pub fn progress_hit(&self, x: f32, y: f32) -> bool {
        let s = self.scale;
        x >= self.track.left - 6.0 * s
            && x <= self.track.right + 6.0 * s
            && y >= self.track.top - 12.0 * s
            && y <= self.track.bottom + 12.0 * s
    }

    /// The on-screen picture rect inside the stage. Both the engine (which
    /// transforms the video swapchain) and the overlay (which paints the plate)
    /// call this, so the rounded hole and the video can never drift apart.
    pub fn stage_video_bounds(
        &self,
        video_width: u32,
        video_height: u32,
        aspect: AspectMode,
    ) -> (f32, f32, f32, f32) {
        let (x, y, width, height) = crate::gpu::video_bounds(
            self.stage.width(),
            self.stage.height(),
            video_width,
            video_height,
            aspect,
        );
        (self.stage.left + x, self.stage.top + y, width, height)
    }

    pub fn progress_fraction(&self, x: f32) -> f32 {
        ((x - self.track.left) / self.track.width().max(1.0)).clamp(0.0, 1.0)
    }

    /// One favourite folder row inside the drawer's scroll list.
    pub fn fav_picker_row(&self, index: usize, scroll: f32) -> Rect {
        let s = self.scale;
        let h = 60.0 * s;
        let top = self.fav_picker_list.top + index as f32 * h - scroll;
        Rect {
            left: self.fav_picker_list.left,
            top,
            right: self.fav_picker_list.right,
            bottom: top + h - 6.0 * s,
        }
    }

    pub fn episode_row(&self, index: usize, scroll: f32) -> Rect {
        let h = 52.0 * self.scale;
        let top = self.sidebar_content.top + 52.0 * self.scale + index as f32 * h - scroll;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + h - 4.0 * self.scale,
        }
    }

    /// Row `index` of the 相关推荐 list. The section header owns the same
    /// 52px slot the episodes use, so the first thumbnail starts below it.
    pub fn related_row(&self, index: usize, scroll: f32) -> Rect {
        let s = self.scale;
        let h = 92.0 * s;
        let top = self.sidebar_content.top + 52.0 * s + index as f32 * h - scroll;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + h - 6.0 * s,
        }
    }

    /// Full height of the related header + rows, for the engine's scroll clamp.
    pub fn related_content_height(&self, count: usize) -> f32 {
        (52.0 + 92.0 * count as f32) * self.scale
    }

    /// Row `index` of the 设置 list. When `expanded_row` is open, the inline
    /// menu's height shifts every later row down.
    pub fn settings_row(
        &self,
        index: usize,
        scroll: f32,
        expanded_row: Option<usize>,
        expanded_h: f32,
    ) -> Rect {
        let h = 48.0 * self.scale;
        let shift = match expanded_row {
            Some(row) if index > row => expanded_h,
            _ => 0.0,
        };
        let top = self.sidebar_content.top + index as f32 * h - scroll + shift;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + h - 2.0 * self.scale,
        }
    }

    /// The inline menu directly under row `row`; its height is the space the
    /// following settings rows are shifted by.
    pub fn settings_menu_rect(&self, row: usize, count: usize, scroll: f32) -> Rect {
        let h = 48.0 * self.scale;
        let top = self.sidebar_content.top + (row + 1) as f32 * h - scroll;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + settings_menu_height(self.scale, count),
        }
    }

    pub fn settings_menu_option(
        &self,
        row: usize,
        count: usize,
        scroll: f32,
        index: usize,
    ) -> Rect {
        let menu = self.settings_menu_rect(row, count, scroll);
        let top = menu.top + 4.0 * self.scale + index as f32 * SETTINGS_MENU_ROW_H * self.scale;
        Rect {
            left: menu.left,
            top,
            right: menu.right,
            bottom: top + SETTINGS_MENU_ROW_H * self.scale,
        }
    }

}

/// Geometry of the 音效 panel, in sidebar-content coordinates. The panel is a
/// mode of the 设置 tab (not a new tab), so it uses the same 48 px list origin
/// and the same scroll offset as the settings rows.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioFxLayout {
    pub panel: Rect,
    pub back: Rect,
    pub master: Rect,
    pub master_switch: Rect,
    pub curve: Rect,
    pub chips: [Rect; 7],
    pub unify: Rect,
    pub unify_switch: Rect,
    pub strength: Rect,
    pub strength_track: Rect,
    pub preamp: Rect,
    pub preamp_track: Rect,
    pub reset: Rect,
    pub content_height: f32,
}

pub fn audio_fx_layout(layout: &Layout, scroll: f32) -> AudioFxLayout {
    let s = layout.scale;
    let content = layout.sidebar_content;
    let left = content.left + 2.0 * s;
    let right = content.right - 2.0 * s;
    let width = (right - left).max(1.0);
    let origin = content.top - scroll + 4.0 * s;
    let mut top = origin;
    let back = Rect {
        left: right - 34.0 * s,
        top,
        right,
        bottom: top + 34.0 * s,
    };
    top += 40.0 * s;
    let master = Rect {
        left,
        top,
        right,
        bottom: top + 42.0 * s,
    };
    let master_switch = Rect {
        left: right - 48.0 * s,
        top: top + 8.0 * s,
        right: right - 4.0 * s,
        bottom: top + 34.0 * s,
    };
    top += 48.0 * s;
    let curve = Rect {
        left,
        top,
        right,
        bottom: top + 190.0 * s,
    };
    top += 196.0 * s;
    let gap = 6.0 * s;
    let chip_h = 30.0 * s;
    let chip_w = ((width - gap * 3.0) / 4.0).max(40.0 * s);
    let mut chips = [Rect::default(); 7];
    for (index, chip) in chips.iter_mut().enumerate() {
        let column = (index % 4) as f32;
        let row = (index / 4) as f32;
        let x = left + column * (chip_w + gap);
        let y = top + row * (chip_h + gap);
        *chip = Rect {
            left: x,
            top: y,
            right: x + chip_w,
            bottom: y + chip_h,
        };
    }
    top += chip_h * 2.0 + gap + 8.0 * s;
    let unify = Rect {
        left,
        top,
        right,
        bottom: top + 56.0 * s,
    };
    let unify_switch = Rect {
        left: right - 48.0 * s,
        top: top + 8.0 * s,
        right: right - 4.0 * s,
        bottom: top + 34.0 * s,
    };
    top += 58.0 * s;
    let strength = Rect {
        left,
        top,
        right,
        bottom: top + 40.0 * s,
    };
    let strength_track = Rect {
        left: left + 2.0 * s,
        top: top + 27.0 * s,
        right: right - 2.0 * s,
        bottom: top + 30.0 * s,
    };
    top += 44.0 * s;
    let preamp = Rect {
        left,
        top,
        right,
        bottom: top + 40.0 * s,
    };
    let preamp_track = Rect {
        left: left + 2.0 * s,
        top: top + 27.0 * s,
        right: right - 2.0 * s,
        bottom: top + 30.0 * s,
    };
    top += 48.0 * s;
    let reset = Rect {
        left,
        top,
        right,
        bottom: top + 36.0 * s,
    };
    top += 42.0 * s;
    AudioFxLayout {
        panel: Rect {
            left,
            top: origin,
            right,
            bottom: top,
        },
        back,
        master,
        master_switch,
        curve,
        chips,
        unify,
        unify_switch,
        strength,
        strength_track,
        preamp,
        preamp_track,
        reset,
        content_height: top - origin,
    }
}

pub struct ClipLayout {
    pub panel: Rect,
    pub back: Rect,
    pub start: Rect,
    pub end: Rect,
    pub mp4: Rect,
    pub gif: Rect,
    pub fps: Rect,
    pub export: Rect,
    pub progress: Rect,
    pub content_height: f32,
}

pub struct ClipPageLayout {
    pub page: Rect,
    pub back: Rect,
    pub timeline: Rect,
    pub start_status: Rect,
    pub set_start: Rect,
    pub end_status: Rect,
    pub set_end: Rect,
    pub resolution: [Rect; CLIP_RESOLUTIONS.len()],
    pub interp: [Rect; 2],
    pub fps: [Rect; CLIP_FPS_OPTIONS.len()],
    pub danmaku: [Rect; 2],
    pub scope: [Rect; 4],
    pub enhance: [Rect; 3],
    pub format: [Rect; 3],
    pub preview: Rect,
    pub export: Rect,
    pub progress: Rect,
    pub status: Rect,
    pub content_height: f32,
}

fn clip_chip_row(
    left: f32,
    right: f32,
    y: f32,
    count: usize,
    height: f32,
    scale: f32,
) -> Vec<Rect> {
    let gap = 5.0 * scale;
    let width = ((right - left - gap * (count.saturating_sub(1)) as f32) / count.max(1) as f32)
        .max(36.0 * scale);
    (0..count)
        .map(|index| Rect {
            left: left + index as f32 * (width + gap),
            top: y,
            right: left + index as f32 * (width + gap) + width,
            bottom: y + height,
        })
        .collect()
}

pub fn clip_page_layout(layout: &Layout, scroll: f32) -> ClipPageLayout {
    let s = layout.scale;
    let page_w = (CLIP_PAGE_W * s)
        .min((layout.width - 280.0 * s).max(300.0 * s))
        .max(300.0 * s);
    let page = Rect {
        left: layout.width - page_w,
        top: 0.0,
        right: layout.width,
        bottom: layout.height,
    };
    let pad = 18.0 * s;
    let left = page.left + pad;
    let right = page.right - pad;
    let header_h = 64.0 * s;
    let back = Rect {
        left,
        top: 16.0 * s,
        right: left + 30.0 * s,
        bottom: 46.0 * s,
    };
    let mut y = page.top + header_h + 22.0 * s - scroll;
    let timeline = Rect {
        left,
        top: y,
        right,
        bottom: y + 26.0 * s,
    };
    y += 32.0 * s;
    let row_h = 28.0 * s;
    let button_w = (right - left - 8.0 * s) * 0.5;
    let set_width = 82.0 * s;
    let start_status = Rect {
        left,
        top: y,
        right: right - set_width - 8.0 * s,
        bottom: y + row_h,
    };
    let set_start = Rect {
        left: start_status.right + 8.0 * s,
        top: y,
        right,
        bottom: y + row_h,
    };
    y += row_h + 5.0 * s;
    let end_status = Rect {
        left,
        top: y,
        right: right - set_width - 8.0 * s,
        bottom: y + row_h,
    };
    let set_end = Rect {
        left: end_status.right + 8.0 * s,
        top: y,
        right,
        bottom: y + row_h,
    };
    y += row_h + 12.0 * s;

    let label_w = 64.0 * s;
    let chip_left = left + label_w;
    let chip_h = 28.0 * s;
    let mut make_row = |count: usize| {
        let rects = clip_chip_row(chip_left, right, y, count, chip_h, s);
        y += chip_h + 9.0 * s;
        rects
    };
    let resolution: [Rect; CLIP_RESOLUTIONS.len()] =
        make_row(CLIP_RESOLUTIONS.len()).try_into().unwrap();
    let interp: [Rect; 2] = make_row(2).try_into().unwrap();
    let fps: [Rect; CLIP_FPS_OPTIONS.len()] =
        make_row(CLIP_FPS_OPTIONS.len()).try_into().unwrap();
    let danmaku: [Rect; 2] = make_row(2).try_into().unwrap();
    let scope: [Rect; 4] = make_row(4).try_into().unwrap();
    let enhance: [Rect; 3] = make_row(3).try_into().unwrap();
    let format: [Rect; 3] = make_row(3).try_into().unwrap();
    y += 3.0 * s;
    let preview = Rect {
        left,
        top: y,
        right: left + button_w,
        bottom: y + 36.0 * s,
    };
    let export = Rect {
        left: preview.right + 8.0 * s,
        top: y,
        right,
        bottom: y + 36.0 * s,
    };
    y += 43.0 * s;
    let progress = Rect {
        left,
        top: y,
        right,
        bottom: y + 3.0 * s,
    };
    y += 10.0 * s;
    let status = Rect {
        left,
        top: y,
        right,
        bottom: y + 46.0 * s,
    };
    y += 52.0 * s;
    ClipPageLayout {
        page,
        back,
        timeline,
        start_status,
        set_start,
        end_status,
        set_end,
        resolution,
        interp,
        fps,
        danmaku,
        scope,
        enhance,
        format,
        preview,
        export,
        progress,
        status,
        content_height: y - page.top,
    }
}


/// 赛博松树 panel inside the Settings tab. One column, same width as the
/// settings list; the two time fields share a row.
pub fn clip_layout(layout: &Layout, scroll: f32) -> ClipLayout {
    let s = layout.scale;
    let content = layout.sidebar_content;
    let left = content.left + 2.0 * s;
    let right = content.right - 2.0 * s;
    let width = (right - left).max(1.0);
    let origin = content.top - scroll + 4.0 * s;
    let back = Rect {
        left: right - 34.0 * s,
        top: origin,
        right,
        bottom: origin + 34.0 * s,
    };
    let mut top = origin + 48.0 * s;
    let field_gap = 8.0 * s;
    let field_w = ((width - field_gap) * 0.5).max(60.0 * s);
    let start = Rect {
        left,
        top,
        right: left + field_w,
        bottom: top + 38.0 * s,
    };
    let end = Rect {
        left: left + field_w + field_gap,
        top,
        right,
        bottom: top + 38.0 * s,
    };
    top += 50.0 * s;
    let mode_gap = 6.0 * s;
    let mode_w = ((width - mode_gap) * 0.5).max(60.0 * s);
    let mp4 = Rect {
        left,
        top,
        right: left + mode_w,
        bottom: top + 32.0 * s,
    };
    let gif = Rect {
        left: left + mode_w + mode_gap,
        top,
        right,
        bottom: top + 32.0 * s,
    };
    top += 44.0 * s;
    let fps = Rect {
        left,
        top,
        right: left + 90.0 * s,
        bottom: top + 36.0 * s,
    };
    top += 48.0 * s;
    let export = Rect {
        left,
        top,
        right,
        bottom: top + 38.0 * s,
    };
    top += 46.0 * s;
    let progress = Rect {
        left,
        top,
        right,
        bottom: top + 3.0 * s,
    };
    top += 16.0 * s;
    ClipLayout {
        panel: Rect {
            left,
            top: origin,
            right,
            bottom: top + 20.0 * s,
        },
        back,
        start,
        end,
        mp4,
        gif,
        fps,
        export,
        progress,
        content_height: top + 20.0 * s - origin,
    }
}

/// Inner plot of the EQ card (the region with the grid and draggable nodes).
pub fn audio_fx_plot(curve: Rect, scale: f32) -> Rect {
    Rect {
        left: curve.left + 14.0 * scale,
        top: curve.top + 26.0 * scale,
        right: curve.right - 14.0 * scale,
        bottom: curve.bottom - 22.0 * scale,
    }
}

pub fn audio_fx_band_x(plot: Rect, frequency: f32) -> f32 {
    let ratio = (frequency.max(20.0) / 20.0).log10() / 1000f32.log10();
    plot.left + ratio.clamp(0.0, 1.0) * plot.width()
}

pub fn audio_fx_band_y(plot: Rect, gain: f32) -> f32 {
    let center = (plot.top + plot.bottom) * 0.5;
    center - gain.clamp(-12.0, 12.0) / 12.0 * plot.height() * 0.5
}

pub fn audio_fx_gain_at(plot: Rect, y: f32) -> f32 {
    let center = (plot.top + plot.bottom) * 0.5;
    ((center - y) / (plot.height() * 0.5).max(1.0) * 12.0).clamp(-12.0, 12.0)
}

impl Layout {
    /// Row `index` in the 历史 tab's date list (below the 实时弹幕 row).
    pub fn history_row(&self, index: usize, scroll: f32) -> Rect {
        let h = 34.0 * self.scale;
        let top = self.history_live.bottom + 8.0 * self.scale + index as f32 * h - scroll;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + h - 2.0 * self.scale,
        }
    }

    /// 性能 tab: the whole row that toggles the top-right HUD. The draw and
    /// the click test both use this rect (and the tab's shared scroll).
    pub fn performance_hud_row(&self, scroll: f32) -> Rect {
        let s = self.scale;
        let top = self.sidebar_content.top + PERF_TOP_PAD * s - scroll;
        Rect {
            left: self.sidebar_content.left,
            top,
            right: self.sidebar_content.right,
            bottom: top + PERF_SWITCH_H * s,
        }
    }

    /// The hollow 54×28 switch pill on the right edge of the HUD row.
    pub fn performance_hud_switch(&self, scroll: f32) -> Rect {
        let s = self.scale;
        let row = self.performance_hud_row(scroll);
        let width = 54.0 * s;
        let height = 28.0 * s;
        let center = (row.top + row.bottom) * 0.5;
        Rect {
            left: row.right - width,
            top: center - height * 0.5,
            right: row.right,
            bottom: center + height * 0.5,
        }
    }
}

pub const HEAT_BUCKETS: usize = 120;

/// The normal seek bar follows the mobile `GridProgressView`: 36 rounded
/// cells, 3dp gaps, 18dp tall, 2dp corner radius. The advanced precision ruler
/// is a separate control and keeps its existing design.
const PROGRESS_GRID_CELLS: usize = 36;
const PROGRESS_GRID_GAP: f32 = 3.0;
const PROGRESS_GRID_HEIGHT: f32 = 18.0;
const PROGRESS_GRID_RADIUS: f32 = 2.0;

/// Mobile `GridProgressView`: `ceil(36 * fraction)`, with a tiny epsilon so a
/// fraction of exactly 1.0 fills all 36 cells instead of rounding down.
fn progress_grid_filled(fraction: f32) -> usize {
    let fraction = fraction.clamp(0.0, 1.0);
    ((PROGRESS_GRID_CELLS as f32 * fraction) - 1e-6)
        .ceil()
        .clamp(0.0, PROGRESS_GRID_CELLS as f32) as usize
}


/// Height of the performance tab, in logical pixels. The draw and the engine
/// scroll clamp share it. There is no fixed section header any more: the HUD
/// switch and the network block scroll with the content.
pub const PERFORMANCE_CONTENT_H: f32 = 576.0;

/// 性能 tab vertical rhythm (logical pixels).
pub const PERF_TOP_PAD: f32 = 2.0;
pub const PERF_SECTION_H: f32 = 20.0;
pub const PERF_SWITCH_H: f32 = 44.0;
/// Gap + hairline + gap between the HUD switch and the network block.
pub const PERF_SECTION_GAP: f32 = 22.0;

/// End of the media span already available on this machine. A local file is
/// complete; cached remote media follows the disk cache (or the reader's
/// read-ahead window for direct URLs). Both the heat map and the toolbar cache
/// band use this so the two never disagree.
fn available_end_ms(model: &UiModel) -> u64 {
    let duration = model.duration_ms;
    if duration == 0 || model.is_live {
        return 0;
    }
    if !model.source_remote {
        return duration;
    }
    if model.total_bytes > 0 && model.loaded_bytes >= model.total_bytes {
        return duration;
    }
    let decoded_s = (model.queue_len as f64 + 1.0) / model.source_fps.max(1.0);
    let lead_s = model.net_lead_s.max(decoded_s).max(0.0);
    model
        .position_ms
        .saturating_add((lead_s * 1000.0).round() as u64)
        .min(duration)
}

/// The state the overlay draws. One value per redraw; no video pixels.
/// Full-window comment image preview. The engine owns the zoom/pan state; the
/// overlay only paints the current frame.
#[derive(Clone, Default)]
pub struct CommentPreviewUi {
    pub image: MediaImageData,
    pub scale: f32,
    pub offset_x: f32,
    pub offset_y: f32,
}

pub struct UiModel {
    pub title: String,
    pub playing: bool,
    /// 0 = pause at the end, 1 = loop, 2 = next / close.
    pub loop_mode: u8,
    pub loop_menu_open: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: u8,
    /// Eased 0..1 level drawn by the scroll OSD.
    pub volume_osd: f32,
    pub muted: bool,
    /// A wheel notch just changed the volume: show the right-edge level bar
    /// for a moment.
    pub volume_wheel: bool,
    pub interp: InterpMode,
    /// Requested interpolation target: 0 = display refresh, 60 / 90 / 120.
    pub interp_hz: u32,
    pub enhance: EnhanceMode,
    /// In-app EQ / loudness levelling state shown by the 音效 panel.
    pub audio_fx: FxSettings,
    /// The 设置 tab is showing the 音效 panel instead of its rows.
    pub audio_fx_open: bool,
    /// Band index currently dragged in the panel (for the larger node).
    pub audio_fx_drag: Option<usize>,
    /// The 设置 tab is showing the 赛博松树 panel.
    pub clip_open: bool,
    pub clip_start: String,
    pub clip_end: String,
    pub clip_fps: String,
    pub clip_gif: bool,
    pub clip_focus: ClipFocus,
    pub clip_exporting: bool,
    pub clip_progress: f32,
    pub clip_status: String,
    pub clip_saved: String,
    pub clip_start_ms: u64,
    pub clip_end_ms: u64,
    pub clip_resolution: u8,
    pub clip_fps_out: u32,
    pub clip_interp: bool,
    pub clip_danmaku: bool,
    pub clip_danmaku_scope: u8,
    pub clip_enhance: u8,
    pub clip_mode_index: u8,
    pub clip_previewing: bool,
    pub clip_page_scroll: f32,
    pub speed: f32,
    /// Speed shown in the speed panel while dragging/wheeling; equals `speed`
    /// the rest of the time.
    pub speed_preview: f32,
    /// Stop in the wheel's selection window while dragging; equals
    /// `speed_preview` at rest. The labels scroll around this stop.
    pub speed_base: f32,
    /// Bottom-panel mode: 0 toolbar, 1 precision seek, 2 playback speed.
    pub panel: u8,
    pub fps: f32,
    /// Measured danmaku-layer presents per second over the last 1 s window.
    pub danmaku_fps: f32,
    /// Successful overlay presents per second. This is the whole native UI:
    /// toolbar, sidebar, HUD and every animation share it.
    pub ui_fps: f32,
    pub source_fps: f64,
    pub generated: u64,
    pub blend_us: u32,
    pub stats: bool,
    /// Media cache progress for the current source: bytes written and total.
    /// Zero for direct URLs and local files (no disk cache).
    pub loaded_bytes: u64,
    pub total_bytes: u64,
    pub status: String,
    pub source_size: (u32, u32),
    /// Original stream dimensions reported by the selected track.
    pub source_resolution: (u32, u32),
    /// Dimensions the decoder actually produces (source unless capped).
    pub decode_resolution: (u32, u32),
    /// Current monitor's physical resolution.
    pub screen_resolution: (u32, u32),
    pub qn_label: String,
    pub codec: String,
    pub drag_preview: Option<u64>,
    pub precision_dragging: bool,
    pub precision_step_open: bool,
    /// Eased toolbar→precision morph, 0..1.
    pub precision_mix: f32,
    pub heatmap: [u8; HEAT_BUCKETS],
    pub tuner_offset: f32,
    pub danmaku_visible: bool,
    pub danmaku_total: usize,
    /// Live-list size while the 历史 view is showing another day's comments.
    pub live_danmaku_count: usize,
    pub danmaku_active: usize,
    pub aspect: AspectMode,
    pub ontop: bool,
    pub brightness: f32,
    pub audio_only: bool,
    pub mini: bool,
    pub mini_hint: bool,

    // Custom chrome.
    pub fullscreen: bool,
    pub chrome_shown: bool,
    pub maximized: bool,
    pub pointer: Option<(f32, f32)>,
    pub sidebar_open: bool,
    /// Windowed mode draws the lane in its own top-level window; fullscreen
    /// (and the no-room fallback) keeps it inside the player.
    pub sidebar_external: bool,
    pub sidebar_tab: SidebarTab,
    pub sidebar_scroll: f32,
    pub danmaku_popup: bool,
    pub danmaku_input: String,
    pub danmaku_input_focus: bool,
    /// Typed time point for the next danmaku (blank = current position).
    pub danmaku_time: String,
    pub danmaku_time_focus: bool,
    pub danmaku_sending: bool,
    /// Right-click danmaku menu (null when closed).
    pub dm_menu: Option<DanmakuMenuUi>,
    /// 3 s undo row after blocking a sender.
    pub undo: Option<UndoToastUi>,
    pub history_dates: Vec<String>,
    pub history_dates_loading: bool,
    pub history_dates_error: Option<String>,
    pub history_date: Option<String>,
    pub history_loading: bool,
    pub history_error: Option<String>,
    pub history_count: usize,
    pub info: Option<InfoUi>,
    pub pages: Vec<PageUi>,
    pub current_page: usize,
    pub related: Vec<RelatedVideoUi>,
    pub related_loading: bool,
    pub related_error: Option<String>,
    pub comments: Vec<CommentUi>,
    pub comments_total: i64,
    pub comments_loading: bool,
    /// Composer text, focus and in-flight state for the comments tab.
    pub comment_input: String,
    pub comment_input_focus: bool,
    pub comment_sending: bool,
    /// 0 = 最热 (likes), 1 = 最新 (time). Animated by the engine so the sort
    /// pill glides between the two segments.
    pub comments_sort_mix: f32,
    /// 0→1 entrance after a fresh page replaces the list.
    pub comments_enter: f32,
    /// Bumped whenever the comment list or a thread changes; the overlay
    /// invalidates its measured row layout on a new value.
    pub comments_generation: u64,
    /// Full-window image preview opened from a comment picture.
    pub comment_preview: Option<CommentPreviewUi>,
    pub liked: bool,
    pub coined: bool,
    pub favorited: bool,
    /// Coins the active account has given this video (0-2). Drives the
    /// stacked coin badge, independent of the video's total coin count.
    pub coins: i64,
    /// 0 -> 1 over 0.55 s, once per info action (like / coin / fav / share).
    pub action_anim: [f32; 4],
    /// Target state of each action animation (used by the like spring).
    pub action_anim_on: [bool; 4],
    /// 0 -> 1 over 0.25 s after a third coin is rejected.
    pub coin_shake: f32,
    /// Share cell shows 已复制 for a moment after a successful copy.
    pub share_copied: bool,
    pub fav_picker: Option<FavPickerUi>,
    pub toast: Option<ToastUi>,
    /// Agent companion cue floating over the video (null when none is due).
    pub cue: Option<CueUi>,
    pub quality_label: String,
    /// Persistent opening-quality height (`0` = highest available).
    pub player_quality_height: u32,
    pub audio_label: String,
    /// 画质 menu rows (playable streams + locked 大会员 tiers).
    pub quality_rows: Vec<QualityRowUi>,
    /// 音轨 menu rows.
    pub audio_rows: Vec<AudioRowUi>,
    /// 插帧 menu rows (关闭 / 自动 / supported fixed rates).
    pub interp_rows: Vec<ChoiceRowUi>,
    /// 画质增强 menu rows (关闭 / 通用 / 动漫).
    pub enhance_rows: Vec<ChoiceRowUi>,
    pub settings_menu: Option<SettingsMenu>,
    pub sleep_label: String,
    pub keys_label: String,
    pub hover_preview: Option<u64>,
    pub storyboard_cell: Option<StoryboardCellUi>,
    pub light_sidebar: bool,
    /// Live stream: only live-relevant settings are shown; interp/enhance are
    /// forced off.
    pub is_live: bool,
    pub buffering: bool,
    /// The video layer has no picture yet; paint the loading backdrop.
    pub splash: bool,
    /// A blurred cover copy of the video fills the stage behind the picture.
    /// When set, the overlay leaves the letterbox/pillarbox area transparent.
    pub video_backdrop: bool,
    pub error: Option<String>,
    /// The error is a permanent visibility failure (deleted/private), so the
    /// card offers 关闭 instead of a useless retry.
    pub error_permanent: bool,
    pub danmaku_opacity: u32,
    pub danmaku_font: u32,
    pub danmaku_speed: u32,
    pub danmaku_area: u32,
    pub block_scroll: bool,
    pub block_top: bool,
    pub block_bottom: bool,
    pub density_on: bool,
    pub queue_len: usize,
    pub dropped: u64,
    pub source_host: String,
    pub audio_host: String,
    pub source_remote: bool,
    /// Selected stream bitrates in bits per second; 0 when unknown.
    pub video_bitrate: u64,
    pub audio_bitrate: u64,
    /// Live ffmpeg input read rate in bytes per second (network or local).
    pub net_bps: f64,
    /// Estimated downloaded lead in seconds, from the bytes ffmpeg has read
    /// versus the media time already played.
    pub net_lead_s: f64,
    /// Next part preload duration in seconds. `None` until the ten-second
    /// prefetcher starts; the HUD shows a dash in that state.
    pub next_preload_s: Option<f64>,
    /// The current video cache is fully on disk: the HUD's live transfer
    /// number is no longer meaningful and shows a dash.
    pub cache_complete: bool,
    /// Loading overlay: the stage the picture is currently in.
    pub load_stage: String,
    /// True while the current loading stage is pulling media over the network.
    /// The overlay then shows demand, live speed and the worker-thread count.
    pub load_network: bool,
    /// Live parallel range-worker threads for the current video/audio cache.
    pub download_threads: usize,
}

// ------------------------------------------------------------------ renderer

fn interp_level_label(model: &UiModel) -> String {
    if model.interp == InterpMode::Off {
        "关闭".to_string()
    } else if model.interp_hz == 0 {
        "自动".to_string()
    } else {
        format!("{} Hz", model.interp_hz)
    }
}

pub struct Overlay {
    pub swap: IDXGISwapChain1,
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    d2d: ID2D1DeviceContext,
    render_target: ID2D1RenderTarget,
    dwrite: IDWriteFactory,
    title_format: IDWriteTextFormat,
    body_format: IDWriteTextFormat,
    small_format: IDWriteTextFormat,
    comment_name_format: IDWriteTextFormat,
    comment_body_format: IDWriteTextFormat,
    comment_meta_format: IDWriteTextFormat,
    wrap_comment: IDWriteTextFormat,
    hud_format: IDWriteTextFormat,
    /// Smaller face for the speed wheel's neighbour labels.
    speed_scale_format: IDWriteTextFormat,
    /// The value inside the wheel's centre window.
    speed_value_format: IDWriteTextFormat,
    /// Info tab's small section and field label.
    info_label_format: IDWriteTextFormat,
    /// Info tab's description body, with a more generous line box.
    info_body_format: IDWriteTextFormat,
    hint_format: IDWriteTextFormat,
    tab_format: IDWriteTextFormat,
    tab_active_format: IDWriteTextFormat,
    /// Comment list typography: a larger body than the old 12.5px rows, with
    /// a dedicated author face and a smaller reply face.
    comment_author_format: IDWriteTextFormat,
    comment_text_format: IDWriteTextFormat,
    reply_author_format: IDWriteTextFormat,
    reply_text_format: IDWriteTextFormat,
    wrap_body: IDWriteTextFormat,
    wrap_small: IDWriteTextFormat,
    text: ID2D1SolidColorBrush,
    text_dim: ID2D1SolidColorBrush,
    text_faint: ID2D1SolidColorBrush,
    accent: ID2D1SolidColorBrush,
    panel: ID2D1SolidColorBrush,
    panel_border: ID2D1SolidColorBrush,
    chip: ID2D1SolidColorBrush,
    /// Loaded-but-not-played heat cells and the toolbar cache band.
    cache_fill: ID2D1SolidColorBrush,
    hint_band: ID2D1SolidColorBrush,
    stats_panel: ID2D1SolidColorBrush,
    heat: ID2D1SolidColorBrush,
    heat_hot: ID2D1SolidColorBrush,
    loop_fill: ID2D1SolidColorBrush,
    hud_bg: ID2D1SolidColorBrush,
    hud_text: ID2D1SolidColorBrush,
    track: ID2D1SolidColorBrush,
    /// Unplayed cells of the 36-cell mobile seek grid.
    grid_empty: ID2D1SolidColorBrush,
    /// Glass base of the wheel volume capsule. Warm paper in light mode, dark
    /// chrome in dark mode; deliberately more transparent than `chrome`, so the
    /// video stream stays visible behind the bar.
    volume_glass: ID2D1SolidColorBrush,
    /// Empty part of the wheel volume capsule. Unlike `track` (used by opaque
    /// paper panels) this stays translucent, so the video stream keeps showing
    /// through the glass.
    volume_track: ID2D1SolidColorBrush,
    chrome: ID2D1SolidColorBrush,
    chrome_soft: ID2D1SolidColorBrush,
    sidebar_line: ID2D1SolidColorBrush,
    hover: ID2D1SolidColorBrush,
    /// Active toolbar cell: only a soft accent wash. The line brush is shared
    /// with active rows in the enhance menu.
    toolbar_active: ID2D1SolidColorBrush,
    toolbar_active_line: ID2D1SolidColorBrush,
    accent_blue: ID2D1SolidColorBrush,
    accent_fg: ID2D1SolidColorBrush,
    /// One long red needle at the precision ruler's seek point.
    aim_line: ID2D1SolidColorBrush,
    danger_soft: ID2D1SolidColorBrush,
    /// Quiet pale-red fill and matching hairline for the precision 清除 action.
    danger_fill: ID2D1SolidColorBrush,
    danger_line: ID2D1SolidColorBrush,
    window_bg: ID2D1SolidColorBrush,
    window_bg_light: ID2D1SolidColorBrush,
    toast_bg: ID2D1SolidColorBrush,
    // Theme-aware sidebar brushes. The toolbar/top strip stay dark in both
    // themes; only the old white right-strip panel uses these.
    sidebar_text: ID2D1SolidColorBrush,
    sidebar_text_dim: ID2D1SolidColorBrush,
    sidebar_text_faint: ID2D1SolidColorBrush,
    sidebar_panel_bg: ID2D1SolidColorBrush,
    sidebar_panel_line: ID2D1SolidColorBrush,
    sidebar_chip: ID2D1SolidColorBrush,
    sidebar_hover: ID2D1SolidColorBrush,
    sidebar_avatar_bg: ID2D1SolidColorBrush,
    /// iOS detail action palette: pink like, gold coin, orange star.
    info_like: ID2D1SolidColorBrush,
    info_like_on: ID2D1SolidColorBrush,
    info_coin: ID2D1SolidColorBrush,
    info_coin_on: ID2D1SolidColorBrush,
    info_fav: ID2D1SolidColorBrush,
    info_fav_on: ID2D1SolidColorBrush,
    info_share: ID2D1SolidColorBrush,
    info_share_on: ID2D1SolidColorBrush,
    /// Home-page paper + wallpaper for the full-height sidebar lane.
    sidebar_wallpaper: ID2D1SolidColorBrush,
    /// Top strip stays dark in both themes, like the old player title bar.
    top_bg: ID2D1SolidColorBrush,
    top_bg_hot: ID2D1SolidColorBrush,
    top_line: ID2D1SolidColorBrush,
    top_line_hot: ID2D1SolidColorBrush,
    top_text: ID2D1SolidColorBrush,
    top_text_dim: ID2D1SolidColorBrush,
    top_cell_hot: ID2D1SolidColorBrush,
    top_close_hot: ID2D1SolidColorBrush,
    icon_stroke: ID2D1StrokeStyle,
    play_geometry: ID2D1PathGeometry1,
    bitmaps: HashMap<u64, ID2D1Bitmap1>,
    /// Comment emote images with straight alpha, premultiplied for D2D.
    alpha_bitmaps: HashMap<u64, ID2D1Bitmap1>,
    /// Comment picture/GIF frames cached by `(image id, frame index)`.
    media_bitmaps: HashMap<(u64, usize), ID2D1Bitmap1>,
    /// Shared clock for all animating comment pictures.
    media_epoch: Instant,
    /// Opaque backdrop for the full-window picture preview.
    preview_bg: ID2D1SolidColorBrush,
    /// Hinted greyscale text masks; `None` when GDI could not initialise.
    gdi: std::cell::RefCell<Option<gdi_text::GdiText>>,
    styles: HashMap<usize, gdi_text::Style>,
    text_ok: bool,
    width: u32,
    height: u32,
    /// Swapchain allocation. It is the monitor size and never shrinks, so
    /// windowed sidebar growth and fullscreen transitions are pixel-continuous.
    surface_width: u32,
    surface_height: u32,
    layout_sidebar: bool,
    layout_fullscreen: bool,
    layout_sidebar_external: bool,
    /// Sliding background of the sidebar tab strip (home bottom-bar style).
    tab_pill_x: f32,
    tab_pill_target: f32,
    tab_pill_ready: bool,
    /// Measured comment rows, relative to the top of the scrolling list.
    /// Rebuilt only when `UiModel::comments_generation`, the content width or
    /// the scale changes.
    comment_rows: Vec<CommentRowLayout>,
    comment_list_height: f32,
    comment_layout_key: Option<(u64, u32, u32, u32, u32)>,
    pub layout: Layout,
    pub frames: u64,
    /// Successful UI presents, used for the HUD's UI FPS line.
    presents: u64,
}

/// Geometry of the floating companion cue. Always anchored above the control
/// panel so it does not jump when the chrome auto-hides. The card stays in the
/// lower-left corner, clear of the centered subtitle band on normal widths.
pub fn cue_card_layout(layout: &Layout, cue: &CueUi) -> CueLayout {
    let s = layout.scale;
    let card_w = (470.0 * s).min((layout.width - 48.0 * s).max(120.0 * s));
    let card_h = if cue.skip_ms.is_some() {
        178.0 * s
    } else {
        144.0 * s
    };
    let enter = cue.enter.clamp(0.0, 1.0);
    let slide = (1.0 - enter) * 14.0 * s;
    let bottom = layout.panel.top - 16.0 * s;
    let top = (bottom - card_h + slide).max(layout.top_bar.bottom + 8.0 * s);
    let card = Rect {
        left: 24.0 * s,
        top,
        right: 24.0 * s + card_w,
        bottom: top + card_h,
    };
    let content_left = card.left + 18.0 * s;
    let content_right = card.right - 16.0 * s;
    let close = Rect {
        left: card.right - 38.0 * s,
        top: card.top + 10.0 * s,
        right: card.right - 12.0 * s,
        bottom: card.top + 34.0 * s,
    };
    let button_top = card.bottom - 58.0 * s;
    let button_h = 32.0 * s;
    let gap = 8.0 * s;
    let row_w = (content_right - content_left).max(120.0 * s);
    let skip_w = ((row_w - gap) * 0.64).max(0.0);
    let skip = Rect {
        left: content_left,
        top: button_top,
        right: content_left + skip_w,
        bottom: button_top + button_h,
    };
    let keep = Rect {
        left: skip.right + gap,
        top: button_top,
        right: content_right,
        bottom: button_top + button_h,
    };
    CueLayout {
        card,
        close,
        skip,
        keep,
    }
}

impl Overlay {
    pub fn new(
        gpu: &Gpu,
        width: u32,
        height: u32,
        surface_width: u32,
        surface_height: u32,
        scale: f32,
    ) -> Result<Self> {
        let surface_width = surface_width.max(width);
        let surface_height = surface_height.max(height);
        let (swap, _) = gpu.create_swapchain(
            surface_width,
            surface_height,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
            false,
        )?;
        unsafe {
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory::<ID2D1Factory1>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = gpu.device.cast()?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi)?;
            let d2d = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            d2d.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let render_target: ID2D1RenderTarget = d2d.cast()?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            if let Ok(params) = dwrite.CreateCustomRenderingParams(
                1.0,
                0.65,
                0.0,
                DWRITE_PIXEL_GEOMETRY_RGB,
                DWRITE_RENDERING_MODE_GDI_CLASSIC,
            ) {
                let _ = d2d.SetTextRenderingParams(&params);
            }
            let s = scale.max(0.75);
            let title_format = text_format(&dwrite, 19.0 * s, DWRITE_FONT_WEIGHT_BOLD)?;
            let body_format = text_format(&dwrite, 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let small_format = text_format(&dwrite, 11.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let comment_name_format = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let comment_body_format = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let comment_meta_format = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let wrap_comment = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            wrap_comment.SetWordWrapping(
                ::windows::Win32::Graphics::DirectWrite::DWRITE_WORD_WRAPPING_WRAP,
            )?;
            let hud_format = mono_format(&dwrite, 10.5 * s)?;
            let speed_scale_format = mono_format(&dwrite, 9.5 * s)?;
            let speed_value_format =
                mono_format_weight(&dwrite, 17.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let info_label_format =
                text_format(&dwrite, 10.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let info_body_format = text_format(&dwrite, 13.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            info_body_format.SetWordWrapping(
                windows::Win32::Graphics::DirectWrite::DWRITE_WORD_WRAPPING_WRAP,
            )?;
            info_body_format.SetLineSpacing(
                DWRITE_LINE_SPACING_METHOD_UNIFORM,
                13.5 * s * 1.55,
                13.5 * s * 1.1,
            )?;
            let hint_format = text_format(&dwrite, 11.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            hint_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let tab_format = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            tab_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let tab_active_format = text_format(&dwrite, 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            tab_active_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let comment_author_format =
                text_format(&dwrite, 13.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let comment_text_format = text_format(&dwrite, 14.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let reply_author_format = text_format(&dwrite, 12.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let reply_text_format = text_format(&dwrite, 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let wrap_body = text_format(&dwrite, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            wrap_body.SetWordWrapping(
                windows::Win32::Graphics::DirectWrite::DWRITE_WORD_WRAPPING_WRAP,
            )?;
            let wrap_small = text_format(&dwrite, 11.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            wrap_small.SetWordWrapping(
                windows::Win32::Graphics::DirectWrite::DWRITE_WORD_WRAPPING_WRAP,
            )?;

            let text = solid(&render_target, color(242, 245, 250, 1.0))?;
            let text_dim = solid(&render_target, color(205, 213, 226, 0.78))?;
            let text_faint = solid(&render_target, color(214, 221, 232, 0.55))?;
            let accent = solid(&render_target, color(251, 114, 153, 1.0))?;
            let panel = solid(&render_target, color(18, 20, 26, 0.80))?;
            let panel_border = solid(&render_target, color(255, 255, 255, 0.10))?;
            let chip = solid(&render_target, color(255, 255, 255, 0.08))?;
            let hint_band = solid(&render_target, color(6, 8, 12, 0.34))?;
            let stats_panel = solid(&render_target, color(8, 10, 15, 0.92))?;
            let heat = solid(&render_target, color(62, 166, 255, 0.55))?;
            let heat_hot = solid(&render_target, color(62, 166, 255, 0.92))?;
            let cache_fill = solid(&render_target, color(62, 166, 255, 0.30))?;
            let loop_fill = solid(&render_target, color(62, 166, 255, 0.16))?;
            let hud_bg = solid(&render_target, color(12, 14, 19, 0.88))?;
            let hud_text = solid(&render_target, color(216, 255, 223, 0.94))?;
            let track = solid(&render_target, color(255, 255, 255, 0.34))?;
            let grid_empty = solid(&render_target, color(255, 255, 255, 0.14))?;
            let volume_glass = solid(&render_target, color(15, 16, 19, 0.48))?;
            let volume_track = solid(&render_target, color(255, 255, 255, 0.10))?;
            let chrome = solid(&render_target, color(18, 19, 24, 0.74))?;
            let chrome_soft = solid(&render_target, color(20, 22, 28, 0.72))?;
            let sidebar_line = solid(&render_target, color(255, 255, 255, 0.08))?;
            let hover = solid(&render_target, color(255, 255, 255, 0.12))?;
            let toolbar_active = solid(&render_target, color(62, 166, 255, 0.18))?;
            let toolbar_active_line = solid(&render_target, color(62, 166, 255, 0.55))?;
            let accent_blue = solid(&render_target, color(62, 166, 255, 1.0))?;
            let accent_fg = solid(&render_target, color(11, 11, 11, 1.0))?;
            let aim_line = solid(&render_target, color(198, 64, 58, 1.0))?;
            let danger_soft = solid(&render_target, color(208, 160, 160, 1.0))?;
            let danger_fill = solid(&render_target, color(214, 96, 84, 0.16))?;
            let danger_line = solid(&render_target, color(176, 80, 80, 0.24))?;
            let window_bg = solid(&render_target, color(15, 16, 19, 1.0))?;
            let window_bg_light = solid(&render_target, color(243, 239, 231, 1.0))?;
            let toast_bg = solid(&render_target, color(20, 22, 29, 0.88))?;
            let preview_bg = solid(&render_target, color(6, 7, 10, 1.0))?;
            let sidebar_text = solid(&render_target, color(242, 245, 250, 1.0))?;
            let sidebar_text_dim = solid(&render_target, color(205, 213, 226, 0.78))?;
            let sidebar_text_faint = solid(&render_target, color(214, 221, 232, 0.55))?;
            let sidebar_panel_bg = solid(&render_target, color(16, 17, 22, 0.95))?;
            let sidebar_panel_line = solid(&render_target, color(255, 255, 255, 0.08))?;
            let sidebar_chip = solid(&render_target, color(255, 255, 255, 0.08))?;
            let sidebar_hover = solid(&render_target, color(255, 255, 255, 0.12))?;
            let sidebar_avatar_bg = solid(&render_target, color(52, 58, 70, 1.0))?;
            // Exact mobile detail palette (Theme.swift pastel actions).
            let info_like = solid(&render_target, color(249, 159, 183, 1.0))?;
            let info_like_on = solid(&render_target, color(237, 99, 141, 1.0))?;
            let info_coin = solid(&render_target, color(250, 205, 114, 1.0))?;
            let info_coin_on = solid(&render_target, color(230, 165, 60, 1.0))?;
            let info_fav = solid(&render_target, color(250, 173, 128, 1.0))?;
            let info_fav_on = solid(&render_target, color(232, 127, 79, 1.0))?;
            let info_share = solid(&render_target, color(139, 205, 236, 1.0))?;
            let info_share_on = solid(&render_target, color(77, 170, 219, 1.0))?;
            let sidebar_wallpaper = solid(&render_target, color(15, 16, 19, 1.0))?;
            let top_bg = solid(&render_target, color(15, 17, 22, 0.88))?;
            let top_bg_hot = solid(&render_target, color(17, 20, 27, 0.95))?;
            let top_line = solid(&render_target, color(255, 255, 255, 0.08))?;
            let top_line_hot = solid(&render_target, color(255, 255, 255, 0.18))?;
            let top_text = solid(&render_target, color(242, 245, 250, 1.0))?;
            let top_text_dim = solid(&render_target, color(205, 213, 226, 0.78))?;
            let top_cell_hot = solid(&render_target, color(47, 91, 234, 1.0))?;
            let top_close_hot = solid(&render_target, color(213, 72, 72, 1.0))?;

            let icon_stroke: ID2D1StrokeStyle = d2d_factory
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES1 {
                        startCap: D2D1_CAP_STYLE_ROUND,
                        endCap: D2D1_CAP_STYLE_ROUND,
                        dashCap: D2D1_CAP_STYLE_ROUND,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        miterLimit: 10.0,
                        dashStyle: D2D1_DASH_STYLE_SOLID,
                        dashOffset: 0.0,
                        transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
                    },
                    None,
                )?
                .cast()?;
            let play_geometry: ID2D1PathGeometry1 = d2d_factory.CreatePathGeometry()?;
            let sink: ID2D1GeometrySink = play_geometry.Open()?;
            sink.BeginFigure(Vector2::new(0.0, 0.0), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(Vector2::new(1.0, 0.62));
            sink.AddLine(Vector2::new(0.0, 1.24));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;

            let mut styles = HashMap::new();
            for (format, size, weight) in [
                (&title_format, 19.0 * s, 700u16),
                (&body_format, 13.0 * s, 400),
                (&small_format, 11.5 * s, 400),
                (&comment_name_format, 13.0 * s, 600),
                (&comment_body_format, 12.5 * s, 400),
                (&comment_meta_format, 12.5 * s, 400),
                (&wrap_comment, 12.5 * s, 400),
                (&hud_format, 10.5 * s, 400),
                (&speed_scale_format, 9.5 * s, 400),
                (&speed_value_format, 17.5 * s, 600),
                (&info_label_format, 10.5 * s, 600),
                (&info_body_format, 13.5 * s, 400),
                (&hint_format, 11.0 * s, 400),
                (&tab_format, 12.5 * s, 400),
                // The active tab is semibold, but it must stay on the same GDI
                // rasteriser and line box as the inactive tabs. Without this
                // entry it fell through to DirectWrite and silently picked the
                // system UI face, which read as the wrong font.
                (&tab_active_format, 12.5 * s, 600),
                (&comment_author_format, 13.5 * s, 600),
                (&comment_text_format, 14.0 * s, 400),
                (&reply_author_format, 12.0 * s, 600),
                (&reply_text_format, 13.0 * s, 400),
                (&wrap_body, 12.0 * s, 400),
                (&wrap_small, 11.0 * s, 400),
            ] {
                styles.insert(
                    windows::core::Interface::as_raw(format) as usize,
                    text_style(&dwrite, format, size, weight),
                );
            }
            // The description needs more air than the default 1.2 line box.
            // The GDI path reads this line height for wrapping and line
            // placement, so the whole paragraph gets the same rhythm.
            if let Some(style) = styles
                .get_mut(&(windows::core::Interface::as_raw(&info_body_format) as usize))
            {
                style.line_height = 13.5 * s * 1.55;
            }
            let text_ok = player_font_available();
            let gdi = std::cell::RefCell::new(
                if !text_ok
                    || std::env::var("O11A1_PLAYER_GDI")
                        .map(|value| value == "0")
                        .unwrap_or(false)
                {
                    None
                } else {
                    gdi_text::GdiText::new(
                        player_font_family_gdi(400),
                        player_font_family_gdi(500),
                        player_font_family_gdi(600),
                        player_font_family_gdi(700),
                    )
                },
            );

            Ok(Self {
                swap,
                _d2d_factory: d2d_factory,
                _d2d_device: d2d_device,
                d2d,
                render_target,
                dwrite,
                title_format,
                body_format,
                small_format,
                comment_name_format,
                comment_body_format,
                comment_meta_format,
                wrap_comment,
                hud_format,
                speed_scale_format,
                speed_value_format,
                info_label_format,
                info_body_format,
                hint_format,
                tab_format,
                tab_active_format,
                comment_author_format,
                comment_text_format,
                reply_author_format,
                reply_text_format,
                wrap_body,
                wrap_small,
                text,
                text_dim,
                text_faint,
                accent,
                panel,
                panel_border,
                chip,
                hint_band,
                stats_panel,
                heat,
                heat_hot,
                cache_fill,
                loop_fill,
                hud_bg,
                hud_text,
                track,
                grid_empty,
                volume_glass,
                volume_track,
                chrome,
                chrome_soft,
                sidebar_line,
                hover,
                toolbar_active,
                toolbar_active_line,
                accent_blue,
                accent_fg,
                aim_line,
                danger_soft,
                danger_fill,
                danger_line,
                window_bg,
                window_bg_light,
                toast_bg,
                sidebar_text,
                sidebar_text_dim,
                sidebar_text_faint,
                sidebar_panel_bg,
                sidebar_panel_line,
                sidebar_chip,
                sidebar_hover,
                sidebar_avatar_bg,
                info_like,
                info_like_on,
                info_coin,
                info_coin_on,
                info_fav,
                info_fav_on,
                info_share,
                info_share_on,
                sidebar_wallpaper,
                top_bg,
                top_bg_hot,
                top_line,
                top_line_hot,
                top_text,
                top_text_dim,
                top_cell_hot,
                top_close_hot,
                icon_stroke,
                play_geometry,
                bitmaps: HashMap::new(),
                alpha_bitmaps: HashMap::new(),
                media_bitmaps: HashMap::new(),
                media_epoch: Instant::now(),
                preview_bg,
                gdi,
                styles,
                text_ok,
                width,
                height,
                surface_width,
                surface_height,
                layout_sidebar: false,
                layout_fullscreen: false,
                layout_sidebar_external: false,
                tab_pill_x: 0.0,
                tab_pill_target: 0.0,
                tab_pill_ready: false,
                comment_rows: Vec::new(),
                comment_list_height: 0.0,
                comment_layout_key: None,
                layout: Layout::new(width as f32, height as f32, s, false, false, false),
                frames: 0,
                presents: 0,
            })
        }
    }

    pub fn resize(&mut self, width: u32, height: u32, scale: f32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        // Tab switches and repeated sidebar opens ask for the same client size;
        // rebuilding the layout and waking the swapchain is pure overhead there.
        if width == self.width
            && height == self.height
            && (self.layout.scale - scale.max(0.75)).abs() < 1e-4
        {
            return Ok(());
        }
        // Grow the allocation only when the client really exceeds it. The
        // normal sidebar open/close changes the layout but keeps the surface,
        // so no ResizeBuffers (and no blank composition frame) happens there.
        if width > self.surface_width || height > self.surface_height {
            let surface_width = width.max(self.surface_width);
            let surface_height = height.max(self.surface_height);
            unsafe {
                let _ = self.d2d.SetTarget(None::<&ID2D1Image>);
                self.swap.ResizeBuffers(
                    0,
                    surface_width,
                    surface_height,
                    DXGI_FORMAT_UNKNOWN,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                )?;
            }
            self.surface_width = surface_width;
            self.surface_height = surface_height;
        }
        self.width = width;
        self.height = height;
        self.layout = Layout::new(
            width as f32,
            height as f32,
            scale,
            self.layout_sidebar,
            self.layout_fullscreen,
            self.layout_sidebar_external,
        );
        Ok(())
    }

    /// Recompute the hit regions when the right strip or fullscreen state
    /// changes. The swapchain itself does not need a resize.
    /// True while the sidebar's sliding tab pill is still easing toward the
    /// selected tab. The engine redraws at 60 Hz for the duration.
    pub fn sidebar_pill_animating(&self) -> bool {
        self.layout_sidebar
            && self.tab_pill_ready
            && (self.tab_pill_target - self.tab_pill_x).abs() > 0.4
    }

    pub fn set_chrome_state(
        &mut self,
        sidebar_open: bool,
        fullscreen: bool,
        sidebar_external: bool,
    ) {
        if self.layout_sidebar == sidebar_open
            && self.layout_fullscreen == fullscreen
            && self.layout_sidebar_external == sidebar_external
        {
            return;
        }
        self.layout_sidebar = sidebar_open;
        self.layout_fullscreen = fullscreen;
        self.layout_sidebar_external = sidebar_external;
        self.layout = Layout::new(
            self.width as f32,
            self.height as f32,
            self.layout.scale,
            sidebar_open,
            fullscreen,
            sidebar_external,
        );
    }

    /// Light theme paints the old white toolbar/popup/sidebar; the top strip
    /// stays dark (its own `top_*` brushes). Dark keeps the glass chrome.
    fn apply_sidebar_theme(&self, light: bool) {
        let colors: [D2D1_COLOR_F; 8] = if light {
            [
                color(32, 33, 38, 1.0),
                color(111, 108, 102, 1.0),
                color(162, 157, 148, 1.0),
                color(243, 239, 231, 0.96),
                color(31, 28, 23, 0.10),
                color(31, 28, 23, 0.055),
                color(31, 28, 23, 0.08),
                color(221, 214, 203, 1.0),
            ]
        } else {
            [
                color(241, 238, 230, 1.0),
                color(179, 175, 166, 1.0),
                color(125, 121, 113, 1.0),
                color(15, 16, 19, 0.96),
                color(255, 255, 255, 0.09),
                color(255, 255, 255, 0.06),
                color(255, 255, 255, 0.08),
                color(39, 40, 47, 1.0),
            ]
        };
        let chrome = if light {
            [
                color(250, 248, 244, 0.66), // chrome / player-bar
                color(255, 255, 255, 0.55), // chrome_soft
                color(255, 252, 246, 0.80), // panel
                color(0, 0, 0, 0.12),       // panel_border
                color(0, 0, 0, 0.063),      // chip
                color(0, 0, 0, 0.14),       // track
                color(38, 38, 44, 1.0),     // text
                color(95, 95, 104, 1.0),    // text_dim
                color(120, 120, 130, 1.0),  // text_faint
                color(255, 252, 246, 0.94), // stats_panel
                color(255, 252, 246, 0.88), // toast_bg
                color(0, 0, 0, 0.11),       // hover
            ]
        } else {
            [
                color(18, 19, 24, 0.64),
                color(24, 26, 32, 0.55),
                color(18, 20, 26, 0.80),
                color(58, 58, 68, 0.80),
                color(42, 42, 51, 1.0),
                color(58, 58, 68, 1.0),
                color(224, 224, 230, 1.0),
                color(154, 154, 162, 1.0),
                color(154, 154, 162, 0.70),
                color(8, 10, 15, 0.92),
                color(20, 22, 29, 0.88),
                color(58, 58, 68, 1.0),
            ]
        };
        unsafe {
            let _ = self.sidebar_text.SetColor(&colors[0]);
            let _ = self.sidebar_text_dim.SetColor(&colors[1]);
            let _ = self.sidebar_text_faint.SetColor(&colors[2]);
            let _ = self.sidebar_panel_bg.SetColor(&colors[3]);
            let _ = self.sidebar_panel_line.SetColor(&colors[4]);
            let _ = self.sidebar_chip.SetColor(&colors[5]);
            let _ = self.sidebar_hover.SetColor(&colors[6]);
            let _ = self.sidebar_avatar_bg.SetColor(&colors[7]);
            let wallpaper = if light {
                color(243, 239, 231, 1.0)
            } else {
                color(15, 16, 19, 1.0)
            };
            let _ = self.sidebar_wallpaper.SetColor(&wallpaper);
            let _ = self.chrome.SetColor(&chrome[0]);
            let _ = self.chrome_soft.SetColor(&chrome[1]);
            let _ = self.panel.SetColor(&chrome[2]);
            let _ = self.panel_border.SetColor(&chrome[3]);
            let _ = self.chip.SetColor(&chrome[4]);
            let _ = self.track.SetColor(&chrome[5]);
            let _ = self.grid_empty.SetColor(&if light {
                color(0, 0, 0, 0.12)
            } else {
                color(255, 255, 255, 0.14)
            });
            let _ = self.volume_glass.SetColor(&if light {
                color(250, 248, 244, 0.46)
            } else {
                color(15, 16, 19, 0.48)
            });
            let _ = self.volume_track.SetColor(&if light {
                color(0, 0, 0, 0.08)
            } else {
                color(255, 255, 255, 0.10)
            });
            let _ = self.text.SetColor(&chrome[6]);
            let _ = self.text_dim.SetColor(&chrome[7]);
            let _ = self.text_faint.SetColor(&chrome[8]);
            let _ = self.stats_panel.SetColor(&chrome[9]);
            let _ = self.toast_bg.SetColor(&chrome[10]);
            let _ = self.hover.SetColor(&chrome[11]);
            let accent = if light {
                color(0, 95, 184, 1.0)
            } else {
                color(62, 166, 255, 1.0)
            };
            let accent_fg = if light {
                color(255, 255, 255, 1.0)
            } else {
                color(11, 11, 11, 1.0)
            };
            let _ = self.accent.SetColor(&accent);
            let _ = self.accent_blue.SetColor(&accent);
            let _ = self.accent_fg.SetColor(&accent_fg);
            let aim_line = if light {
                color(198, 64, 58, 1.0)
            } else {
                color(255, 112, 102, 1.0)
            };
            let _ = self.aim_line.SetColor(&aim_line);
            // Keep these three in named locals. Passing `&color(...)` straight
            // into SetColor corrupted the brush color in release builds, which
            // made the precision panel's 清空 chip render as nothing at all.
            let danger_soft = if light {
                color(176, 80, 80, 1.0)
            } else {
                color(208, 160, 160, 1.0)
            };
            let danger_fill = if light {
                color(214, 96, 84, 0.22)
            } else {
                color(230, 120, 110, 0.26)
            };
            let danger_line = if light {
                color(176, 80, 80, 0.48)
            } else {
                color(230, 130, 120, 0.55)
            };
            let _ = self.danger_soft.SetColor(&danger_soft);
            let _ = self.danger_fill.SetColor(&danger_fill);
            let _ = self.danger_line.SetColor(&danger_line);
        }
    }

    /// Clear the overlay plane to a fully transparent frame. Used by the
    /// Electron-hosted popup, where the chrome is HTML and only video/danmaku
    /// should be visible.
    pub fn clear(&mut self) -> Result<()> {
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS(
                    D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0,
                ),
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap: ID2D1Bitmap1 =
                self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?;
            let image: ID2D1Image = bitmap.cast()?;
            self.d2d.SetTarget(&image);
            self.d2d.BeginDraw();
            self.d2d.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let _ = self.d2d.EndDraw(None, None);
            let _ = self.d2d.SetTarget(None::<&ID2D1Image>);
            drop(image);
            drop(bitmap);
        }
        let _ = present_ui(&self.swap);
        Ok(())
    }

    pub fn draw(&mut self, model: &UiModel) -> Result<()> {
        self.draw_with(model, false)
    }

    pub fn draw_sync(&mut self, model: &UiModel) -> Result<()> {
        self.draw_with(model, true)
    }

    /// Draw only the right lane into the external sidebar window. The layout
    /// still uses the player's width and `sidebar_external`, so the same
    /// `UiModel::pointer` coordinates and hit regions work in both windows.
    pub fn draw_sidebar_only(&mut self, model: &UiModel) -> Result<()> {
        let layout = self.layout;
        if self.frames == 0 {
            crate::log::line(&format!(
                "sidebar overlay first draw size={}x{} sidebar={}..{}",
                self.width, self.height, layout.sidebar.left, layout.sidebar.right
            ));
        }
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS(
                    D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0,
                ),
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap: ID2D1Bitmap1 =
                self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?;
            let image: ID2D1Image = bitmap.cast()?;
            self.d2d.SetTarget(&image);
            self.d2d.BeginDraw();
            self.apply_sidebar_theme(model.light_sidebar);
            self.d2d.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            if model.sidebar_open {
                self.draw_sidebar(model, &layout);
            }
            if let Err(error) = self.d2d.EndDraw(None, None) {
                crate::log::line(&format!("sidebar overlay EndDraw failed: {error:?}"));
            }
            let _ = self.d2d.SetTarget(None::<&ID2D1Image>);
            drop(image);
            drop(bitmap);
        }
        let presented = present_ui(&self.swap);
        if presented {
            self.presents = self.presents.saturating_add(1);
        }
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    fn draw_with(&mut self, model: &UiModel, sync: bool) -> Result<()> {
        let layout = self.layout;
        let s = layout.scale;
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS(
                    D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0,
                ),
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap: ID2D1Bitmap1 =
                self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?;
            let image: ID2D1Image = bitmap.cast()?;
            self.d2d.SetTarget(&image);
            self.d2d.BeginDraw();
            self.apply_sidebar_theme(model.light_sidebar);
            self.d2d.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            // Before the first frame the video layer has no pixels of its own.
            // Paint the entire stage as one opaque home-paper block, then the
            // picture is attached on top as soon as it arrives. Once a frame is
            // present only the letterbox/corner plate is needed.
            if model.splash {
                self.draw_home_backdrop(layout.stage, layout.stage, model.light_sidebar);
            } else if !model.video_backdrop {
                let (vx, vy, video_width, video_height) = layout.stage_video_bounds(
                    model.source_size.0,
                    model.source_size.1,
                    model.aspect,
                );
                let video = Rect {
                    left: vx,
                    top: vy,
                    right: vx + video_width,
                    bottom: vy + video_height,
                };
                let video_radius = if model.fullscreen || model.mini {
                    0.0
                } else {
                    16.0 * s
                };
                self.fill_stage_plate(
                    &layout,
                    video,
                    video_radius,
                    &self.sidebar_wallpaper,
                    model.light_sidebar,
                );
            }

            // The close button is part of the auto-hiding chrome: it appears
            // and disappears with the bottom toolbar instead of staying on
            // the picture.
            if !model.mini
                && !model.fullscreen
                && model.chrome_shown
                && !model.clip_open
                && !(model.sidebar_open && !model.sidebar_external)
            {
                self.draw_top_strip(model, &layout);
            }
            if model.sidebar_open && !model.sidebar_external && !model.mini && !model.clip_open {
                self.draw_sidebar(model, &layout);
            }
            if !model.mini && !model.clip_open && (model.chrome_shown || model.precision_mix > 0.001) {
                self.draw_bottom_panel(model, &layout);
            }
            if !model.mini && model.clip_open {
                self.draw_clip_page(model, &layout);
            }
            self.draw_volume_osd(model, &layout);
            if !model.mini {
                self.draw_cue(model, &layout);
            }
            if !model.mini && model.chrome_shown && model.loop_menu_open {
                self.draw_loop_menu(model, &layout);
            }
            if !model.mini && model.chrome_shown && model.danmaku_popup {
                self.draw_danmaku_popup(model, &layout);
            }

            if let Some(error) = &model.error {
                let card_w = 360.0 * s;
                let card_h = 156.0 * s;
                let cx = (layout.stage.left + layout.stage.right) * 0.5;
                let cy = (layout.stage.top + layout.stage.bottom) * 0.5;
                let card = Rect {
                    left: cx - card_w * 0.5,
                    top: (cy - card_h * 0.5).max(layout.top_bar.bottom + 8.0 * s),
                    right: cx + card_w * 0.5,
                    bottom: (cy - card_h * 0.5).max(layout.top_bar.bottom + 8.0 * s) + card_h,
                };
                self.draw_home_panel(card, 16.0 * s, card, model.light_sidebar);
                self.text_centered(
                    "播放中断",
                    Rect {
                        left: card.left + 18.0 * s,
                        top: card.top + 16.0 * s,
                        right: card.right - 18.0 * s,
                        bottom: card.top + 44.0 * s,
                    },
                    &self.tab_active_format,
                    &self.danger_soft,
                );
                self.text_wrapped(
                    &ellipsize(error, 80),
                    card.left + 20.0 * s,
                    card.top + 48.0 * s,
                    (card.width() - 40.0 * s).max(60.0),
                    44.0 * s,
                    &self.wrap_small,
                    &self.text_dim,
                );
                let retry = layout.error_retry;
                let hot = model
                    .pointer
                    .map(|(x, y)| retry.contains(x, y))
                    .unwrap_or(false);
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(retry),
                    radiusX: 8.0 * s,
                    radiusY: 8.0 * s,
                };
                self.d2d.FillRoundedRectangle(
                    &rounded,
                    if hot {
                        &self.accent
                    } else {
                        &self.accent_blue
                    },
                );
                self.text_centered(
                    if model.error_permanent { "关闭" } else { "重试" },
                    retry,
                    &self.body_format,
                    &self.accent_fg,
                );
            } else if model.splash || model.buffering {
                self.draw_loading_prompt(model, &layout);
            }
            if model.stats {
                self.draw_fps_hud(model, &layout);
            }

            if let Some(toast) = &model.toast {
                let toast_w =
                    (toast.text.chars().count() as f32 * 13.0 + 32.0).clamp(180.0, 520.0) * s;
                let bottom = if model.chrome_shown {
                    layout.panel.top - 18.0 * s
                } else {
                    layout.height - 24.0 * s
                };
                let rect = Rect {
                    left: (layout.width - toast_w) * 0.5,
                    top: bottom - 32.0 * s,
                    right: (layout.width + toast_w) * 0.5,
                    bottom,
                };
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 8.0 * s,
                    radiusY: 8.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
                self.d2d
                    .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
                self.text_centered(
                    &toast.text,
                    rect,
                    &self.small_format,
                    if toast.error {
                        &self.danger_soft
                    } else {
                        &self.text
                    },
                );
            }

            if let Some(undo) = &model.undo {
                self.draw_undo_toast(undo, &layout);
            }
            if let Some(menu) = &model.dm_menu {
                self.draw_dm_menu(model, menu, &layout);
            }

            // Paused and finished both mean "the picture is not running".
            // The frame alone carries that state; no centered card.
            if model.status.contains("暂停") || model.status.contains("结束") {
                self.draw_pause_frame(&layout, model);
            }

            if let Some(preview) = &model.comment_preview {
                self.draw_comment_preview(preview, &layout);
            }

            if let Err(error) = self.d2d.EndDraw(None, None) {
                crate::log::line(&format!("overlay EndDraw failed: {error:?}"));
            }
            let _ = self.d2d.SetTarget(None::<&ID2D1Image>);
            drop(image);
            drop(bitmap);
        }
        if sync {
            if crate::gpu::present_ui_sync(&self.swap) {
                self.presents = self.presents.saturating_add(1);
            }
        } else if present_ui(&self.swap) {
            self.presents = self.presents.saturating_add(1);
        }
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    pub fn presents(&self) -> u64 {
        self.presents
    }

    /// Electron-hosted popup only: one storyboard thumbnail floating above the
    /// HTML bar. The native chrome is hidden in this mode.
    pub fn draw_storyboard_preview(&mut self, image: &ImageData, fraction: f32) -> Result<()> {
        let layout = self.layout;
        let s = layout.scale;
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS(
                    D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0,
                ),
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap: ID2D1Bitmap1 =
                self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?;
            let image_target: ID2D1Image = bitmap.cast()?;
            self.d2d.SetTarget(&image_target);
            self.d2d.BeginDraw();
            self.d2d.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let w = 176.0 * s;
            let h = 99.0 * s;
            let stage = layout.stage;
            let left = (stage.left + (stage.width() - w) * fraction.clamp(0.0, 1.0))
                .clamp(stage.left + 8.0 * s, stage.right - w - 8.0 * s);
            let top = stage.bottom - h - 86.0 * s;
            let frame = Rect {
                left,
                top,
                right: left + w,
                bottom: top + h,
            };
            let _ = self.draw_image(image, frame);
            self.stroke_rect(frame, 1.0 * s, &self.panel_border);
            let _ = self.d2d.EndDraw(None, None);
            let _ = self.d2d.SetTarget(None::<&ID2D1Image>);
            drop(image_target);
            drop(bitmap);
        }
        let _ = present_ui(&self.swap);
        Ok(())
    }

    unsafe fn draw_fps_hud(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let width = 360.0 * s;
        let height = 126.0 * s;
        // Keep the right-edge volume strip clear: the HUD ends just left of
        // it, and stays out of the sidebar when the lane covers the picture.
        let right = layout.uncovered_right(model.sidebar_open) - 56.0 * s;
        // Bottom-right corner, above the floating toolbar so the controls stay
        // clear even on a narrow window.
        let bottom = (layout.panel.top - 10.0 * s)
            .max(layout.stage.top + height + 8.0 * s);
        let top = bottom - height;
        let rect = Rect {
            left: right - width,
            top,
            right,
            bottom,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&rounded, &self.sidebar_panel_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.sidebar_panel_line, 1.0 * s, None);
        let ms = if model.fps > 0.5 {
            1000.0 / model.fps
        } else {
            0.0
        };
        let line_h = 17.0 * s;
        let mut line_top = rect.top + 3.0 * s;
        let video_bitrate = model.video_bitrate;
        let total_bps = model.video_bitrate + model.audio_bitrate;
        let network = if model.cache_complete {
            // The whole video representation is on disk; there is no live
            // transfer to report. Keep the stream demand visible after the
            // dash so the line still explains the bitrate.
            if total_bps > 0 {
                format!("— / {}", format_bitrate(video_bitrate))
            } else {
                "—".to_string()
            }
        } else if model.net_bps > 0.0 {
            // Actual cache worker read rate in bits per second, plus how many
            // times the stream's own demand that is. The scheduler targets
            // 1.5x; this line makes it visible instead of guessing.
            let ratio = if total_bps > 0 {
                model.net_bps * 8.0 / total_bps as f64
            } else {
                0.0
            };
            if total_bps > 0 {
                format!(
                    "{} / {} ({:.1}×)",
                    format_bitrate((model.net_bps * 8.0).round() as u64),
                    format_bitrate(video_bitrate),
                    ratio
                )
            } else {
                format!(
                    "{} / {}",
                    format_bitrate((model.net_bps * 8.0).round() as u64),
                    format_bitrate(video_bitrate)
                )
            }
        } else if total_bps > 0 {
            // First second after open: fall back to the stream's demand until
            // the process read counter has a baseline.
            let demand_bps = (total_bps as f64 * model.speed as f64).round() as u64;
            format!(
                "{} / {}",
                format_bitrate(demand_bps),
                format_bitrate(video_bitrate)
            )
        } else {
            "— / —".to_string()
        };
        let fps = if model.source_fps > 1.0 {
            model.source_fps
        } else {
            30.0
        };
        // The cache lead is a real duration, not a percentage: show the whole
        // downloaded span even when it is longer than a minute. Complete media
        // reports its remaining duration / the whole next part.
        let duration_text = |seconds: f64| {
            if seconds < 60.0 {
                format!("{seconds:.1} s")
            } else {
                format_time((seconds * 1000.0).round() as u64)
            }
        };
        let decoded = (model.queue_len as f64 + 1.0) / fps;
        let buffered = model.net_lead_s.max(decoded);
        let next_preload = match model.next_preload_s {
            Some(seconds) => duration_text(seconds),
            None => "—".to_string(),
        };
        let resolution = format!(
            "源{}×{}/解{}×{}/屏{}×{}",
            model.source_resolution.0,
            model.source_resolution.1,
            model.decode_resolution.0,
            model.decode_resolution.1,
            model.screen_resolution.0,
            model.screen_resolution.1
        );
        let lines = [
            format!("画面帧率  {:.1} · {:.1} ms", model.fps, ms),
            format!("弹幕帧率  {:.1}", model.danmaku_fps),
            format!("界面帧率  {:.1}", model.ui_fps),
            format!("分辨率    {resolution}"),
            format!("网络      {network}"),
            format!("缓冲长度  {}", duration_text(buffered)),
            format!("下集预载  {next_preload}"),
        ];
        for text in lines {
            self.text(
                &text,
                rect.left + 10.0 * s,
                line_top,
                rect.width() - 20.0 * s,
                &self.hud_format,
                &self.sidebar_text_dim,
            );
            line_top += line_h;
        }
    }

    unsafe fn draw_top_strip(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let rect = layout.top_close;
        let hot = model
            .pointer
            .map(|(x, y)| rect.contains(x, y))
            .unwrap_or(false);
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        // One close button, on the same warm paper as the sidebar and the
        // toolbar. No dark glass capsule, no minimize/maximize cells.
        self.d2d.FillRoundedRectangle(
            &rounded,
            if hot {
                &self.top_close_hot
            } else {
                &self.sidebar_panel_bg
            },
        );
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if hot {
                &self.top_close_hot
            } else {
                &self.sidebar_panel_line
            },
            1.0 * s,
            None,
        );
        let ink = if hot {
            &self.top_text
        } else {
            &self.sidebar_text_dim
        };
        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;
        let k = if hot { 1.08 } else { 1.0 };
        let d = 5.0 * s * k;
        self.line(cx - d, cy - d, cx + d, cy + d, 1.6 * s, ink);
        self.line(cx - d, cy + d, cx + d, cy - d, 1.6 * s, ink);
    }

    /// Solid theme surface for the splash, letterbox plate and sidebar. The
    /// old paper glows and dot texture are gone; `light` picks the theme fill.
    unsafe fn draw_home_backdrop(&self, area: Rect, _origin: Rect, light: bool) {
        self.fill(
            area,
            if light {
                &self.window_bg_light
            } else {
                &self.window_bg
            },
        );
    }

    /// Home-page surface for the sidebar lane: warm paper, the same three
    /// wallpaper glows as the shell, and the faint dot texture. The lane is
    /// full height and flush with the picture; only the window's rounded edge
    /// clips its outer corners.
    unsafe fn draw_sidebar_wallpaper(&self, layout: &Layout, light: bool) {
        // Sample the same backdrop geometry as the letterbox bars. The lane is
        // flush with the stage, so the glows and dots continue across the seam
        // instead of starting a second wallpaper inside the sidebar.
        self.draw_home_backdrop(layout.sidebar, layout.stage, light);
    }

    unsafe fn draw_sidebar(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        self.draw_sidebar_wallpaper(layout, model.light_sidebar);
        // Hairline seam: the lane reads as its own pane beside the picture in
        // windowed mode and as the edge of the panel covering it in fullscreen.
        self.fill(
            Rect {
                left: layout.sidebar.left,
                top: layout.sidebar.top,
                right: layout.sidebar.left + 1.0 * s,
                bottom: layout.sidebar.bottom,
            },
            &self.sidebar_panel_line,
        );
        // The selected tab sits on one shared ink pill that slides between
        // slots, mirroring the home-page bottom navigation.
        if let Some(index) = model.sidebar_tab.tab_index() {
            let tab = layout.sidebar_tabs[index];
            let target = tab.left + 4.0 * s;
            let width = (tab.width() - 8.0 * s).max(36.0 * s);
            if !self.tab_pill_ready {
                self.tab_pill_x = target;
                self.tab_pill_ready = true;
            }
            self.tab_pill_target = target;
            let diff = target - self.tab_pill_x;
            if diff.abs() <= 0.4 * s {
                self.tab_pill_x = target;
            } else {
                self.tab_pill_x += diff * 0.30;
            }
            let pill = Rect {
                left: self.tab_pill_x,
                top: tab.top + 4.0 * s,
                right: self.tab_pill_x + width,
                bottom: tab.bottom - 4.0 * s,
            };
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(pill),
                radiusX: 9.0 * s,
                radiusY: 9.0 * s,
            };
            self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_text);
        }
        for (index, rect) in layout.sidebar_tabs.iter().enumerate() {
            let tab = SidebarTab::from_index(index);
            let active = model.sidebar_tab == tab
                || (model.sidebar_tab == SidebarTab::History && tab == SidebarTab::Comments);
            self.text_centered(
                tab.label(),
                *rect,
                if active {
                    &self.tab_active_format
                } else {
                    &self.tab_format
                },
                if active {
                    &self.sidebar_wallpaper
                } else {
                    &self.sidebar_text_dim
                },
            );
        }
        let clip = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: layout.sidebar.left,
            top: layout.sidebar.top + 52.0 * s,
            right: layout.sidebar.right,
            bottom: layout.sidebar.bottom,
        };
        self.d2d
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        match model.sidebar_tab {
            SidebarTab::Info => self.draw_info(model, layout),
            SidebarTab::Episodes => self.draw_episodes(model, layout),
            SidebarTab::Related => self.draw_related(model, layout),
            SidebarTab::Comments => self.draw_comments(model, layout),
            SidebarTab::History => self.draw_history(model, layout),
            SidebarTab::Performance => self.draw_performance(model, layout),
            SidebarTab::Settings => self.draw_settings(model, layout),
        }
        self.d2d.PopAxisAlignedClip();
    }

    unsafe fn draw_info(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let Some(info) = &model.info else {
            self.text_centered(
                "正在加载视频信息…",
                Rect {
                    left: content.left,
                    top: content.top + 80.0 * s,
                    right: content.right,
                    bottom: content.top + 104.0 * s,
                },
                &self.small_format,
                &self.sidebar_text_faint,
            );
            return;
        };
        // The hero keeps its proportions and the description gets the rest;
        // wheel scrolling moves the whole info column under the fixed tabs.
        let scroll = model.sidebar_scroll;
        let shifted = |rect: Rect| Rect {
            top: rect.top - scroll,
            bottom: rect.bottom - scroll,
            ..rect
        };

        // Full-width hero cover. It is the first thing the eye lands on; the
        // title follows on paper instead of being squeezed beside a stamp.
        let cover = shifted(layout.info_cover);
        let cover_drawn = info
            .cover
            .as_ref()
            .map(|image| self.draw_image_rounded(image, cover, 10.0 * s))
            .unwrap_or(false);
        if !cover_drawn {
            self.cover_placeholder(cover);
        }

        let title_rect = shifted(layout.info_title);
        let title = if info.title.trim().is_empty() {
            "未命名视频"
        } else {
            info.title.as_str()
        };
        // Anchor the title to the bottom of its two-line slot: a one-line
        // title then sits right above the UP card instead of leaving a blank
        // paragraph between them.
        let title_lines = self
            .wrap_with_format(title, title_rect.width(), &self.title_format)
            .len()
            .max(1) as f32;
        let title_line_h = self
            .styles
            .get(&(windows::core::Interface::as_raw(&self.title_format) as usize))
            .map(|style| style.line_height)
            .unwrap_or(23.0 * s);
        let title_drawn_h = (title_lines * title_line_h).min(title_rect.height());
        let title_top = title_rect.top + (title_rect.height() - title_drawn_h).max(0.0);
        self.text_wrapped(
            title,
            title_rect.left,
            title_top,
            title_rect.width(),
            title_drawn_h.max(title_line_h),
            &self.title_format,
            if info.title.trim().is_empty() {
                &self.sidebar_text_faint
            } else {
                &self.sidebar_text
            },
        );

        // Uploader card: the mobile owner deck flattened for mouse input. A
        // joint submission shows the selected collaborator with pager dots;
        // dots switch owners, clicking the card opens the selected profile.
        let owner_rect = shifted(layout.info_owner);
        let owner_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(owner_rect),
            radiusX: 18.0 * s,
            radiusY: 18.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&owner_round, &self.sidebar_chip);
        let owners = &info.owners;
        let owner_count = owners.len();
        let owner_index = if owner_count > 0 {
            info.owner_index.min(owner_count - 1)
        } else {
            0
        };
        let selected_owner = owners.get(owner_index);
        let owner_missing = owner_count == 0 && info.owner.trim().is_empty();
        let owner = selected_owner
            .map(|entry| entry.name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                if info.owner.trim().is_empty() {
                    "未知 UP 主"
                } else {
                    info.owner.as_str()
                }
            });
        let owner_mid = selected_owner
            .map(|entry| entry.mid)
            .unwrap_or(info.owner_mid);
        let owner_role = selected_owner
            .map(|entry| entry.role.trim())
            .unwrap_or("");
        let owner_face = if owner_count > 0 {
            selected_owner.and_then(|entry| entry.face.as_ref())
        } else {
            info.owner_face.as_ref()
        };
        let ring_size = 60.0 * s;
        let avatar_size = 54.0 * s;
        let ring = Rect {
            left: owner_rect.left + 16.0 * s,
            top: owner_rect.top + (owner_rect.height() - ring_size) * 0.5,
            right: owner_rect.left + 16.0 * s + ring_size,
            bottom: owner_rect.top + (owner_rect.height() + ring_size) * 0.5,
        };
        let avatar = Rect {
            left: ring.left + (ring_size - avatar_size) * 0.5,
            top: ring.top + (ring_size - avatar_size) * 0.5,
            right: ring.right - (ring_size - avatar_size) * 0.5,
            bottom: ring.bottom - (ring_size - avatar_size) * 0.5,
        };
        let avatar_center = Vector2::new(
            (avatar.left + avatar.right) * 0.5,
            (avatar.top + avatar.bottom) * 0.5,
        );
        self.d2d.FillEllipse(
            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: avatar_center,
                radiusX: ring_size * 0.5,
                radiusY: ring_size * 0.5,
            },
            &self.sidebar_avatar_bg,
        );
        let face_drawn = owner_face
            .map(|image| self.draw_image_circular(image, avatar))
            .unwrap_or(false);
        if !face_drawn {
            self.d2d.FillEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: Vector2::new(avatar_center.X, avatar_center.Y - 9.0 * s),
                    radiusX: 8.2 * s,
                    radiusY: 8.2 * s,
                },
                &self.sidebar_text_dim,
            );
            let shoulders = Rect {
                left: avatar_center.X - 15.0 * s,
                top: avatar_center.Y + 4.0 * s,
                right: avatar_center.X + 15.0 * s,
                bottom: avatar_center.Y + 23.0 * s,
            };
            let shoulders_round = D2D1_ROUNDED_RECT {
                rect: to_d2d(shoulders),
                radiusX: 12.0 * s,
                radiusY: 12.0 * s,
            };
            self.d2d
                .FillRoundedRectangle(&shoulders_round, &self.sidebar_text_dim);
        }
        let name_left = ring.right + 12.0 * s;
        self.text_box(
            owner,
            Rect {
                left: name_left,
                top: owner_rect.top + 30.0 * s,
                right: owner_rect.right - 64.0 * s,
                bottom: owner_rect.top + 56.0 * s,
            },
            &self.title_format,
            if owner_missing {
                &self.sidebar_text_faint
            } else {
                &self.sidebar_text
            },
            0,
        );
        let mut owner_meta = if owner_mid > 0 {
            format!("UID {owner_mid}")
        } else {
            "UP主".to_string()
        };
        if owner_count > 1 && !owner_role.is_empty() && owner_role != "UP主" {
            owner_meta.push_str(" · ");
            owner_meta.push_str(owner_role);
        }
        self.text_box(
            &owner_meta,
            Rect {
                left: name_left,
                top: owner_rect.top + 58.0 * s,
                right: owner_rect.right - 64.0 * s,
                bottom: owner_rect.top + 78.0 * s,
            },
            &self.info_label_format,
            &self.sidebar_text_dim,
            0,
        );
        let owner_tag = if owner_count > 1 {
            format!("{} / {}", owner_index + 1, owner_count)
        } else {
            "UP主".to_string()
        };
        self.text_box(
            &owner_tag,
            Rect {
                left: owner_rect.right - 56.0 * s,
                top: owner_rect.top + 44.0 * s,
                right: owner_rect.right - 16.0 * s,
                bottom: owner_rect.top + 64.0 * s,
            },
            &self.info_label_format,
            &self.sidebar_text_faint,
            2,
        );
        if owner_count > 1 {
            for (index, dot) in owner_dot_rects(owner_rect, s, owner_count)
                .iter()
                .enumerate()
            {
                let active = index == owner_index;
                let hot = model
                    .pointer
                    .map(|(x, y)| dot.contains(x, y))
                    .unwrap_or(false);
                let radius = if active {
                    2.9 * s
                } else if hot {
                    2.5 * s
                } else {
                    2.1 * s
                };
                let brush = if active {
                    &self.accent_blue
                } else if hot {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_faint
                };
                self.d2d.FillEllipse(
                    &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                        point: Vector2::new(
                            (dot.left + dot.right) * 0.5,
                            (dot.top + dot.bottom) * 0.5,
                        ),
                        radiusX: radius,
                        radiusY: radius,
                    },
                    brush,
                );
            }
        }

        // Meta row: BVID + copy on the left, play count and date on the right.
        let stats = shifted(layout.info_stats);
        let id_rect = shifted(layout.info_id);
        let id_copy = shifted(layout.info_id_copy);
        let has_id = !info.video_id.trim().is_empty();
        // One shared line box and one text style for BVID, play count and
        // date, so their baselines, colour and spacing match.
        self.text_box(
            if has_id { info.video_id.as_str() } else { "—" },
            Rect {
                left: id_rect.left,
                top: stats.top,
                right: id_copy.left - 2.0 * s,
                bottom: stats.bottom,
            },
            &self.info_label_format,
            &self.sidebar_text_dim,
            0,
        );
        let copy_hot = model
            .pointer
            .map(|(x, y)| id_copy.contains(x, y))
            .unwrap_or(false);
        self.draw_copy_icon(
            id_copy,
            s,
            if copy_hot {
                &self.accent_blue
            } else {
                &self.sidebar_text_dim
            },
        );
        let play = format!("{} 播放", compact_number(info.views));
        self.text_box(
            &play,
            Rect {
                left: content.right - 186.0 * s,
                top: stats.top,
                right: content.right - 94.0 * s,
                bottom: stats.bottom,
            },
            &self.info_label_format,
            &self.sidebar_text_dim,
            2,
        );
        let date = format_date(info.pubdate);
        if !date.is_empty() {
            self.text_box(
                &date,
                Rect {
                    left: content.right - 88.0 * s,
                    top: stats.top,
                    right: content.right,
                    bottom: stats.bottom,
                },
                &self.info_label_format,
                &self.sidebar_text_dim,
                2,
            );
        }

        // Four equal action cells, like the iOS detail page: icon over count,
        // with 分享 as the fourth cell and no count.
        let counts = [info.likes, info.coins, info.favorites, 0];
        let active = [model.liked, model.coined, model.favorited, false];
        for (index, rect) in layout.info_actions.iter().enumerate() {
            let rect = shifted(*rect);
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(rect),
                radiusX: 12.0 * s,
                radiusY: 12.0 * s,
            };
            self.d2d.FillRoundedRectangle(
                &rounded,
                if hot {
                    &self.sidebar_hover
                } else {
                    &self.sidebar_chip
                },
            );
            let anim = model.action_anim.get(index).copied().unwrap_or(0.0);
            let cx = (rect.left + rect.right) * 0.5;
            let icon_y = rect.top + 25.0 * s;
            let (resting, active_ink) = match index {
                0 => (&self.info_like, &self.info_like_on),
                1 => (&self.info_coin, &self.info_coin_on),
                2 => (&self.info_fav, &self.info_fav_on),
                _ => (&self.info_share, &self.info_share_on),
            };
            let ink = if active.get(index).copied().unwrap_or(false) {
                active_ink
            } else {
                resting
            };
            match index {
                0 => {
                    // iOS spring: 0.7 -> 1 on like, 1.18 -> 1 on unlike, with
                    // a 1.5px expanding ring on the liked transition.
                    let scale = if anim <= 0.0 || anim >= 1.0 {
                        1.0
                    } else if model.action_anim_on.get(0).copied().unwrap_or(false) {
                        1.0 - 0.3 * (1.0 - anim).powi(2)
                    } else {
                        1.18 - 0.18 * anim
                    };
                    let icon_s = s * scale;
                    if model.liked {
                        self.icon_thumb_filled(cx, icon_y, icon_s, ink);
                    } else {
                        self.icon_thumb(cx, icon_y, icon_s, ink);
                    }
                    if model.liked && anim > 0.0 && anim < 0.92 {
                        let radius = (15.0 + 16.5 * anim) * s;
                        let alpha = (1.0 - anim) * 0.75;
                        let _ = self.info_like_on.SetOpacity(alpha);
                        self.d2d.DrawEllipse(
                            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                                point: Vector2::new(cx, icon_y),
                                radiusX: radius,
                                radiusY: radius,
                            },
                            &self.info_like_on,
                            1.5 * s,
                            None,
                        );
                        let _ = self.info_like_on.SetOpacity(1.0);
                    }
                }
                1 => {
                    let shake_x = if model.coin_shake > 0.0 && model.coin_shake < 1.0 {
                        let wave = (model.coin_shake * std::f32::consts::TAU * 2.0).sin();
                        wave * (1.0 - model.coin_shake) * 4.0 * s
                    } else {
                        0.0
                    };
                    self.icon_coin_action(
                        cx + shake_x,
                        icon_y,
                        s,
                        model.coins,
                        anim,
                        model.action_anim_on.get(1).copied().unwrap_or(false),
                    );
                }
                2 => self.icon_star_fill(cx, icon_y, s, ink, model.favorited),
                _ => self.icon_share(cx, icon_y, s, ink),
            }
            let label = if index == 3 {
                if model.share_copied {
                    "已复制".to_string()
                } else {
                    "分享".to_string()
                }
            } else {
                compact_number(counts[index])
            };
            self.text_centered(
                &label,
                Rect {
                    left: rect.left + 4.0 * s,
                    top: rect.top + 44.0 * s,
                    right: rect.right - 4.0 * s,
                    bottom: rect.top + 64.0 * s,
                },
                &self.info_label_format,
                &self.sidebar_text_dim,
            );
        }

        // 简介: the description card owns the rest of the info column.
        let description = if info.description.trim().is_empty() {
            "暂无简介"
        } else {
            info.description.trim()
        };
        // The description mask is measured against its full text height, not
        // the changing viewport. The box moves with the scroll and the lane
        // clip cuts it; a per-frame changing height would re-rasterise every
        // line and make the sidebar stutter.
        let desc_top = layout.info_description.top - scroll;
        let desc_height = self
            .info_description_height(description, layout.info_description.width())
            .max(8.0 * s);
        if desc_height > 8.0 * s {
            self.text_wrapped(
                description,
                layout.info_description.left,
                desc_top,
                layout.info_description.width(),
                desc_height,
                &self.info_body_format,
                if info.description.trim().is_empty() {
                    &self.sidebar_text_faint
                } else {
                    &self.sidebar_text_dim
                },
            );
        }

        self.draw_fav_picker(model, layout);
    }

    /// The in-sidebar favourite drawer and its centred create dialog. It is
    /// painted last inside the info tab so it covers the hero and scrolls
    /// nothing behind it.
    unsafe fn draw_fav_picker(&self, model: &UiModel, layout: &Layout) {
        let Some(picker) = &model.fav_picker else {
            return;
        };
        let s = layout.scale;
        let content = layout.sidebar_content;
        let card = layout.fav_picker;
        let pointer = model.pointer;

        // Dim the info page under the drawer.
        let _ = self.sidebar_wallpaper.SetOpacity(0.62);
        self.fill(content, &self.sidebar_wallpaper);
        let _ = self.sidebar_wallpaper.SetOpacity(1.0);

        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(card),
            radiusX: 14.0 * s,
            radiusY: 14.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_panel_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.sidebar_panel_line, 1.0 * s, None);

        self.text_box(
            "收藏到",
            Rect {
                left: card.left + 16.0 * s,
                top: card.top + 12.0 * s,
                right: card.right - 56.0 * s,
                bottom: card.top + 42.0 * s,
            },
            &self.comment_author_format,
            &self.sidebar_text,
            0,
        );
        let selected = picker.folders.iter().filter(|folder| folder.member).count();
        self.text_right(
            &format!("已选 {selected} 个"),
            layout.fav_picker_close.left - 4.0 * s,
            card.top + 18.0 * s,
            (layout.fav_picker_close.left - card.left - 24.0 * s).max(20.0),
            &self.info_label_format,
            &self.sidebar_text_faint,
        );
        let close_cx = (layout.fav_picker_close.left + layout.fav_picker_close.right) * 0.5;
        let close_cy = (layout.fav_picker_close.top + layout.fav_picker_close.bottom) * 0.5;
        let close_hot = pointer
            .map(|(x, y)| layout.fav_picker_close.contains(x, y))
            .unwrap_or(false);
        if close_hot {
            let close_bg = Rect {
                left: close_cx - 13.0 * s,
                top: close_cy - 13.0 * s,
                right: close_cx + 13.0 * s,
                bottom: close_cy + 13.0 * s,
            };
            self.fill(
                close_bg,
                if close_hot {
                    &self.sidebar_hover
                } else {
                    &self.sidebar_chip
                },
            );
        }
        self.icon_path(
            "M 4 4 L 12 12 M 12 4 L 4 12",
            16.0,
            16.0,
            close_cx,
            close_cy,
            s,
            if close_hot {
                &self.sidebar_text
            } else {
                &self.sidebar_text_dim
            },
            1.5 * s,
            false,
        );
        self.line(
            card.left + 16.0 * s,
            card.top + 48.0 * s,
            card.right - 16.0 * s,
            card.top + 48.0 * s,
            1.0 * s,
            &self.sidebar_panel_line,
        );

        let list = layout.fav_picker_list;
        let list_clip = to_d2d(list);
        self.d2d
            .PushAxisAlignedClip(&list_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        if picker.folders.is_empty() {
            let status = if picker.loading {
                "正在加载收藏夹…".to_string()
            } else if let Some(error) = &picker.error {
                error.clone()
            } else {
                "还没有收藏夹".to_string()
            };
            self.text_centered(
                &status,
                Rect {
                    left: list.left + 8.0 * s,
                    top: list.top + 28.0 * s,
                    right: list.right - 8.0 * s,
                    bottom: list.top + 96.0 * s,
                },
                &self.small_format,
                if picker.error.is_some() {
                    &self.danger_soft
                } else {
                    &self.sidebar_text_faint
                },
            );
        } else {
            for (index, folder) in picker.folders.iter().enumerate() {
                let row = layout.fav_picker_row(index, picker.scroll);
                if row.bottom < list.top || row.top > list.bottom {
                    continue;
                }
                let hot = pointer
                    .map(|(x, y)| row.contains(x, y))
                    .unwrap_or(false);
                if folder.member || hot {
                    let row_round = D2D1_ROUNDED_RECT {
                        rect: to_d2d(row),
                        radiusX: 9.0 * s,
                        radiusY: 9.0 * s,
                    };
                    self.d2d.FillRoundedRectangle(
                        &row_round,
                        if folder.member {
                            &self.sidebar_chip
                        } else {
                            &self.sidebar_hover
                        },
                    );
                }
                let name_ink = if folder.member {
                    &self.accent_blue
                } else {
                    &self.sidebar_text
                };
                let ink = if folder.busy {
                    &self.sidebar_text_faint
                } else {
                    name_ink
                };
                self.text_box(
                    &folder.name,
                    Rect {
                        left: row.left + 12.0 * s,
                        top: row.top + 8.0 * s,
                        right: row.right - 38.0 * s,
                        bottom: row.top + 32.0 * s,
                    },
                    &self.comment_author_format,
                    ink,
                    0,
                );
                self.text_box(
                    &format!("{} 个内容", folder.count),
                    Rect {
                        left: row.left + 12.0 * s,
                        top: row.top + 30.0 * s,
                        right: row.right - 38.0 * s,
                        bottom: row.top + 50.0 * s,
                    },
                    &self.info_label_format,
                    &self.sidebar_text_faint,
                    0,
                );
                let check_cx = row.right - 24.0 * s;
                let check_cy = (row.top + row.bottom) * 0.5;
                if folder.member {
                    self.d2d.FillEllipse(
                        &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                            point: Vector2::new(check_cx, check_cy),
                            radiusX: 9.0 * s,
                            radiusY: 9.0 * s,
                        },
                        &self.accent_blue,
                    );
                    self.icon_path(
                        "M 4.5 8.2 L 6.8 10.5 L 11.5 5.5",
                        16.0,
                        16.0,
                        check_cx,
                        check_cy,
                        s,
                        &self.accent_fg,
                        1.6 * s,
                        false,
                    );
                } else {
                    self.d2d.DrawEllipse(
                        &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                            point: Vector2::new(check_cx, check_cy),
                            radiusX: 8.5 * s,
                            radiusY: 8.5 * s,
                        },
                        &self.sidebar_text_faint,
                        1.2 * s,
                        None,
                    );
                }
            }
        }
        self.d2d.PopAxisAlignedClip();

        let new_hot = pointer
            .map(|(x, y)| layout.fav_picker_new.contains(x, y))
            .unwrap_or(false);
        let new_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(layout.fav_picker_new),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &new_round,
            if new_hot {
                &self.sidebar_hover
            } else {
                &self.sidebar_chip
            },
        );
        let plus_cx = layout.fav_picker_new.left + 20.0 * s;
        let plus_cy = (layout.fav_picker_new.top + layout.fav_picker_new.bottom) * 0.5;
        self.icon_path(
            "M 8 3 L 8 13 M 3 8 L 13 8",
            16.0,
            16.0,
            plus_cx,
            plus_cy,
            s,
            &self.accent_blue,
            1.6 * s,
            false,
        );
        self.text_box(
            "新建收藏夹",
            Rect {
                left: plus_cx + 14.0 * s,
                top: layout.fav_picker_new.top,
                right: layout.fav_picker_new.right - 10.0 * s,
                bottom: layout.fav_picker_new.bottom,
            },
            &self.comment_author_format,
            &self.accent_blue,
            0,
        );

        if !picker.creating {
            return;
        }

        // Centred create dialog over the drawer, mirroring the iOS alert.
        let _ = self.sidebar_wallpaper.SetOpacity(0.48);
        self.fill(content, &self.sidebar_wallpaper);
        let _ = self.sidebar_wallpaper.SetOpacity(1.0);
        let dialog = layout.fav_create_card;
        let dialog_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(dialog),
            radiusX: 12.0 * s,
            radiusY: 12.0 * s,
        };
        // Opaque paper: the drawer rows must not read through the alert.
        self.d2d
            .FillRoundedRectangle(&dialog_round, &self.sidebar_wallpaper);
        self.d2d
            .DrawRoundedRectangle(&dialog_round, &self.sidebar_panel_line, 1.0 * s, None);
        self.text_centered(
            "新建收藏夹",
            Rect {
                left: dialog.left + 16.0 * s,
                top: dialog.top + 14.0 * s,
                right: dialog.right - 16.0 * s,
                bottom: dialog.top + 42.0 * s,
            },
            &self.comment_author_format,
            &self.sidebar_text,
        );
        let input = layout.fav_create_input;
        let input_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(input),
            radiusX: 8.0 * s,
            radiusY: 8.0 * s,
        };
        self.d2d.FillRoundedRectangle(&input_round, &self.sidebar_chip);
        self.d2d.DrawRoundedRectangle(
            &input_round,
            if picker.name_focus {
                &self.accent_blue
            } else {
                &self.sidebar_panel_line
            },
            if picker.name_focus { 1.4 * s } else { 1.0 * s },
            None,
        );
        let name = picker.name.trim_end();
        let placeholder = name.is_empty();
        self.text_box(
            if placeholder { "收藏夹名称" } else { name },
            Rect {
                left: input.left + 10.0 * s,
                top: input.top + 4.0 * s,
                right: input.right - 10.0 * s,
                bottom: input.bottom - 4.0 * s,
            },
            &self.comment_author_format,
            if placeholder {
                &self.sidebar_text_faint
            } else {
                &self.sidebar_text
            },
            0,
        );
        if picker.name_focus && !picker.create_busy {
            let caret_x = (input.left + 10.0 * s
                + self.text_width(name, &self.comment_author_format)
                + 1.0 * s)
                .min(input.right - 10.0 * s);
            self.line(
                caret_x,
                input.top + 10.0 * s,
                caret_x,
                input.bottom - 10.0 * s,
                1.4 * s,
                &self.accent_blue,
            );
        }
        if let Some(error) = &picker.create_error {
            self.text_box(
                error,
                Rect {
                    left: dialog.left + 16.0 * s,
                    top: input.bottom + 2.0 * s,
                    right: dialog.right - 16.0 * s,
                    bottom: input.bottom + 24.0 * s,
                },
                &self.info_label_format,
                &self.danger_soft,
                0,
            );
        }
        let cancel = layout.fav_create_cancel;
        let cancel_hot = pointer
            .map(|(x, y)| cancel.contains(x, y))
            .unwrap_or(false);
        let cancel_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(cancel),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &cancel_round,
            if cancel_hot {
                &self.sidebar_hover
            } else {
                &self.sidebar_chip
            },
        );
        self.text_centered(
            "取消",
            cancel,
            &self.comment_author_format,
            &self.sidebar_text,
        );
        let submit = layout.fav_create_submit;
        let submit_enabled = !picker.create_busy && !picker.name.trim().is_empty();
        let submit_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(submit),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        let _ = self
            .accent_blue
            .SetOpacity(if submit_enabled { 1.0 } else { 0.42 });
        self.d2d.FillRoundedRectangle(&submit_round, &self.accent_blue);
        let _ = self.accent_blue.SetOpacity(1.0);
        self.text_centered(
            if picker.create_busy {
                "创建中…"
            } else {
                "创建"
            },
            submit,
            &self.comment_author_format,
            &self.accent_fg,
        );
    }

    unsafe fn cover_placeholder(&self, rect: Rect) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 10.0 * self.layout.scale,
            radiusY: 10.0 * self.layout.scale,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_chip);
        self.text_centered(
            "暂无封面",
            rect,
            &self.small_format,
            &self.sidebar_text_faint,
        );
    }

    unsafe fn draw_episodes(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let pages = if model.pages.is_empty() {
            model
                .info
                .as_ref()
                .map(|info| info.pages.as_slice())
                .unwrap_or(&[])
        } else {
            model.pages.as_slice()
        };
        if pages.is_empty() {
            self.text(
                "暂无分P信息",
                content.left + 2.0 * s,
                content.top + 66.0 * s,
                content.width(),
                &self.comment_body_format,
                &self.sidebar_text_dim,
            );
            self.draw_sidebar_section_header("选集", "0 个分P", layout, model.sidebar_scroll);
            return;
        }
        let current = if model.current_page < pages.len() {
            model.current_page
        } else {
            model
                .info
                .as_ref()
                .map(|info| info.current_page)
                .unwrap_or(0)
        };
        let content_h = pages.len() as f32 * 52.0 * s;
        let visible_h = (content.height() - 60.0 * s).max(1.0);
        let max_scroll = (content_h - visible_h).max(0.0);
        let scroll = model.sidebar_scroll.clamp(0.0, max_scroll);
        for (index, page) in pages.iter().enumerate() {
            let rect = layout.episode_row(index, scroll);
            if rect.bottom < content.top || rect.top > content.bottom {
                continue;
            }
            if rect.top > content.bottom - 8.0 * s {
                continue;
            }
            let active = index == current;
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            if active || hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 10.0 * s,
                    radiusY: 10.0 * s,
                };
                self.d2d.FillRoundedRectangle(
                    &rounded,
                    if active {
                        &self.sidebar_chip
                    } else {
                        &self.sidebar_hover
                    },
                );
            }
            if active {
                self.fill(
                    Rect {
                        left: rect.left + 1.0 * s,
                        top: rect.top + 12.0 * s,
                        right: rect.left + 3.0 * s,
                        bottom: rect.bottom - 12.0 * s,
                    },
                    &self.accent_blue,
                );
            }
            let watch = episode_watch(page, active, model.position_ms, model.duration_ms);
            if watch.position_ms > 0 {
                let track = Rect {
                    left: rect.left + 12.0 * s,
                    top: rect.bottom - 3.0 * s,
                    right: rect.right - 10.0 * s,
                    bottom: rect.bottom - 1.0 * s,
                };
                let radius = 1.0 * s;
                let track_round = D2D1_ROUNDED_RECT {
                    rect: to_d2d(track),
                    radiusX: radius,
                    radiusY: radius,
                };
                self.d2d
                    .FillRoundedRectangle(&track_round, &self.sidebar_panel_line);
                let fraction = if watch.duration_ms > 0 {
                    (watch.position_ms as f64 / watch.duration_ms as f64).clamp(0.0, 1.0) as f32
                } else {
                    1.0
                };
                let width = (track.width() * fraction)
                    .max(2.0 * s)
                    .min(track.width());
                let fill = Rect {
                    right: track.left + width,
                    ..track
                };
                let fill_round = D2D1_ROUNDED_RECT {
                    rect: to_d2d(fill),
                    radiusX: radius,
                    radiusY: radius,
                };
                self.d2d.FillRoundedRectangle(&fill_round, &self.accent_blue);
            }
            self.text_box(
                &format!("P{}", index + 1),
                Rect {
                    left: rect.left + 12.0 * s,
                    right: rect.left + 48.0 * s,
                    ..rect
                },
                &self.comment_meta_format,
                if active {
                    &self.accent_blue
                } else {
                    &self.sidebar_text_faint
                },
                0,
            );
            self.text_box(
                &ellipsize(&page.title, 20),
                Rect {
                    left: rect.left + 48.0 * s,
                    right: (rect.right - 72.0 * s).max(rect.left + 108.0 * s),
                    ..rect
                },
                &self.comment_body_format,
                if active {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_dim
                },
                0,
            );
            let duration_text = if watch.finished {
                "已看完".to_string()
            } else {
                format_time(page.duration.saturating_mul(1000))
            };
            self.text_box(
                &duration_text,
                Rect {
                    left: rect.right - 68.0 * s,
                    right: rect.right - 10.0 * s,
                    ..rect
                },
                &self.comment_meta_format,
                if watch.finished {
                    &self.sidebar_text_dim
                } else {
                    &self.sidebar_text_faint
                },
                2,
            );
        }
        self.draw_sidebar_section_header(
            "选集",
            &format!("{} 个分P", pages.len()),
            layout,
            model.sidebar_scroll,
        );
    }

    /// 相关推荐: a compact cover + title list. Clicking a row replaces the
    /// current window's source, so browsing related videos keeps the player's
    /// size, queue and position.
    unsafe fn draw_related(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let meta = if model.related_loading {
            "加载中".to_string()
        } else if model.related_error.is_some() {
            "加载失败".to_string()
        } else {
            format!("{} 个视频", model.related.len())
        };
        self.draw_sidebar_section_header("相关推荐", &meta, layout, model.sidebar_scroll);
        if model.related_loading {
            self.text(
                "正在加载相关推荐…",
                content.left + 2.0 * s,
                content.top + 66.0 * s,
                content.width(),
                &self.comment_meta_format,
                &self.sidebar_text_dim,
            );
            return;
        }
        if let Some(error) = &model.related_error {
            self.text_wrapped(
                &format!("相关推荐加载失败：{}", ellipsize(error, 80)),
                content.left + 2.0 * s,
                content.top + 60.0 * s,
                content.width(),
                56.0 * s,
                &self.wrap_comment,
                &self.accent,
            );
            return;
        }
        if model.related.is_empty() {
            self.text(
                "暂无相关推荐",
                content.left + 2.0 * s,
                content.top + 66.0 * s,
                content.width(),
                &self.comment_meta_format,
                &self.sidebar_text_dim,
            );
            return;
        }
        let scroll = model.sidebar_scroll;
        for (index, item) in model.related.iter().enumerate() {
            let rect = layout.related_row(index, scroll);
            if rect.bottom < content.top || rect.top > content.bottom {
                continue;
            }
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            if hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 12.0 * s,
                    radiusY: 12.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_hover);
            }
            let cover = Rect {
                left: rect.left + 4.0 * s,
                top: rect.top + 4.0 * s,
                right: rect.left + 132.0 * s,
                bottom: rect.top + 76.0 * s,
            };
            let drawn = item
                .cover
                .as_ref()
                .map(|image| self.draw_image_rounded(image, cover, 8.0 * s))
                .unwrap_or(false);
            if !drawn {
                self.cover_placeholder(cover);
            }
            if item.duration > 0 {
                let label = format_time(item.duration.saturating_mul(1000));
                let badge_w = (label.chars().count() as f32 * 6.0 + 10.0) * s;
                let badge = Rect {
                    left: cover.right - badge_w - 4.0 * s,
                    top: cover.bottom - 20.0 * s,
                    right: cover.right - 4.0 * s,
                    bottom: cover.bottom - 4.0 * s,
                };
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(badge),
                    radiusX: 3.0 * s,
                    radiusY: 3.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.window_bg);
                self.text_box(
                    &label,
                    badge,
                    &self.comment_meta_format,
                    &self.sidebar_wallpaper,
                    1,
                );
            }
            let body_left = cover.right + 10.0 * s;
            let body_right = (rect.right - 4.0 * s).max(body_left + 40.0 * s);
            let title = ellipsize(item.title.trim(), 30);
            self.text_wrapped(
                &title,
                body_left,
                cover.top,
                body_right - body_left,
                42.0 * s,
                &self.comment_body_format,
                &self.sidebar_text,
            );
            let meta = if item.owner.trim().is_empty() {
                format!("{} 播放", compact_number(item.views))
            } else {
                format!("{} · {} 播放", item.owner.trim(), compact_number(item.views))
            };
            let meta_top = cover.bottom - 20.0 * s;
            self.text_box(
                &ellipsize(&meta, 26),
                Rect {
                    left: body_left,
                    top: meta_top,
                    right: body_right,
                    bottom: meta_top + 18.0 * s,
                },
                &self.comment_meta_format,
                &self.sidebar_text_faint,
                0,
            );
        }
    }

    /// Section title/meta at the top of a scrolling tab. It is part of the
    /// scroll content, sits directly on the home wallpaper, and draws no band
    /// or divider line. Rows begin after its 52px slot.
    unsafe fn draw_sidebar_section_header(
        &self,
        title: &str,
        meta: &str,
        layout: &Layout,
        scroll: f32,
    ) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let top = content.top - scroll;
        // The header owns the first 52px slot, the same slot the row list
        // starts after. Both labels sit on one centred line box instead of
        // being pinned to the slot's top edge.
        let slot = Rect {
            left: content.left,
            top,
            right: content.right,
            bottom: top + 52.0 * s,
        };
        self.text_box(
            title,
            Rect {
                right: slot.left + 120.0 * s,
                ..slot
            },
            &self.comment_name_format,
            &self.sidebar_text,
            0,
        );
        let meta_left = content.left + title.chars().count() as f32 * 13.0 * s + 8.0 * s;
        self.text_box(
            meta,
            Rect {
                left: meta_left,
                right: slot.right,
                ..slot
            },
            &self.comment_meta_format,
            &self.sidebar_text_faint,
            0,
        );
    }

    /// Wrap one comment/reply body with the exact GDI face and width the row
    /// will be drawn with. The measured row height and the painted lines then
    /// come from the same list, so nothing clips or leaves a white gap.
    fn wrap_with_format(&self, text: &str, width: f32, format: &IDWriteTextFormat) -> Vec<String> {
        if width <= 2.0 {
            return vec![text.to_string()];
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                let lines = unsafe { gdi.wrap(text, *style, width - 2.0) };
                if !lines.is_empty() {
                    return lines;
                }
            }
            return wrap_text_estimate(text, width, style.size);
        }
        wrap_text_estimate(text, width, 14.0 * self.layout.scale)
    }

    /// Measure every comment row once per generation. Heights are relative to
    /// the top of the scrolling list; `draw_comments` subtracts the scroll.
    fn ensure_comment_layout(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale.max(0.75);
        let content = layout.sidebar_content;
        let key = (
            model.comments_generation,
            content.width().to_bits(),
            content.height().to_bits(),
            s.to_bits(),
            u32::from(model.comments_loading),
        );
        if self.comment_layout_key == Some(key) {
            return;
        }
        let text_left = 46.0 * s;
        let text_width = (content.width() - text_left - 2.0 * s).max(40.0);
        let pad_top = 14.0 * s;
        let header_h = 42.0 * s;
        let body_line = 21.0 * s;
        let reply_indent = 12.0 * s;
        let reply_gap = 6.0 * s;
        let reply_avatar_gap = 28.0 * s;
        let mut rows = Vec::with_capacity(model.comments.len());
        let mut y = 0.0;
        for comment in &model.comments {
            let body_text = comment_text_without_emotes(&comment.message, &comment.emotes);
            let body_lines = self.wrap_with_format(
                &body_text,
                text_width - 2.0 * s,
                &self.comment_text_format,
            );
            let body_h = body_lines.len().max(1) as f32 * body_line;
            let emote_h = if comment.emotes.is_empty() {
                0.0
            } else {
                28.0 * s
            };
            let picture_gap = 8.0 * s;
            let picture_thumb =
                ((text_width - picture_gap) / 2.0).clamp(96.0 * s, 150.0 * s);
            let picture_step = picture_thumb + picture_gap;
            let picture_rows = if comment.pictures.is_empty() {
                0
            } else {
                (comment.pictures.len() + 1) / 2
            };
            let picture_h = picture_rows as f32 * picture_step;
            let media_h = emote_h + picture_h;
            let mut row = CommentRowLayout {
                rpid: comment.rpid,
                top: y,
                height: 0.0,
                body_lines,
                replies: Vec::new(),
                links: Vec::new(),
                toggle: Rect::default(),
                picture_hits: Vec::new(),
            };
            // Two equal square cells per row. All loaded pictures are laid
            // out; failed downloads are removed by the engine before this pass.
            let mut row_picture_hits: Vec<(Rect, usize)> = Vec::new();
            let picture_top = pad_top + header_h + body_h + 6.0 * s + emote_h;
            for (index, _) in comment.pictures.iter().enumerate() {
                let row = index / 2;
                let col = index % 2;
                let left = content.left + text_left + col as f32 * picture_step;
                let top = picture_top + row as f32 * picture_step;
                if left + picture_thumb > content.right - 2.0 * s {
                    break;
                }
                row_picture_hits.push((
                    Rect {
                        left,
                        top,
                        right: left + picture_thumb,
                        bottom: top + picture_thumb,
                    },
                    index,
                ));
            }
            row.picture_hits = row_picture_hits;
            // Collapsed rows show no replies at all; expanding reveals the
            // thread. This keeps the top-level list compact and makes the
            // 收起 action truly collapse.
            let preview_len = if comment.expanded {
                comment.replies.len()
            } else {
                0
            };
            let mut reply_y = pad_top + header_h + body_h + media_h + 10.0 * s;
            for (index, reply) in comment.replies.iter().take(preview_len).enumerate() {
                let reply_width =
                    (text_width - reply_indent - reply_avatar_gap - 2.0 * s).max(60.0);
                let reply_text = comment_text_without_emotes(&reply.message, &reply.emotes);
                let lines =
                    self.wrap_with_format(&reply_text, reply_width, &self.reply_text_format);
                let reply_emote_h = if reply.emotes.is_empty() {
                    0.0
                } else {
                    22.0 * s
                };
                let height = 20.0 * s
                    + lines.len().max(1) as f32 * 18.5 * s
                    + reply_emote_h
                    + 8.0 * s;
                row.replies.push(ReplyRowLayout {
                    reply_index: index,
                    top: reply_y,
                    height,
                    lines,
                    picture_hits: Vec::new(),
                });
                reply_y += height + reply_gap;
            }
            if comment.replies_loading && comment.replies.is_empty() {
                reply_y += 20.0 * s;
            }
            let total_replies = comment.reply_count.max(comment.replies.len() as i64);
            if total_replies > 0 {
                row.toggle = Rect {
                    left: content.left,
                    top: y,
                    right: content.right,
                    bottom: y + pad_top + header_h + body_h + 6.0 * s,
                };
            }
            if comment.expanded {
                let link_h = 24.0 * s;
                row.links.push(CommentLinkLayout {
                    rect: Rect {
                        left: content.left + text_left + reply_indent,
                        top: y + reply_y,
                        right: content.right,
                        bottom: y + reply_y + link_h,
                    },
                    action: CommentAction::Toggle,
                });
                reply_y += link_h;
            }
            if comment.expanded && !comment.replies_end {
                let link_h = 24.0 * s;
                row.links.push(CommentLinkLayout {
                    rect: Rect {
                        left: content.left + text_left + reply_indent,
                        top: y + reply_y,
                        right: content.right,
                        bottom: y + reply_y + link_h,
                    },
                    action: CommentAction::More,
                });
                reply_y += link_h;
            }
            row.height = reply_y + 14.0 * s;
            y += row.height;
            rows.push(row);
        }
        self.comment_rows = rows;
        self.comment_list_height = y;
        self.comment_layout_key = Some(key);
    }

    /// Height of the measured comment list, used by the engine's scroll clamp
    /// and the near-bottom auto-fetch trigger.
    pub fn comments_list_height(&self) -> f32 {
        self.comment_list_height
    }

    /// Height of the info tab's description at `width`, using the same airy
    /// line box as the draw pass. The engine adds it to the fixed hero height
    /// to know how far the info tab can scroll.
    pub fn info_description_height(&self, text: &str, width: f32) -> f32 {
        if text.trim().is_empty() || width <= 1.0 {
            return 0.0;
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            if let Ok(layout) = self.dwrite.CreateTextLayout(
                &utf16,
                &self.info_body_format,
                width,
                100_000.0,
            ) {
                let mut metrics = DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    return metrics.height;
                }
            }
        }
        let line_height = self
            .styles
            .get(&(windows::core::Interface::as_raw(&self.info_body_format) as usize))
            .map(|style| style.line_height)
            .unwrap_or(13.5 * self.layout.scale * 1.55);
        let per_line = (width / (13.5 * self.layout.scale)).floor().max(1.0);
        let lines = (text.chars().count() as f32 / per_line).ceil().max(1.0);
        lines * line_height
    }

    /// True when the measured list belongs to the current comment generation.
    /// The engine waits for this before trusting the auto-fetch threshold, so
    /// a page that just arrived cannot immediately trigger another fetch
    /// against a stale/empty height.
    pub fn comments_layout_ready(&self, generation: u64) -> bool {
        self.comment_layout_key
            .map(|key| key.0 == generation)
            .unwrap_or(false)
    }

    /// Hit-test a thread link. The row cache stores unscrolled rectangles, so
    /// the caller passes the current smooth scroll offset.
    pub fn comment_hit(&self, x: f32, y: f32, scroll: f32) -> Option<CommentHit> {
        let content = self.layout.sidebar_content;
        if !content.contains(x, y) {
            return None;
        }
        let list_top = self.layout.comments_header.bottom;
        for row in &self.comment_rows {
            let row_top = list_top + row.top - scroll;
            if y < row_top || y > row_top + row.height {
                continue;
            }
            for link in &row.links {
                let rect = Rect {
                    top: list_top + link.rect.top - scroll,
                    bottom: list_top + link.rect.bottom - scroll,
                    ..link.rect
                };
                if rect.contains(x, y) {
                    return Some(CommentHit {
                        rpid: row.rpid,
                        action: link.action,
                    });
                }
            }
            for (rect, index) in &row.picture_hits {
                let rect = Rect {
                    top: list_top + rect.top - scroll,
                    bottom: list_top + rect.bottom - scroll,
                    ..*rect
                };
                if rect.contains(x, y) {
                    return Some(CommentHit {
                        rpid: row.rpid,
                        action: CommentAction::Preview(*index),
                    });
                }
            }
            if row.toggle.right > row.toggle.left {
                let toggle = Rect {
                    top: list_top + row.toggle.top - scroll,
                    bottom: list_top + row.toggle.bottom - scroll,
                    ..row.toggle
                };
                if toggle.contains(x, y) {
                    return Some(CommentHit {
                        rpid: row.rpid,
                        action: CommentAction::Toggle,
                    });
                }
            }
        }
        None
    }

    /// Full-window comment picture preview. The image is fitted once, then
    /// multiplied by the engine's zoom and panned by its offset.
    unsafe fn draw_comment_preview(&mut self, preview: &CommentPreviewUi, layout: &Layout) {
        let s = layout.scale.max(0.75);
        self.fill(
            Rect {
                left: 0.0,
                top: 0.0,
                right: layout.width,
                bottom: layout.height,
            },
            &self.preview_bg,
        );
        let margin_x = 56.0 * s;
        let margin_y = 82.0 * s;
        let image_w = preview.image.width.max(1) as f32;
        let image_h = preview.image.height.max(1) as f32;
        let fit = ((layout.width - margin_x * 2.0) / image_w)
            .min((layout.height - margin_y * 2.0) / image_h)
            .max(0.01);
        let scale = (fit * preview.scale.clamp(0.4, 6.0)).max(0.01);
        let width = image_w * scale;
        let height = image_h * scale;
        let image_rect = Rect {
            left: (layout.width - width) * 0.5 + preview.offset_x,
            top: (layout.height - height) * 0.5 + preview.offset_y,
            right: (layout.width + width) * 0.5 + preview.offset_x,
            bottom: (layout.height + height) * 0.5 + preview.offset_y,
        };
        let frame = Self::media_frame_at(&preview.image, self.media_epoch.elapsed().as_millis());
        if let Some(bitmap) = self.media_bitmap_for(&preview.image, frame) {
            self.draw_image_contained(&bitmap, image_rect, 0.0);
        }

        let close = comment_preview_close_rect(layout);
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(close),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
        self.text_centered("×", close, &self.body_format, &self.sidebar_text);

        let hint = format!(
            "滚轮缩放 · 拖动平移 · Esc 关闭 · {}%",
            (preview.scale * 100.0).round() as i32
        );
        self.text_centered(
            &hint,
            Rect {
                left: layout.width * 0.25,
                top: layout.height - 46.0 * s,
                right: layout.width * 0.75,
                bottom: layout.height - 20.0 * s,
            },
            &self.small_format,
            &self.sidebar_text_dim,
        );
    }

    unsafe fn draw_comments_header(&self, model: &UiModel, layout: &Layout, scroll: f32) {
        let s = layout.scale;
        let shift = |rect: Rect| Rect {
            top: rect.top - scroll,
            bottom: rect.bottom - scroll,
            ..rect
        };
        let header = shift(layout.comments_header);
        let sort0 = shift(layout.comments_sort[0]);
        let sort1 = shift(layout.comments_sort[1]);
        let bg = Rect {
            left: sort0.left,
            top: sort0.top,
            right: sort1.right,
            bottom: sort0.bottom,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(bg),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&rounded, &self.sidebar_panel_bg);

        let mix = model.comments_sort_mix.clamp(0.0, 1.0);
        let c0 = (sort0.left + sort0.right) * 0.5;
        let c1 = (sort1.left + sort1.right) * 0.5;
        let cx = c0 + (c1 - c0) * mix;
        let pill_w = (sort0.width() - 10.0 * s).max(36.0 * s);
        let pill = Rect {
            left: cx - pill_w * 0.5,
            top: sort0.top + 2.0 * s,
            right: cx + pill_w * 0.5,
            bottom: sort0.bottom - 2.0 * s,
        };
        let pill_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(pill),
            radiusX: 8.0 * s,
            radiusY: 8.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&pill_round, &self.sidebar_text);

        let active = if mix < 0.5 { 0 } else { 1 };
        for (index, label) in ["最热", "最新"].iter().enumerate() {
            self.text_centered(
                label,
                if index == 0 { sort0 } else { sort1 },
                if index == active {
                    &self.tab_active_format
                } else {
                    &self.tab_format
                },
                if index == active {
                    &self.sidebar_wallpaper
                } else {
                    &self.sidebar_text_dim
                },
            );
        }

        self.text_box(
            "评论",
            Rect {
                right: header.left + 38.0 * s,
                ..header
            },
            &self.comment_author_format,
            &self.sidebar_text,
            0,
        );
        self.text_box(
            &format!("共 {} 条", model.comments_total.max(0)),
            Rect {
                left: header.left + 42.0 * s,
                right: bg.left - 8.0 * s,
                ..header
            },
            &self.small_format,
            &self.sidebar_text_faint,
            0,
        );
    }

    /// Comment header reply counter: a small speech bubble + number, placed
    /// immediately left of the like count.
    unsafe fn draw_reply_icon(&self, rect: Rect, brush: &ID2D1SolidColorBrush, s: f32) {
        let bubble = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 3.0 * s,
            radiusY: 3.0 * s,
        };
        self.d2d.DrawRoundedRectangle(&bubble, brush, 1.0 * s, None);
        self.line(
            rect.left + 3.0 * s,
            rect.bottom - 0.5 * s,
            rect.left + 2.0 * s,
            rect.bottom + 2.5 * s,
            1.0 * s,
            brush,
        );
        self.line(
            rect.left + 2.0 * s,
            rect.bottom + 2.5 * s,
            rect.left + 6.0 * s,
            rect.bottom - 0.5 * s,
            1.0 * s,
            brush,
        );
    }

    /// Comments tab: scrolling header + measured rows, inline 楼中楼
    /// previews, a 2px thread rail and a sliding sort pill. Every page arrives
    /// automatically near the bottom; there is no load-more button.
    unsafe fn draw_comments(&mut self, model: &UiModel, layout: &Layout) {
        self.ensure_comment_layout(model, layout);
        let s = layout.scale;
        let content = layout.sidebar_content;
        let list_top = layout.comments_header.bottom;
        let list_bottom = layout.comments_compose.top;
        let viewport = (list_bottom - list_top).max(1.0);
        let scroll = model
            .sidebar_scroll
            .clamp(0.0, (self.comment_list_height - viewport).max(0.0));
        self.draw_comments_header(model, layout, scroll);

        if model.comments.is_empty() {
            let text = if model.comments_loading {
                "正在加载评论…"
            } else {
                "还没有评论"
            };
            self.text_centered(
                text,
                Rect {
                    left: content.left,
                    top: list_top + 20.0 * s,
                    right: content.right,
                    bottom: list_top + 60.0 * s,
                },
                &self.comment_meta_format,
                &self.sidebar_text_dim,
            );
            self.draw_comments_compose(model, layout);
            return;
        }

        let enter = model.comments_enter.clamp(0.0, 1.0);
        let offset = (1.0 - enter) * 10.0 * s;
        // Rows may start above the list top while scrolling, but they must
        // never paint into the pinned composer strip at the bottom.
        let list_clip = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: content.left,
            top: content.top,
            right: content.right,
            bottom: list_bottom,
        };
        self.d2d
            .PushAxisAlignedClip(&list_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        let layer = if enter < 0.995 {
            unsafe { self.d2d.CreateLayer(None).ok() }
        } else {
            None
        };
        if let Some(layer) = &layer {
            let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
                contentBounds: to_d2d(Rect {
                    left: content.left,
                    top: content.top,
                    right: content.right,
                    bottom: content.bottom,
                }),
                geometricMask: std::mem::ManuallyDrop::new(None),
                maskAntialiasMode:
                    windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: enter,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
            };
            unsafe { self.d2d.PushLayer(&params, layer) };
        }

        let text_left = content.left + 46.0 * s;
        let text_width = (content.width() - 46.0 * s - 2.0 * s).max(40.0);
        let avatar = 36.0 * s;
        // The row cache is borrowed for the whole loop, while drawing avatars
        // needs `&mut self`; take it out and put it back after painting.
        let rows = std::mem::take(&mut self.comment_rows);
        for (row, comment) in rows.iter().zip(model.comments.iter()) {
            let row_top = list_top + row.top - scroll + offset;
            let row_bottom = row_top + row.height;
            if row_bottom < content.top || row_top > list_bottom {
                continue;
            }
            let pad_top = 14.0 * s;
            let body_top = row_top + pad_top + 42.0 * s;
            let body_bottom = body_top + row.body_lines.len().max(1) as f32 * 21.0 * s;
            let hover_top = row_top + 4.0 * s;
            let hover_bottom = body_bottom + 8.0 * s;
            let hot = model
                .pointer
                .map(|(x, y)| {
                    x >= content.left && x <= content.right && y >= hover_top && y <= hover_bottom
                })
                .unwrap_or(false);
            if hot {
                let hover = D2D1_ROUNDED_RECT {
                    rect: to_d2d(Rect {
                        left: content.left - 6.0 * s,
                        top: hover_top,
                        right: content.right + 2.0 * s,
                        bottom: hover_bottom,
                    }),
                    radiusX: 10.0 * s,
                    radiusY: 10.0 * s,
                };
                self.d2d.FillRoundedRectangle(&hover, &self.sidebar_hover);
            }

            let avatar_rect = Rect {
                left: content.left,
                top: row_top + pad_top,
                right: content.left + avatar,
                bottom: row_top + pad_top + avatar,
            };
            let avatar_drawn = comment
                .avatar
                .as_ref()
                .map(|image| self.draw_image_circular(image, avatar_rect))
                .unwrap_or(false);
            if !avatar_drawn {
                self.d2d.FillEllipse(
                    &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                        point: Vector2::new(
                            (avatar_rect.left + avatar_rect.right) * 0.5,
                            (avatar_rect.top + avatar_rect.bottom) * 0.5,
                        ),
                        radiusX: avatar * 0.5,
                        radiusY: avatar * 0.5,
                    },
                    &self.sidebar_avatar_bg,
                );
                let initial: String = comment.user.chars().take(1).collect();
                self.text_centered(
                    &initial,
                    avatar_rect,
                    &self.comment_name_format,
                    &self.sidebar_text,
                );
            }

            self.text_box(
                &ellipsize(&comment.user, 22),
                Rect {
                    left: text_left,
                    top: row_top + pad_top,
                    right: text_left + text_width - 132.0 * s,
                    bottom: row_top + pad_top + 18.0 * s,
                },
                &self.comment_author_format,
                &self.sidebar_text,
                0,
            );
            let time = format_comment_time(comment.ctime);
            let time_label = if comment.pinned {
                format!("置顶 · {time}")
            } else {
                time
            };
            self.text_box(
                &time_label,
                Rect {
                    left: text_left,
                    top: row_top + pad_top + 18.0 * s,
                    right: text_left + text_width - 132.0 * s,
                    bottom: row_top + pad_top + 38.0 * s,
                },
                &self.small_format,
                if comment.pinned {
                    &self.accent_blue
                } else {
                    &self.sidebar_text_faint
                },
                0,
            );
            let total_replies = comment.reply_count.max(comment.replies.len() as i64);
            if total_replies > 0 {
                let icon = Rect {
                    left: content.right - 126.0 * s,
                    top: row_top + pad_top + 4.0 * s,
                    right: content.right - 114.0 * s,
                    bottom: row_top + pad_top + 13.0 * s,
                };
                self.draw_reply_icon(icon, &self.sidebar_text_faint, s);
                self.text_box(
                    &compact_number(total_replies.max(0) as u64),
                    Rect {
                        left: content.right - 111.0 * s,
                        top: row_top + pad_top,
                        right: content.right - 66.0 * s,
                        bottom: row_top + pad_top + 20.0 * s,
                    },
                    &self.small_format,
                    &self.sidebar_text_faint,
                    0,
                );
            }
            self.text_box(
                &format!("赞 {}", compact_number(comment.likes)),
                Rect {
                    left: content.right - 62.0 * s,
                    top: row_top + pad_top,
                    right: content.right,
                    bottom: row_top + pad_top + 20.0 * s,
                },
                &self.small_format,
                &self.sidebar_text_faint,
                2,
            );

            for (line_index, line) in row.body_lines.iter().enumerate() {
                self.text(
                    line,
                    text_left,
                    body_top + line_index as f32 * 21.0 * s,
                    text_width,
                    &self.comment_text_format,
                    &self.sidebar_text,
                );
            }

            // Emotes and image thumbnails sit under the text. They are laid
            // out as media rows so the existing wrapped text stays simple.
            if !comment.emotes.is_empty() {
                let emote_size = 22.0 * s;
                let emote_gap = 4.0 * s;
                let mut left = text_left;
                for emote in comment.emotes.iter() {
                    if left + emote_size > text_left + text_width {
                        break;
                    }
                    if let Some(image) = &emote.image {
                        if let Some(bitmap) = self.alpha_bitmap_for(image) {
                            self.draw_image_contained(
                                &bitmap,
                                Rect {
                                    left,
                                    top: body_bottom + 6.0 * s,
                                    right: left + emote_size,
                                    bottom: body_bottom + 6.0 * s + emote_size,
                                },
                                0.0,
                            );
                        }
                    }
                    left += emote_size + emote_gap;
                }
            }
            for (rect, index) in &row.picture_hits {
                let Some(picture) = comment.pictures.get(*index) else {
                    continue;
                };
                let screen = Rect {
                    top: row_top + rect.top,
                    bottom: row_top + rect.bottom,
                    ..*rect
                };
                self.fill(screen, &self.sidebar_avatar_bg);
                if let Some(image) = &picture.image {
                    let frame = Self::media_frame_at(image, self.media_epoch.elapsed().as_millis());
                    if let Some(bitmap) = self.media_bitmap_for(image, frame) {
                        self.draw_image_fit(&bitmap, screen, 0.0);
                    }
                }
                if picture.animated {
                    let badge = Rect {
                        left: screen.left + 5.0 * s,
                        top: screen.bottom - 19.0 * s,
                        right: screen.left + 31.0 * s,
                        bottom: screen.bottom - 5.0 * s,
                    };
                    let rounded = D2D1_ROUNDED_RECT {
                        rect: to_d2d(badge),
                        radiusX: 4.0 * s,
                        radiusY: 4.0 * s,
                    };
                    self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
                    self.text_centered("GIF", badge, &self.small_format, &self.sidebar_text);
                }
            }

            if !row.replies.is_empty() {
                let last = row.replies.last().map(|r| r.top + r.height).unwrap_or(0.0);
                self.fill(
                    Rect {
                        left: text_left,
                        top: body_bottom + 6.0 * s,
                        right: text_left + 2.0 * s,
                        bottom: row_top + last - 2.0 * s,
                    },
                    &self.sidebar_line,
                );
            }
            for reply_row in &row.replies {
                let Some(reply) = comment.replies.get(reply_row.reply_index) else {
                    continue;
                };
                let reply_rect = Rect {
                    left: text_left + 12.0 * s,
                    top: row_top + reply_row.top,
                    right: content.right,
                    bottom: row_top + reply_row.top + reply_row.height,
                };
                let mini = Rect {
                    left: reply_rect.left,
                    top: reply_rect.top + 1.0 * s,
                    right: reply_rect.left + 20.0 * s,
                    bottom: reply_rect.top + 21.0 * s,
                };
                let drawn = reply
                    .avatar
                    .as_ref()
                    .map(|image| self.draw_image_circular(image, mini))
                    .unwrap_or(false);
                if !drawn {
                    self.d2d.FillEllipse(
                        &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                            point: Vector2::new(
                                (mini.left + mini.right) * 0.5,
                                (mini.top + mini.bottom) * 0.5,
                            ),
                            radiusX: mini.width() * 0.5,
                            radiusY: mini.height() * 0.5,
                        },
                        &self.sidebar_avatar_bg,
                    );
                    let initial: String = reply.user.chars().take(1).collect();
                    self.text_centered(&initial, mini, &self.hint_format, &self.sidebar_text);
                }
                self.text_box(
                    &ellipsize(&reply.user, 18),
                    Rect {
                        left: reply_rect.left + 28.0 * s,
                        top: reply_rect.top + 1.0 * s,
                        right: reply_rect.right - 104.0 * s,
                        bottom: reply_rect.top + 17.0 * s,
                    },
                    &self.reply_author_format,
                    &self.sidebar_text,
                    0,
                );
                self.text_box(
                    &format!(
                        "赞 {} · {}",
                        compact_number(reply.likes),
                        format_comment_time(reply.ctime)
                    ),
                    Rect {
                        left: reply_rect.right - 104.0 * s,
                        top: reply_rect.top + 1.0 * s,
                        right: reply_rect.right,
                        bottom: reply_rect.top + 17.0 * s,
                    },
                    &self.small_format,
                    &self.sidebar_text_faint,
                    2,
                );
                for (line_index, line) in reply_row.lines.iter().enumerate() {
                    self.text(
                        line,
                        reply_rect.left + 28.0 * s,
                        reply_rect.top + 20.0 * s + line_index as f32 * 18.5 * s,
                        (reply_rect.right - reply_rect.left - 30.0 * s).max(60.0),
                        &self.reply_text_format,
                        &self.sidebar_text_dim,
                    );
                }
                if !reply.emotes.is_empty() {
                    let emote_size = 18.0 * s;
                    let emote_gap = 3.0 * s;
                    let row_top = reply_rect.top
                        + 20.0 * s
                        + reply_row.lines.len().max(1) as f32 * 18.5 * s
                        + 2.0 * s;
                    let mut left = reply_rect.left + 28.0 * s;
                    for emote in reply.emotes.iter() {
                        if left + emote_size > reply_rect.right - 4.0 * s {
                            break;
                        }
                        if let Some(image) = &emote.image {
                            if let Some(bitmap) = self.alpha_bitmap_for(image) {
                                self.draw_image_contained(
                                    &bitmap,
                                    Rect {
                                        left,
                                        top: row_top,
                                        right: left + emote_size,
                                        bottom: row_top + emote_size,
                                    },
                                    0.0,
                                );
                            }
                        }
                        left += emote_size + emote_gap;
                    }
                }
            }
            if comment.replies_loading && comment.replies.is_empty() {
                self.text_box(
                    "正在加载回复…",
                    Rect {
                        left: text_left + 12.0 * s,
                        top: body_bottom + 10.0 * s,
                        right: content.right,
                        bottom: body_bottom + 30.0 * s,
                    },
                    &self.comment_meta_format,
                    &self.sidebar_text_faint,
                    0,
                );
            }

            for link in &row.links {
                let link_top = list_top + link.rect.top - scroll + offset;
                let link_rect = Rect {
                    left: link.rect.left,
                    top: link_top,
                    right: link.rect.right,
                    bottom: link_top + link.rect.height(),
                };
                let label = match link.action {
                    CommentAction::Toggle => {
                        if comment.expanded {
                            "收起回复".to_string()
                        } else {
                            format!(
                                "查看全部 {} 条回复",
                                comment.reply_count.max(comment.replies.len() as i64)
                            )
                        }
                    }
                    CommentAction::More => {
                        if comment.replies_loading {
                            "正在加载回复…".to_string()
                        } else {
                            "加载更多回复".to_string()
                        }
                    }
                    CommentAction::Preview(_) => continue,
                };
                self.text_box(
                    &label,
                    link_rect,
                    &self.tab_active_format,
                    if comment.replies_loading && link.action == CommentAction::More {
                        &self.sidebar_text_faint
                    } else {
                        &self.accent_blue
                    },
                    0,
                );
            }

            self.line(
                text_left,
                row_bottom - 8.0 * s,
                content.right,
                row_bottom - 8.0 * s,
                1.0 * s,
                &self.sidebar_line,
            );
        }
        self.comment_rows = rows;

        if layer.is_some() {
            unsafe { self.d2d.PopLayer() };
        }
        self.d2d.PopAxisAlignedClip();
        self.draw_comments_compose(model, layout);
    }

    /// Pinned comment composer: one input line, send button and a faint hint.
    /// The text is engine state; the painter only mirrors it.
    unsafe fn draw_comments_compose(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let compose = layout.comments_compose;
        self.fill(compose, &self.sidebar_wallpaper);
        self.fill(compose, &self.sidebar_panel_bg);
        self.line(
            compose.left,
            compose.top,
            compose.right,
            compose.top,
            1.0 * s,
            &self.sidebar_line,
        );

        let input = layout.comments_input;
        let input_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(input),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.fill(input, &self.sidebar_chip);
        self.d2d.DrawRoundedRectangle(
            &input_round,
            if model.comment_input_focus {
                &self.accent_blue
            } else {
                &self.sidebar_panel_line
            },
            1.0 * s,
            None,
        );
        let placeholder = if model.comment_sending {
            "正在发送评论…"
        } else if model.comment_input.is_empty() {
            "发一条友善的评论，回车发送"
        } else {
            ""
        };
        let text = if model.comment_input.is_empty() {
            placeholder
        } else {
            model.comment_input.as_str()
        };
        self.text_box(
            text,
            Rect {
                left: input.left + 10.0 * s,
                top: input.top,
                right: input.right - 8.0 * s,
                bottom: input.bottom,
            },
            &self.comment_meta_format,
            if model.comment_input.is_empty() {
                &self.sidebar_text_faint
            } else {
                &self.sidebar_text
            },
            0,
        );
        if model.comment_input_focus && caret_visible() {
            let width = if model.comment_input.is_empty() {
                0.0
            } else {
                self.text_width(model.comment_input.as_str(), &self.comment_meta_format)
            };
            let x = (input.left + 10.0 * s + width).min(input.right - 6.0 * s);
            self.fill(
                Rect {
                    left: x,
                    top: input.top + 7.0 * s,
                    right: x + 1.5 * s,
                    bottom: input.bottom - 7.0 * s,
                },
                &self.accent_blue,
            );
        }

        let send = layout.comments_send;
        let can_send = !model.comment_input.trim().is_empty() && !model.comment_sending;
        let send_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(send),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &send_round,
            if can_send {
                &self.accent_blue
            } else {
                &self.sidebar_chip
            },
        );
        self.text_centered(
            if model.comment_sending { "发送中…" } else { "发送" },
            send,
            &self.comment_meta_format,
            if can_send || model.comment_sending {
                &self.sidebar_text
            } else {
                &self.sidebar_text_faint
            },
        );
    }

    unsafe fn draw_history(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        // Header row is the 30px slot above 实时弹幕; centre its two labels in
        // that slot instead of leaving them top-aligned.
        let head = Rect {
            left: content.left,
            top: content.top,
            right: content.right,
            bottom: content.top + 30.0 * s,
        };
        self.text_box(
            "弹幕历史",
            Rect {
                right: head.left + 120.0 * s,
                ..head
            },
            &self.comment_body_format,
            &self.sidebar_text,
            0,
        );
        self.text_box(
            &format!("实时 {} 条", model.live_danmaku_count),
            Rect {
                left: content.left + 60.0 * s,
                right: head.right,
                ..head
            },
            &self.comment_meta_format,
            &self.sidebar_text_faint,
            0,
        );
        let live = layout.history_live;
        let live_active = model.history_date.is_none();
        let hot = model
            .pointer
            .map(|(x, y)| live.contains(x, y))
            .unwrap_or(false);
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(live),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &rounded,
            if live_active {
                &self.sidebar_chip
            } else if hot {
                &self.sidebar_hover
            } else {
                &self.sidebar_panel_bg
            },
        );
        self.text_box(
            "实时弹幕",
            Rect {
                left: live.left + 10.0 * s,
                top: live.top,
                right: live.right - 10.0 * s,
                bottom: live.bottom,
            },
            &self.comment_meta_format,
            if live_active {
                &self.sidebar_text
            } else {
                &self.sidebar_text_dim
            },
            0,
        );

        if model.history_dates_loading {
            self.text(
                "正在获取历史弹幕日期…",
                content.left,
                live.bottom + 14.0 * s,
                content.width(),
                &self.comment_meta_format,
                &self.sidebar_text_dim,
            );
            return;
        }
        if let Some(error) = &model.history_dates_error {
            self.text_wrapped(
                &format!("历史日期加载失败：{}", ellipsize(error, 80)),
                content.left,
                live.bottom + 12.0 * s,
                content.width(),
                54.0 * s,
                &self.wrap_comment,
                &self.accent,
            );
            return;
        }
        if model.history_dates.is_empty() {
            self.text(
                "暂无历史弹幕日期",
                content.left,
                live.bottom + 14.0 * s,
                content.width(),
                &self.comment_meta_format,
                &self.sidebar_text_dim,
            );
            return;
        }
        if model.history_loading {
            self.text(
                "正在加载历史弹幕…",
                content.left,
                live.bottom + 12.0 * s,
                content.width(),
                &self.comment_meta_format,
                &self.accent,
            );
        } else if let Some(error) = &model.history_error {
            self.text_wrapped(
                &format!("历史弹幕加载失败：{}", ellipsize(error, 76)),
                content.left,
                live.bottom + 12.0 * s,
                content.width(),
                46.0 * s,
                &self.wrap_comment,
                &self.accent,
            );
        }
        for (index, date) in model.history_dates.iter().enumerate() {
            let rect = layout.history_row(index, model.sidebar_scroll);
            if rect.bottom < layout.sidebar_content.top || rect.top > layout.sidebar_content.bottom
            {
                continue;
            }
            let active = model.history_date.as_deref() == Some(date.as_str());
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            if active || hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 6.0 * s,
                    radiusY: 6.0 * s,
                };
                self.d2d.FillRoundedRectangle(
                    &rounded,
                    if active {
                        &self.sidebar_chip
                    } else {
                        &self.sidebar_hover
                    },
                );
            }
            self.text_box(
                date,
                Rect {
                    left: rect.left + 10.0 * s,
                    right: rect.right - 10.0 * s,
                    ..rect
                },
                &self.comment_meta_format,
                if active {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_dim
                },
                0,
            );
            if active {
                self.text_box(
                    &format!("{} 条", model.history_count),
                    Rect {
                        left: rect.right - 78.0 * s,
                        right: rect.right - 8.0 * s,
                        ..rect
                    },
                    &self.comment_meta_format,
                    &self.accent,
                    2,
                );
            }
        }
        let footer = if model.history_date.is_some() {
            "正在显示历史弹幕 · 关闭面板恢复实时"
        } else {
            "点击日期查看当天弹幕"
        };
        self.text(
            footer,
            content.left,
            content.bottom - 20.0 * s,
            content.width(),
            &self.comment_meta_format,
            &self.sidebar_text_faint,
        );
    }

    unsafe fn draw_performance(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let content_h = PERFORMANCE_CONTENT_H * s;
        let visible_h = content.height().max(1.0);
        let max_scroll = (content_h - visible_h).max(0.0);
        let scroll = model.sidebar_scroll.clamp(0.0, max_scroll);
        let mut y = content.top + PERF_TOP_PAD * s - scroll;
        let visible = |y: f32| y >= content.top - 18.0 * s && y + 18.0 * s <= content.bottom;
        // 24 × 6 = 144 fixed timeline slices. Every cell is exactly 1/144 of
        // the video, not a bucket sized from the remaining cache.
        let cols = 24usize;
        let grid_rows = 6usize;
        let cells = cols * grid_rows;
        // The network block keeps the sidebar's standard label level. There is
        // no inner 性能 heading: the tab strip already labels this panel.
        let section = |name: &str, y: &mut f32| {
            *y += PERF_SECTION_GAP * s * 0.5;
            if visible(*y) {
                self.line(
                    content.left,
                    *y,
                    content.right,
                    *y,
                    1.0 * s,
                    &self.sidebar_chip,
                );
            }
            *y += PERF_SECTION_GAP * s * 0.5;
            if visible(*y) {
                self.text_box(
                    name,
                    Rect {
                        left: content.left,
                        top: *y,
                        right: content.right,
                        bottom: *y + PERF_SECTION_H * s,
                    },
                    &self.info_label_format,
                    &self.sidebar_text_dim,
                    0,
                );
            }
            *y += PERF_SECTION_H * s;
        };
        let row = |label: &str, value: &str, y: &mut f32| {
            if visible(*y) {
                self.text_box(
                    label,
                    Rect {
                        left: content.left,
                        top: *y,
                        right: content.left + content.width() * 0.44,
                        bottom: *y + 24.0 * s,
                    },
                    &self.comment_meta_format,
                    &self.sidebar_text_dim,
                    0,
                );
                self.text_box(
                    value,
                    Rect {
                        left: content.right - content.width() * 0.58,
                        top: *y,
                        right: content.right,
                        bottom: *y + 24.0 * s,
                    },
                    &self.comment_body_format,
                    &self.sidebar_text,
                    2,
                );
            }
            *y += 24.0 * s;
        };

        // 性能: the only control the tab needs. The tab label already says
        // 性能, so there is no inner title or FPS line here — just the switch.
        let switch_row = layout.performance_hud_row(scroll);
        if visible(switch_row.top) {
            self.text_box(
                "右上角性能显示",
                Rect {
                    left: content.left,
                    top: switch_row.top,
                    right: switch_row.right - 66.0 * s,
                    bottom: switch_row.bottom,
                },
                &self.comment_body_format,
                &self.sidebar_text,
                0,
            );
            let hot = model
                .pointer
                .map(|(x, y)| switch_row.contains(x, y))
                .unwrap_or(false);
            self.sidebar_switch(
                layout.performance_hud_switch(scroll),
                model.stats,
                hot,
                s,
            );
        }
        y = switch_row.bottom;

        // 网络: the live transfer data plus where playback is and how much of
        // the file has arrived. No duplicated FPS/frame counters here.
        section("网络", &mut y);
        if visible(y - PERF_SECTION_H * s) {
            self.text_right(
                &format!("{cells} 格 · 每格 {:.1}%", 100.0 / cells as f32),
                content.right,
                y - PERF_SECTION_H * s,
                content.width() * 0.6,
                &self.small_format,
                &self.sidebar_text_faint,
            );
        }
        let position = model.position_ms.min(model.duration_ms.max(1));
        let played_percent = if model.duration_ms > 0 {
            (position as f32 / model.duration_ms as f32 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        row(
            "播放位置",
            &format!(
                "{} / {}",
                crate::format::format_time_ms(position),
                crate::format::format_time_ms(model.duration_ms)
            ),
            &mut y,
        );
        row("已播放", &format!("{:.0}%", played_percent), &mut y);
        let loaded_value = if model.total_bytes > 0 {
            let percent =
                (model.loaded_bytes as f64 / model.total_bytes as f64 * 100.0).clamp(0.0, 100.0);
            format!(
                "{:.0}% · {} / {}",
                percent,
                format_bytes(model.loaded_bytes as f64),
                format_bytes(model.total_bytes as f64)
            )
        } else if model.source_remote {
            "边下边播（无缓存）".to_string()
        } else {
            "100% · 本地文件".to_string()
        };
        row("已加载", &loaded_value, &mut y);
        let lead_s = model
            .net_lead_s
            .max((model.queue_len as f64 + 1.0) / model.source_fps.max(24.0))
            .max(0.0);
        row(
            "缓冲",
            &if model.source_remote {
                if lead_s < 60.0 {
                    format!("{lead_s:.1} s")
                } else {
                    format_time((lead_s * 1000.0).round() as u64)
                }
            } else {
                "本地".to_string()
            },
            &mut y,
        );

        // Fixed-cell heat map: the whole video is one complete rectangle of
        // 144 equal slices, so a cell is always 1/144 of the duration. Colors:
        // played / loaded / current / not loaded; the legend below names them.
        let grid_top = y + 4.0 * s;
        let gap = 1.0 * s;
        let cell_w = ((content.width() - gap * (cols as f32 - 1.0)) / cols as f32).max(2.0);
        let cell_h = 9.0 * s;
        let grid_h = grid_rows as f32 * (cell_h + gap) - gap;
        let duration = model.duration_ms;
        let loaded_end = available_end_ms(model);
        let current = if duration > 0 {
            ((position as f64 / duration as f64) * cells as f64).floor() as usize
        } else {
            0
        }
        .min(cells - 1);
        for index in 0..cells {
            let column = index % cols;
            let line = index / cols;
            let left = content.left + column as f32 * (cell_w + gap);
            let top = grid_top + line as f32 * (cell_h + gap);
            let time = if duration > 0 {
                duration as f64 * (index as f64 + 0.5) / cells as f64
            } else {
                0.0
            };
            let brush = if duration == 0 {
                &self.chip
            } else if index == current {
                &self.heat_hot
            } else if time <= position as f64 {
                &self.heat
            } else if time <= loaded_end as f64 {
                &self.cache_fill
            } else {
                &self.chip
            };
            let cell = Rect {
                left,
                top,
                right: left + cell_w,
                bottom: top + cell_h,
            };
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(cell),
                radiusX: 1.0 * s,
                radiusY: 1.0 * s,
            };
            self.d2d.FillRoundedRectangle(&rounded, brush);
        }
        // A hairline around the whole grid makes the 24×6 cells read as one
        // complete block instead of loose chips.
        self.stroke_rect(
            Rect {
                left: content.left,
                top: grid_top,
                right: content.left + cols as f32 * (cell_w + gap) - gap,
                bottom: grid_top + grid_h,
            },
            1.0 * s,
            &self.sidebar_panel_line,
        );
        y = grid_top + grid_h + 6.0 * s;

        // Legend: every state the heat map paints, with the same colors.
        if visible(y) {
            let mut x = content.left;
            let swatch = 7.0 * s;
            for (label, brush) in [
                ("已播放", &self.heat),
                ("已加载", &self.cache_fill),
                ("当前位置", &self.heat_hot),
                ("未加载", &self.chip),
            ] {
                let cell = Rect {
                    left: x,
                    top: y + 2.0 * s,
                    right: x + swatch,
                    bottom: y + 2.0 * s + swatch,
                };
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(cell),
                    radiusX: 1.5 * s,
                    radiusY: 1.5 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, brush);
                self.text(
                    label,
                    x + swatch + 4.0 * s,
                    y,
                    64.0 * s,
                    &self.small_format,
                    &self.sidebar_text_dim,
                );
                x += swatch + 4.0 * s + self.text_width(label, &self.small_format) + 8.0 * s;
            }
        }
        y += 18.0 * s;

        let total_bps = (model.video_bitrate + model.audio_bitrate) as f64;
        let bytes_per_sec = total_bps / 8.0;
        let total_bytes = if model.total_bytes > 0 {
            model.total_bytes
        } else {
            (bytes_per_sec * (model.duration_ms as f64 / 1000.0)).round() as u64
        };
        let video_host = if model.source_host.is_empty() {
            "直链".to_string()
        } else {
            ellipsize(&model.source_host, 24)
        };
        let audio_host = if model.audio_host.is_empty() {
            "无独立音轨".to_string()
        } else {
            ellipsize(&model.audio_host, 24)
        };
        row("总码率", &format_bitrate(total_bps as u64), &mut y);
        row("视频码率", &format_bitrate(model.video_bitrate), &mut y);
        row("音频码率", &format_bitrate(model.audio_bitrate), &mut y);
        row("总数据量", &format_bytes(total_bytes as f64), &mut y);
        row("下载线程", &model.download_threads.to_string(), &mut y);
        row(
            "下载速度",
            &format!("{}/s", format_bytes(model.net_bps.max(0.0))),
            &mut y,
        );
        row("视频源", &video_host, &mut y);
        row("音频源", &audio_host, &mut y);
        row(
            "模式",
            if model.source_remote {
                "远程"
            } else {
                "本地"
            },
            &mut y,
        );
    }

    /// One hollow 54×28 switch pill: only the border and the 开/关 ink change.
    unsafe fn sidebar_switch(&self, switch: Rect, on: bool, hot: bool, s: f32) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(switch),
            radiusX: 14.0 * s,
            radiusY: 14.0 * s,
        };
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if on || hot {
                &self.accent_blue
            } else {
                &self.text_faint
            },
            1.5 * s,
            None,
        );
        self.text_centered(
            if on { "开" } else { "关" },
            switch,
            &self.comment_body_format,
            &self.text,
        );
    }

    unsafe fn draw_clip_page(&self, model: &UiModel, layout: &Layout) {
    let s = layout.scale;
    let geom = clip_page_layout(layout, model.clip_page_scroll);
    let page = D2D1_ROUNDED_RECT {
        rect: to_d2d(geom.page),
        radiusX: 16.0 * s,
        radiusY: 16.0 * s,
    };
    self.d2d.FillRoundedRectangle(&page, &self.sidebar_panel_bg);
    self.d2d.FillRectangle(
        &to_d2d(Rect {
            left: geom.page.left,
            top: geom.page.top,
            right: geom.page.left + 1.0 * s,
            bottom: geom.page.bottom,
        }),
        &self.sidebar_panel_line,
    );

    let hot = |rect: Rect| {
        model
            .pointer
            .map(|(x, y)| rect.contains(x, y))
            .unwrap_or(false)
    };
    let chip = |rect: Rect, label: &str, on: bool| {
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 8.0 * s,
            radiusY: 8.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_chip);
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if on {
                &self.accent_blue
            } else {
                &self.sidebar_panel_line
            },
            if on { 1.3 * s } else { 1.0 * s },
            None,
        );
        self.text_centered(
            label,
            rect,
            &self.comment_meta_format,
            if on { &self.text } else { &self.text_faint },
        );
    };

    // Header: back, title and a compact description.
    let back = D2D1_ROUNDED_RECT {
        rect: to_d2d(geom.back),
        radiusX: 9.0 * s,
        radiusY: 9.0 * s,
    };
    self.d2d.FillRoundedRectangle(&back, &self.sidebar_chip);
    self.d2d.DrawRoundedRectangle(
        &back,
        if hot(geom.back) {
            &self.accent_blue
        } else {
            &self.sidebar_panel_line
        },
        1.0 * s,
        None,
    );
    self.text_centered("←", geom.back, &self.comment_body_format, &self.text);
    self.text_box(
        "赛博松树",
        Rect {
            left: geom.back.right + 10.0 * s,
            top: geom.page.top + 15.0 * s,
            right: geom.page.right - 16.0 * s,
            bottom: geom.page.top + 38.0 * s,
        },
        &self.title_format,
        &self.text,
        0,
    );
    self.text_box(
        "剪辑 · 赛博琥珀",
        Rect {
            left: geom.back.right + 10.0 * s,
            top: geom.page.top + 38.0 * s,
            right: geom.page.right - 16.0 * s,
            bottom: geom.page.top + 56.0 * s,
        },
        &self.comment_meta_format,
        &self.text_faint,
        0,
    );

    self.text_box(
        "左侧画面为实时预览；拖动时间轴或滚轮定位",
        Rect {
            left: geom.page.left + 18.0 * s,
            top: geom.timeline.top - 22.0 * s,
            right: geom.page.right - 18.0 * s,
            bottom: geom.timeline.top - 4.0 * s,
        },
        &self.comment_meta_format,
        &self.text_faint,
        0,
    );

    // Timeline: full track, selected range, two handles and the playhead.
    let total = model.duration_ms.max(1) as f32;
    let start_frac = (model.clip_start_ms as f32 / total).clamp(0.0, 1.0);
    let end_frac = (model.clip_end_ms as f32 / total).clamp(0.0, 1.0);
    let play_frac = (model.position_ms as f32 / total).clamp(0.0, 1.0);
    let track_top = geom.timeline.top + 9.0 * s;
    let track = Rect {
        left: geom.timeline.left,
        top: track_top,
        right: geom.timeline.right,
        bottom: track_top + 8.0 * s,
    };
    let track_round = D2D1_ROUNDED_RECT {
        rect: to_d2d(track),
        radiusX: 4.0 * s,
        radiusY: 4.0 * s,
    };
    self.d2d.FillRoundedRectangle(&track_round, &self.sidebar_chip);
    self.d2d.DrawRoundedRectangle(
        &track_round,
        &self.sidebar_panel_line,
        1.0 * s,
        None,
    );
    if end_frac > start_frac {
        let selection = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: track.left + track.width() * start_frac,
                top: track.top,
                right: track.left + track.width() * end_frac,
                bottom: track.bottom,
            }),
            radiusX: 4.0 * s,
            radiusY: 4.0 * s,
        };
        self.d2d.FillRoundedRectangle(&selection, &self.accent_blue);
    }
    for (fraction, active) in [(start_frac, true), (end_frac, false)] {
        let x = track.left + track.width() * fraction;
        let handle = Rect {
            left: x - 4.0 * s,
            top: track.top - 7.0 * s,
            right: x + 4.0 * s,
            bottom: track.bottom + 7.0 * s,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(handle),
            radiusX: 4.0 * s,
            radiusY: 4.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &rounded,
            if active { &self.text } else { &self.text_dim },
        );
    }
    let play_x = track.left + track.width() * play_frac;
    self.d2d.FillRectangle(
        &to_d2d(Rect {
            left: play_x - 1.0 * s,
            top: track.top - 11.0 * s,
            right: play_x + 1.0 * s,
            bottom: track.bottom + 11.0 * s,
        }),
        &self.accent_fg,
    );

    // Precise start / end readouts and the two "set to current" buttons.
    self.text_box(
        &format!("起点  {}", crate::format::format_time_ms(model.clip_start_ms)),
        geom.start_status,
        &self.comment_body_format,
        &self.text,
        0,
    );
    chip(geom.set_start, "设为当前", false);
    self.text_box(
        &format!("终点  {}", crate::format::format_time_ms(model.clip_end_ms)),
        geom.end_status,
        &self.comment_body_format,
        &self.text,
        0,
    );
    chip(geom.set_end, "设为当前", false);

    let labels = [
        ("分辨率", geom.resolution.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("插帧", geom.interp.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("帧率", geom.fps.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("弹幕", geom.danmaku.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("范围", geom.scope.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("增强", geom.enhance.first().map(|rect| rect.top).unwrap_or(0.0)),
        ("格式", geom.format.first().map(|rect| rect.top).unwrap_or(0.0)),
    ];
    for (label, top) in labels {
        self.text_box(
            label,
            Rect {
                left: geom.page.left + 18.0 * s,
                top,
                right: geom.page.left + 18.0 * s + 62.0 * s,
                bottom: top + 28.0 * s,
            },
            &self.comment_meta_format,
            &self.text_faint,
            0,
        );
    }

    for (index, rect) in geom.resolution.iter().enumerate() {
        chip(
            *rect,
            clip_resolution_label(CLIP_RESOLUTIONS[index]),
            model.clip_resolution as usize == index,
        );
    }
    for (index, rect) in geom.interp.iter().enumerate() {
        chip(*rect, if index == 0 { "关闭" } else { "开启" }, model.clip_interp == (index == 1));
    }
    for (index, rect) in geom.fps.iter().enumerate() {
        chip(
            *rect,
            &CLIP_FPS_OPTIONS[index].to_string(),
            model.clip_fps_out == CLIP_FPS_OPTIONS[index],
        );
    }
    for (index, rect) in geom.danmaku.iter().enumerate() {
        chip(
            *rect,
            if index == 0 { "关闭" } else { "显示" },
            model.clip_danmaku == (index == 1),
        );
    }
    for (index, rect) in geom.scope.iter().enumerate() {
        chip(
            *rect,
            ["全部", "滚动", "顶部", "底部"][index],
            model.clip_danmaku_scope as usize == index,
        );
    }
    for (index, rect) in geom.enhance.iter().enumerate() {
        chip(
            *rect,
            ["关闭", "CAS", "Anime4K"][index],
            model.clip_enhance as usize == index,
        );
    }
    for (index, rect) in geom.format.iter().enumerate() {
        chip(
            *rect,
            ["MP4", "GIF", "WebM"][index],
            model.clip_mode_index as usize == index,
        );
    }

    let preview_round = D2D1_ROUNDED_RECT {
        rect: to_d2d(geom.preview),
        radiusX: 9.0 * s,
        radiusY: 9.0 * s,
    };
    self.d2d.FillRoundedRectangle(&preview_round, &self.sidebar_chip);
    self.d2d.DrawRoundedRectangle(
        &preview_round,
        if model.clip_previewing || hot(geom.preview) {
            &self.accent_blue
        } else {
            &self.sidebar_panel_line
        },
        1.0 * s,
        None,
    );
    self.text_centered(
        if model.clip_previewing { "停止预览" } else { "预览选中" },
        geom.preview,
        &self.comment_body_format,
        if model.clip_previewing { &self.text } else { &self.text_dim },
    );

    let export_round = D2D1_ROUNDED_RECT {
        rect: to_d2d(geom.export),
        radiusX: 9.0 * s,
        radiusY: 9.0 * s,
    };
    self.d2d.FillRoundedRectangle(&export_round, &self.accent_blue);
    self.text_centered(
        if model.clip_exporting { "取消导出" } else { "开始导出" },
        geom.export,
        &self.comment_body_format,
        &self.accent_fg,
    );

    let progress_round = D2D1_ROUNDED_RECT {
        rect: to_d2d(geom.progress),
        radiusX: 2.0 * s,
        radiusY: 2.0 * s,
    };
    self.d2d.FillRoundedRectangle(&progress_round, &self.sidebar_chip);
    if model.clip_progress > 0.0 {
        let width = geom.progress.width() * model.clip_progress.clamp(0.0, 1.0);
        let fill = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: geom.progress.left,
                top: geom.progress.top,
                right: geom.progress.left + width,
                bottom: geom.progress.bottom,
            }),
            radiusX: 2.0 * s,
            radiusY: 2.0 * s,
        };
        self.d2d.FillRoundedRectangle(&fill, &self.accent_blue);
    }
    let status = if !model.clip_saved.is_empty() {
        format!("已保存：{}", model.clip_saved)
    } else if !model.clip_status.is_empty() {
        model.clip_status.clone()
    } else {
        "拖动时间轴或滚轮选范围，预览后开始导出。".to_string()
    };
    self.text_box(
        &status,
        geom.status,
        &self.comment_meta_format,
        if model.clip_status.contains("失败") || model.clip_status.contains("错误") {
            &self.danger_soft
        } else {
            &self.text_dim
        },
        0,
    );
}

unsafe fn draw_clip(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let geom = clip_layout(layout, model.sidebar_scroll);
        self.text_centered("‹", geom.back, &self.comment_body_format, &self.text_dim);
        self.text_box(
            "赛博松树",
            Rect {
                left: geom.panel.left,
                top: geom.panel.top,
                right: geom.back.left - 8.0 * s,
                bottom: geom.panel.top + 24.0 * s,
            },
            &self.comment_body_format,
            &self.text,
            0,
        );
        self.text_box(
            "剪一段视频，生产赛博琥珀（MP4 / GIF）",
            Rect {
                left: geom.panel.left,
                top: geom.panel.top + 24.0 * s,
                right: geom.panel.right,
                bottom: geom.panel.top + 44.0 * s,
            },
            &self.comment_meta_format,
            &self.text_faint,
            0,
        );
        self.popup_input_field(
            geom.start,
            if model.clip_start.is_empty() {
                "开始 00:00"
            } else {
                model.clip_start.as_str()
            },
            model.clip_start.is_empty(),
            model.clip_focus == ClipFocus::Start,
            layout,
        );
        self.popup_input_field(
            geom.end,
            if model.clip_end.is_empty() {
                "截至 00:10"
            } else {
                model.clip_end.as_str()
            },
            model.clip_end.is_empty(),
            model.clip_focus == ClipFocus::End,
            layout,
        );
        let hot = |rect: Rect| {
            model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false)
        };
        for (rect, label, on) in [
            (geom.mp4, "视频 MP4", !model.clip_gif),
            (geom.gif, "GIF", model.clip_gif),
        ] {
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(rect),
                radiusX: 9.0 * s,
                radiusY: 9.0 * s,
            };
            self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_chip);
            self.d2d.DrawRoundedRectangle(
                &rounded,
                if on {
                    &self.accent_blue
                } else if hot(rect) {
                    &self.panel_border
                } else {
                    &self.panel_border
                },
                if on { 1.4 * s } else { 1.0 * s },
                None,
            );
            self.text_centered(
                label,
                rect,
                &self.comment_body_format,
                if on { &self.text } else { &self.text_dim },
            );
        }
        if model.clip_gif {
            self.popup_input_field(
                geom.fps,
                if model.clip_fps.is_empty() {
                    "12"
                } else {
                    model.clip_fps.as_str()
                },
                model.clip_fps.is_empty(),
                model.clip_focus == ClipFocus::Fps,
                layout,
            );
            self.text_box(
                "帧率 · 1–30 fps",
                Rect {
                    left: geom.fps.right + 8.0 * s,
                    top: geom.fps.top,
                    right: geom.panel.right,
                    bottom: geom.fps.bottom,
                },
                &self.comment_meta_format,
                &self.text_faint,
                0,
            );
        } else {
            self.text_box(
                "MP4 会按精确时间重编码，保留源分辨率",
                Rect {
                    left: geom.fps.left,
                    top: geom.fps.top,
                    right: geom.panel.right,
                    bottom: geom.fps.bottom,
                },
                &self.comment_meta_format,
                &self.text_faint,
                0,
            );
        }
        let export_rect = geom.export;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(export_rect),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_chip);
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if hot(export_rect) {
                &self.accent_blue
            } else {
                &self.panel_border
            },
            1.2 * s,
            None,
        );
        self.text_centered(
            if model.clip_exporting {
                "取消生产"
            } else {
                "生产赛博琥珀"
            },
            export_rect,
            &self.comment_body_format,
            &self.text,
        );
        let track = D2D1_ROUNDED_RECT {
            rect: to_d2d(geom.progress),
            radiusX: 2.0 * s,
            radiusY: 2.0 * s,
        };
        self.d2d.FillRoundedRectangle(&track, &self.sidebar_chip);
        if model.clip_progress > 0.0 {
            let width = geom.progress.width() * model.clip_progress.clamp(0.0, 1.0);
            let fill = D2D1_ROUNDED_RECT {
                rect: to_d2d(Rect {
                    left: geom.progress.left,
                    top: geom.progress.top,
                    right: geom.progress.left + width,
                    bottom: geom.progress.bottom,
                }),
                radiusX: 2.0 * s,
                radiusY: 2.0 * s,
            };
            self.d2d.FillRoundedRectangle(&fill, &self.accent_blue);
        }
        let status_rect = Rect {
            left: geom.panel.left,
            top: geom.progress.bottom + 7.0 * s,
            right: geom.panel.right,
            bottom: geom.panel.bottom,
        };
        let status = if !model.clip_saved.is_empty() {
            format!("赛博琥珀已保存：{}", model.clip_saved)
        } else if !model.clip_status.is_empty() {
            model.clip_status.clone()
        } else {
            "先选开始和截至位置，再生产赛博琥珀。".to_string()
        };
        self.text_box(
            &status,
            status_rect,
            &self.comment_meta_format,
            if model.clip_status.contains("失败") || model.clip_status.contains("错误") {
                &self.danger_soft
            } else {
                &self.text_dim
            },
            0,
        );
    }

    unsafe fn draw_settings(&self, model: &UiModel, layout: &Layout) {
        if model.audio_fx_open {
            self.draw_audio_fx(model, layout);
            return;
        }
        let s = layout.scale;
        let content = layout.sidebar_content;
        let quality_value = if model.codec.is_empty() {
            model.quality_label.clone()
        } else {
            format!("{} · {}", model.quality_label, model.codec)
        };
        let rows: Vec<(&str, String, bool)> = if model.is_live {
            vec![
                ("直播画质", quality_value, false),
                (
                    "置顶",
                    if model.ontop { "开" } else { "关" }.to_string(),
                    true,
                ),
                (
                    "仅音频",
                    if model.audio_only { "开" } else { "关" }.to_string(),
                    true,
                ),
                ("音量均衡 / EQ", model.audio_fx.summary(), true),
            ]
        } else {
            vec![
                ("当前画质", quality_value, true),
                (
                    "默认画质",
                    quality_height_label(model.player_quality_height).to_string(),
                    true,
                ),
                ("音轨", model.audio_label.clone(), true),
                ("音量均衡 / EQ", model.audio_fx.summary(), true),
                ("插帧", interp_level_label(model), true),
                ("画质增强", model.enhance.label().to_string(), true),
                (
                    "置顶",
                    if model.ontop { "开" } else { "关" }.to_string(),
                    true,
                ),
                (
                    "仅音频",
                    if model.audio_only { "开" } else { "关" }.to_string(),
                    true,
                ),
            ]
        };
        let menu_state = if model.is_live {
            None
        } else {
            match model.settings_menu {
                Some(SettingsMenu::Quality) => Some((0usize, model.quality_rows.len())),
                Some(SettingsMenu::DefaultQuality) => {
                    Some((1usize, DEFAULT_QUALITY_HEIGHTS.len()))
                }
                Some(SettingsMenu::Audio) => Some((2usize, model.audio_rows.len())),
                Some(SettingsMenu::Interp) => Some((4usize, model.interp_rows.len())),
                Some(SettingsMenu::Enhance) => Some((5usize, model.enhance_rows.len())),
                None => None,
            }
        };
        let expanded_row = menu_state.map(|(row, _)| row);
        let expanded_h = menu_state
            .map(|(_, count)| settings_menu_height(s, count))
            .unwrap_or(0.0);
        let content_h = rows.len() as f32 * 48.0 * s + expanded_h;
        let visible_h = (content.height() - 8.0 * s).max(1.0);
        let max_scroll = (content_h - visible_h).max(0.0);
        let scroll = model.sidebar_scroll.clamp(0.0, max_scroll);
        for (index, (label, value, editable)) in rows.iter().enumerate() {
            let rect = layout.settings_row(index, scroll, expanded_row, expanded_h);
            if rect.bottom < content.top || rect.top > content.bottom - 8.0 * s {
                continue;
            }
            let editable = *editable;
            let open = expanded_row == Some(index);
            let hot = editable
                && model
                    .pointer
                    .map(|(x, y)| rect.contains(x, y))
                    .unwrap_or(false);
            if hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 10.0 * s,
                    radiusY: 10.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_hover);
            }
            self.text_box(
                label,
                Rect {
                    left: rect.left + 6.0 * s,
                    right: rect.left + 6.0 * s + rect.width() * 0.42,
                    ..rect
                },
                &self.comment_body_format,
                if open {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_dim
                },
                0,
            );
            self.text_box(
                value,
                Rect {
                    left: rect.right - 6.0 * s - rect.width() * 0.55,
                    right: rect.right - 6.0 * s,
                    ..rect
                },
                &self.comment_body_format,
                if editable {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_faint
                },
                2,
            );
        }
        if let Some((row, count)) = menu_state {
            self.draw_settings_menu_inline(model, layout, scroll, row, count);
        }
    }

    /// The 音效 panel: 10-band EQ curve, presets, loudness levelling and
    /// output gain, matching the mobile AudioFxPanel in function.
    unsafe fn draw_audio_fx(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let geom = audio_fx_layout(layout, model.sidebar_scroll);
        if geom.panel.bottom < content.top || geom.panel.top > content.bottom {
            return;
        }
        let fx = &model.audio_fx;
        let enabled = fx.enabled;
        let text = if enabled {
            &self.sidebar_text
        } else {
            &self.sidebar_text_dim
        };

        // Header: title on the left, a × back button on the right.
        self.text_box(
            "音量均衡 / EQ",
            Rect {
                left: geom.back.left - 180.0 * s,
                top: geom.back.top,
                right: geom.back.left - 6.0 * s,
                bottom: geom.back.top + 24.0 * s,
            },
            &self.info_label_format,
            &self.sidebar_text,
            0,
        );
        self.text_box(
            "10 段均衡器 · 音量统一",
            Rect {
                left: geom.back.left - 180.0 * s,
                top: geom.back.top + 22.0 * s,
                right: geom.back.left - 6.0 * s,
                bottom: geom.back.bottom,
            },
            &self.comment_meta_format,
            &self.sidebar_text_faint,
            0,
        );
        let back = D2D1_ROUNDED_RECT {
            rect: to_d2d(geom.back),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&back, &self.sidebar_chip);
        self.text_centered("×", geom.back, &self.body_format, &self.sidebar_text_dim);

        // Enable master switch.
        self.text_box(
            "启用音效",
            geom.master,
            &self.comment_body_format,
            &self.sidebar_text,
            0,
        );
        self.sidebar_switch(geom.master_switch, fx.enabled, false, s);

        // EQ card + response curve.
        let card = D2D1_ROUNDED_RECT {
            rect: to_d2d(geom.curve),
            radiusX: 14.0 * s,
            radiusY: 14.0 * s,
        };
        self.d2d.FillRoundedRectangle(&card, &self.sidebar_panel_bg);
        self.d2d
            .DrawRoundedRectangle(&card, &self.sidebar_panel_line, 1.0 * s, None);
        self.text_box(
            "频率响应",
            Rect {
                left: geom.curve.left + 12.0 * s,
                top: geom.curve.top + 5.0 * s,
                right: geom.curve.right - 12.0 * s,
                bottom: geom.curve.top + 23.0 * s,
            },
            &self.comment_meta_format,
            &self.sidebar_text_dim,
            0,
        );
        self.text_box(
            "拖动节点",
            Rect {
                left: geom.curve.left + 12.0 * s,
                top: geom.curve.top + 5.0 * s,
                right: geom.curve.right - 12.0 * s,
                bottom: geom.curve.top + 23.0 * s,
            },
            &self.comment_meta_format,
            &self.sidebar_text_faint,
            2,
        );
        let plot = audio_fx_plot(geom.curve, s);
        for gain in [-12.0f32, -6.0, 0.0, 6.0, 12.0] {
            let y = audio_fx_band_y(plot, gain);
            let brush = if gain == 0.0 {
                &self.sidebar_text_faint
            } else {
                &self.sidebar_panel_line
            };
            self.line(plot.left, y, plot.right, y, 1.0 * s, brush);
        }
        for frequency in crate::audiofx::BANDS {
            let x = audio_fx_band_x(plot, frequency);
            self.line(x, plot.top, x, plot.bottom, 1.0 * s, &self.sidebar_panel_line);
        }
        let frequencies: Vec<f32> = (0..=96)
            .map(|index| 20.0 * 1000f32.powf(index as f32 / 96.0))
            .collect();
        let gains = fx.response(&frequencies);
        let curve_brush = if enabled {
            &self.accent_blue
        } else {
            &self.sidebar_text_faint
        };
        let mut previous = None;
        for (frequency, gain) in frequencies.iter().zip(gains.iter()) {
            let point = Vector2::new(
                audio_fx_band_x(plot, *frequency),
                audio_fx_band_y(plot, *gain),
            );
            if let Some(last) = previous {
                self.d2d
                    .DrawLine(last, point, curve_brush, 2.0 * s, None);
            }
            previous = Some(point);
        }
        for (index, gain) in fx.gains.iter().enumerate() {
            let center = Vector2::new(
                audio_fx_band_x(plot, crate::audiofx::BANDS[index]),
                audio_fx_band_y(plot, *gain),
            );
            let radius = if model.audio_fx_drag == Some(index) {
                6.5 * s
            } else {
                4.5 * s
            };
            let node = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: center,
                radiusX: radius,
                radiusY: radius,
            };
            self.d2d.FillEllipse(&node, curve_brush);
            let dot = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: center,
                radiusX: 1.8 * s,
                radiusY: 1.8 * s,
            };
            self.d2d.FillEllipse(&dot, &self.sidebar_wallpaper);
        }

        // Preset chips (4 + 3).
        for (index, chip) in geom.chips.iter().enumerate() {
            let selected = fx.preset == index as i32;
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(*chip),
                radiusX: chip.height() * 0.5,
                radiusY: chip.height() * 0.5,
            };
            if selected {
                self.d2d.FillRoundedRectangle(&rounded, &self.accent_blue);
            } else {
                self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_chip);
                self.d2d.DrawRoundedRectangle(
                    &rounded,
                    &self.sidebar_panel_line,
                    1.0 * s,
                    None,
                );
            }
            self.text_centered(
                crate::audiofx::PRESET_NAMES[index],
                *chip,
                &self.comment_meta_format,
                if selected {
                    &self.accent_fg
                } else if enabled {
                    &self.sidebar_text
                } else {
                    &self.sidebar_text_faint
                },
            );
        }

        // Loudness levelling.
        self.text_box(
            "音量统一",
            Rect {
                bottom: geom.unify.top + 24.0 * s,
                ..geom.unify
            },
            &self.comment_body_format,
            &self.sidebar_text,
            0,
        );
        self.text_box(
            "压缩动态，让不同视频的响度更接近",
            Rect {
                top: geom.unify.top + 24.0 * s,
                ..geom.unify
            },
            &self.comment_meta_format,
            &self.sidebar_text_faint,
            0,
        );
        self.sidebar_switch(geom.unify_switch, fx.unify, false, s);

        self.draw_audio_fx_slider(
            geom.strength,
            geom.strength_track,
            fx.strength,
            "强度",
            &format!("{}%", (fx.strength * 100.0).round() as i32),
            enabled && fx.unify,
            s,
        );
        self.draw_audio_fx_slider(
            geom.preamp,
            geom.preamp_track,
            (fx.preamp + 6.0) / 12.0,
            "输出增益",
            &format!("{}{:.1} dB", if fx.preamp > 0.0 { "+" } else { "" }, fx.preamp),
            enabled,
            s,
        );

        self.text_centered(
            "恢复默认",
            geom.reset,
            &self.comment_body_format,
            if enabled {
                &text
            } else {
                &self.sidebar_text_faint
            },
        );
    }

    unsafe fn draw_audio_fx_slider(
        &self,
        rect: Rect,
        track: Rect,
        value: f32,
        label: &str,
        value_text: &str,
        active: bool,
        s: f32,
    ) {
        let title_brush = if active {
            &self.sidebar_text
        } else {
            &self.sidebar_text_faint
        };
        self.text_box(
            label,
            Rect {
                bottom: rect.top + 24.0 * s,
                ..rect
            },
            &self.comment_body_format,
            title_brush,
            0,
        );
        self.text_box(
            value_text,
            Rect {
                bottom: rect.top + 24.0 * s,
                ..rect
            },
            &self.comment_meta_format,
            title_brush,
            2,
        );
        self.fill(track, &self.sidebar_panel_line);
        let clamped = value.clamp(0.0, 1.0);
        let knob_x = track.left + track.width() * clamped;
        self.fill(
            Rect {
                right: knob_x,
                ..track
            },
            if active {
                &self.accent_blue
            } else {
                &self.sidebar_text_faint
            },
        );
        let knob = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
            point: Vector2::new(knob_x, (track.top + track.bottom) * 0.5),
            radiusX: 5.0 * s,
            radiusY: 5.0 * s,
        };
        self.d2d.FillEllipse(
            &knob,
            if active {
                &self.accent_blue
            } else {
                &self.sidebar_text_faint
            },
        );
    }

    /// Inline 设置 menu: it occupies the list flow directly below its parent
    /// row, with no floating card, title, border or "Esc 关闭" line. Option rows
    /// use the same typography and hover treatment as the settings list.
    unsafe fn draw_settings_menu_inline(
        &self,
        model: &UiModel,
        layout: &Layout,
        scroll: f32,
        row: usize,
        count: usize,
    ) {
        let s = layout.scale;
        let content = layout.sidebar_content;
        let menu = layout.settings_menu_rect(row, count, scroll);
        if menu.bottom < content.top || menu.top > content.bottom {
            return;
        }
        for index in 0..count {
            let rect = layout.settings_menu_option(row, count, scroll, index);
            if rect.bottom < content.top || rect.top > content.bottom - 4.0 * s {
                continue;
            }
            let (label, detail, current, locked) = match model.settings_menu {
                Some(SettingsMenu::DefaultQuality) => {
                    let Some(height) = DEFAULT_QUALITY_HEIGHTS.get(index) else {
                        continue;
                    };
                    (
                        quality_height_label(*height),
                        if *height == 0 { "始终最高" } else { "上限" },
                        model.player_quality_height == *height,
                        false,
                    )
                }
                Some(SettingsMenu::Quality) => {
                    let Some(item) = model.quality_rows.get(index) else {
                        continue;
                    };
                    (
                        item.label.as_str(),
                        item.detail.as_str(),
                        item.current,
                        item.locked,
                    )
                }
                Some(SettingsMenu::Audio) => {
                    let Some(item) = model.audio_rows.get(index) else {
                        continue;
                    };
                    (
                        item.label.as_str(),
                        item.detail.as_str(),
                        item.current,
                        false,
                    )
                }
                Some(SettingsMenu::Interp) => {
                    let Some(item) = model.interp_rows.get(index) else {
                        continue;
                    };
                    (
                        item.label.as_str(),
                        item.detail.as_str(),
                        item.current,
                        false,
                    )
                }
                Some(SettingsMenu::Enhance) => {
                    let Some(item) = model.enhance_rows.get(index) else {
                        continue;
                    };
                    (
                        item.label.as_str(),
                        item.detail.as_str(),
                        item.current,
                        false,
                    )
                }
                None => return,
            };
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            if hot && !locked {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(rect),
                    radiusX: 8.0 * s,
                    radiusY: 8.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.sidebar_hover);
            }
            if current {
                self.d2d.FillEllipse(
                    &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                        point: Vector2::new(rect.left + 10.0 * s, (rect.top + rect.bottom) * 0.5),
                        radiusX: 2.5 * s,
                        radiusY: 2.5 * s,
                    },
                    &self.accent,
                );
            }
            self.text_box(
                label,
                Rect {
                    left: rect.left + 18.0 * s,
                    right: rect.left + 18.0 * s + rect.width() * 0.64,
                    ..rect
                },
                &self.comment_body_format,
                if locked {
                    &self.sidebar_text_faint
                } else if current {
                    &self.accent
                } else {
                    &self.sidebar_text
                },
                0,
            );
            self.text_box(
                detail,
                Rect {
                    left: rect.right - 6.0 * s - rect.width() * 0.40,
                    right: rect.right - 6.0 * s,
                    ..rect
                },
                &self.comment_body_format,
                if locked {
                    &self.sidebar_text_faint
                } else {
                    &self.sidebar_text_dim
                },
                2,
            );
        }
    }

    /// One paper card that morphs between the toolbar and a bottom panel
    /// (precision seek or playback speed). The toolbar content fades out over
    /// the first part of the morph, the panel content fades in over the
    /// second, and the panel rows are clipped by the growing card so they are
    /// revealed from the bottom.
    unsafe fn draw_bottom_panel(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let mix = model.precision_mix.clamp(0.0, 1.0);
        // Smootherstep: zero velocity and zero acceleration at both ends, so
        // the card eases out of the pill and settles without a last-frame
        // snap even after a fast open/close toggle.
        let ease = mix * mix * mix * (mix * (mix * 6.0 - 15.0) + 10.0);
        let target = if model.panel == 2 {
            layout.speed_panel
        } else {
            layout.precision
        };
        let card = lerp_rect(layout.panel, target, ease);
        if model.panel == 2 {
            self.draw_home_panel_plain(card, 12.0 * s, card, model.light_sidebar);
        } else {
            self.draw_home_panel(card, 12.0 * s, card, model.light_sidebar);
        }

        // The toolbar clears the card first; the panel fades in behind it
        // over a longer overlap. Both fades use a smoothstep of their own so
        // the content never pops in at a fixed opacity threshold.
        let toolbar_fade = (ease / 0.42).clamp(0.0, 1.0);
        let toolbar_opacity = 1.0 - toolbar_fade * toolbar_fade * (3.0 - 2.0 * toolbar_fade);
        if model.chrome_shown && toolbar_opacity > 0.01 {
            if toolbar_opacity >= 0.995 {
                self.draw_toolbar_contents(model, layout);
            } else {
                let layer = self.d2d.CreateLayer(None).ok();
                if let Some(layer) = &layer {
                    let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
                        contentBounds: to_d2d(layout.stage),
                        geometricMask: ManuallyDrop::new(None),
                        maskAntialiasMode:
                            windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: toolbar_opacity,
                        opacityBrush: ManuallyDrop::new(None),
                        layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
                    };
                    self.d2d.PushLayer(&params, layer);
                }
                self.draw_toolbar_contents(model, layout);
                if layer.is_some() {
                    self.d2d.PopLayer();
                }
            }
        }

        let panel_fade = ((ease - 0.10) / 0.68).clamp(0.0, 1.0);
        let precision_opacity = panel_fade * panel_fade * (3.0 - 2.0 * panel_fade);
        if precision_opacity > 0.01 {
            // The precision panel is wider than the pill: clip its full-width
            // layout to the growing card so the extra columns unfold smoothly
            // instead of painting outside the paper while it morphs.
            let clip = to_d2d(card);
            self.d2d
                .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            if precision_opacity >= 0.995 {
                self.draw_panel_content(model, layout);
            } else {
                let layer = self.d2d.CreateLayer(None).ok();
                if let Some(layer) = &layer {
                    let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
                        contentBounds: to_d2d(card),
                        geometricMask: ManuallyDrop::new(None),
                        maskAntialiasMode:
                            windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: precision_opacity,
                        opacityBrush: ManuallyDrop::new(None),
                        layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
                    };
                    self.d2d.PushLayer(&params, layer);
                }
                self.draw_panel_content(model, layout);
                if layer.is_some() {
                    self.d2d.PopLayer();
                }
            }
            self.d2d.PopAxisAlignedClip();
        }
        if model.panel == 1 && model.precision_mix > 0.5 {
            self.draw_precision_preview(model, layout);
        }
    }

    unsafe fn draw_panel_content(&mut self, model: &UiModel, layout: &Layout) {
        if model.panel == 2 {
            self.draw_speed(model, layout);
        } else {
            self.draw_precision(model, layout);
        }
    }

    /// 36px coral play/pause cell shared by the toolbar and the precision
    /// panel, so both controls are pixel-identical.
    unsafe fn draw_play_button(&self, rect: Rect, playing: bool, s: f32) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.accent);
        let center = Vector2::new(
            (rect.left + rect.right) * 0.5,
            (rect.top + rect.bottom) * 0.5,
        );
        if playing {
            for sign in [-1.0f32, 1.0] {
                self.fill(
                    Rect {
                        left: center.X + sign * 4.0 * s - 1.2 * s,
                        top: center.Y - 6.0 * s,
                        right: center.X + sign * 4.0 * s + 1.2 * s,
                        bottom: center.Y + 6.0 * s,
                    },
                    &self.accent_fg,
                );
            }
        } else {
            let scale = 10.0 * s;
            let transform = Matrix3x2 {
                M11: scale,
                M12: 0.0,
                M21: 0.0,
                M22: scale,
                M31: center.X - 4.0 * s,
                M32: center.Y - 6.0 * s,
            };
            self.render_target.SetTransform(&transform);
            if let Ok(geometry) = self.play_geometry.cast::<ID2D1Geometry>() {
                if let Ok(brush) = self.accent_fg.cast::<ID2D1Brush>() {
                    let _ = self
                        .render_target
                        .FillGeometry(&geometry, &brush, None::<&ID2D1Brush>);
                }
            }
            self.render_target.SetTransform(&Matrix3x2::identity());
        }
    }

    /// Playback speed: one flat picker wheel filling the toolbar. The wheel
    /// owns the drag and wheel input; there are no presets or extra readout.
    unsafe fn draw_speed(&mut self, model: &UiModel, layout: &Layout) {
        let speed = crate::speed::clamp(model.speed_preview);
        self.draw_speed_wheel(layout, speed, model.speed_base, model.tuner_offset);
    }

    /// A flat horizontal picker wheel modelled on the precision frame ruler:
    /// every speed stop owns one tick, the reel travels under a fixed centre
    /// aim line, and a tall red needle marks the stop under the middle. The
    /// selected value is read out above the ruler, so the red line never
    /// crosses a label.
    unsafe fn draw_speed_wheel(&self, layout: &Layout, speed: f32, base: f32, offset: f32) {
        let s = layout.scale;
        let card = layout.speed_wheel;
        let centre = (card.left + card.right) * 0.5;
        let gap = crate::speed::WHEEL_GAP * s;
        let base_index = crate::speed::index_of(base) as f32;

        // Readout: the number carries the emphasis, the unit steps down to
        // secondary ink so `1.0倍` reads as a value, not a sentence.
        let label = crate::speed::label(speed);
        let number = label.trim_end_matches('倍');
        let unit = "倍";
        let number_w = self.text_width(number, &self.speed_value_format);
        let unit_w = self.text_width(unit, &self.small_format);
        let unit_gap = 1.2 * s;
        let total = number_w + unit_gap + unit_w;
        let start = centre - total * 0.5;
        let baseline = card.top + 23.0 * s;
        self.text_on_baseline(
            number,
            start,
            baseline,
            number_w + 2.0 * s,
            &self.speed_value_format,
            &self.accent_blue,
        );
        self.text_on_baseline(
            unit,
            start + number_w + unit_gap,
            baseline,
            unit_w + 2.0 * s,
            &self.small_format,
            &self.text_dim,
        );

        let strip = Rect {
            left: card.left + 12.0 * s,
            top: card.top + 31.0 * s,
            right: card.right - 12.0 * s,
            bottom: card.bottom - 9.0 * s,
        };
        let strip_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(strip),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&strip_round, &self.chip);
        self.d2d
            .DrawRoundedRectangle(&strip_round, &self.panel_border, 1.0 * s, None);

        let label_top = strip.top + 5.0 * s;
        let label_bottom = strip.top + 18.0 * s;
        let tick_top = label_bottom + 4.0 * s;
        let baseline_y = strip.bottom - 8.0 * s;
        // The ruler needs a floor: ticks stand on this hairline instead of
        // floating in the middle of the inset.
        self.line(
            strip.left + 8.0 * s,
            baseline_y,
            strip.right - 8.0 * s,
            baseline_y,
            1.0 * s,
            &self.sidebar_panel_line,
        );

        let clip = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: strip.left + 1.0 * s,
            top: strip.top + 1.0 * s,
            right: strip.right - 1.0 * s,
            bottom: strip.bottom - 1.0 * s,
        };
        self.d2d
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

        for (index, value) in crate::speed::TICKS.iter().enumerate() {
            let x = centre + (index as f32 - base_index) * gap + offset;
            if x < strip.left - 30.0 * s || x > strip.right + 30.0 * s {
                continue;
            }
            let at_aim = (x - centre).abs() < 1.0 * s;
            if !at_aim {
                let major = value.fract().abs() < 0.001;
                let distance = (x - centre).abs() / gap;
                let (top, width, brush): (f32, f32, &ID2D1SolidColorBrush) = if major {
                    (tick_top, 1.6 * s, &self.accent_blue)
                } else if distance < 1.6 {
                    (tick_top + 4.0 * s, 1.0 * s, &self.text_dim)
                } else if distance < 3.6 {
                    (tick_top + 4.0 * s, 1.0 * s, &self.text_faint)
                } else {
                    (tick_top + 4.0 * s, 1.0 * s, &self.sidebar_text_faint)
                };
                self.line(x, top, x, baseline_y, width, brush);
                if major {
                    self.line(
                        x - 3.5 * s,
                        tick_top,
                        x + 3.5 * s,
                        tick_top,
                        1.0 * s,
                        &self.accent_blue,
                    );
                }
            }
            if !at_aim {
                let distance = (x - centre).abs() / gap;
                let brush = if distance < 1.6 {
                    &self.text_dim
                } else if distance < 3.6 {
                    &self.text_faint
                } else {
                    &self.sidebar_text_faint
                };
                self.text_centered(
                    &crate::speed::label(*value),
                    Rect {
                        left: x - 28.0 * s,
                        top: label_top,
                        right: x + 28.0 * s,
                        bottom: label_bottom,
                    },
                    &self.speed_scale_format,
                    brush,
                );
            }
        }
        self.d2d.PopAxisAlignedClip();

        // Full-height centred needle with rounded caps. The stop under it is
        // the one that will be committed; the centre label is omitted above.
        let aim_w = 2.5 * s;
        let aim_rect = Rect {
            left: centre - aim_w * 0.5,
            top: strip.top + 3.0 * s,
            right: centre + aim_w * 0.5,
            bottom: strip.bottom - 3.0 * s,
        };
        let aim_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(aim_rect),
            radiusX: aim_w * 0.5,
            radiusY: aim_w * 0.5,
        };
        self.d2d.FillRoundedRectangle(&aim_round, &self.aim_line);
    }

    /// Hover storyboard + exact time bubble for the precision panel's heatmap
    /// track. The normal toolbar has the same feedback; this is drawn outside
    /// the precision card's clip so the thumbnail can sit above the panel.
    unsafe fn draw_precision_preview(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let Some(preview_ms) = model.drag_preview.or(model.hover_preview) else {
            return;
        };
        if model.duration_ms == 0 {
            return;
        }
        let track = layout.precision_track;
        let fraction = (preview_ms as f32 / model.duration_ms as f32).clamp(0.0, 1.0);
        let anchor_x = track.left + track.width() * fraction;
        let bubble_w = 86.0 * s;
        let bubble_bottom = layout.precision.top - 6.0 * s;
        let bubble_top = bubble_bottom - 26.0 * s;
        let bubble_left = (anchor_x - bubble_w * 0.5)
            .clamp(track.left, (track.right - bubble_w).max(track.left));
        let bubble = Rect {
            left: bubble_left,
            top: bubble_top,
            right: bubble_left + bubble_w,
            bottom: bubble_bottom,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(bubble),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.stats_panel);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
        self.text_centered(
            &crate::format::format_time_ms(preview_ms),
            bubble,
            &self.body_format,
            &self.text,
        );
        if let Some(cell) = &model.storyboard_cell {
            let image_w = 176.0 * s;
            let image_h = 99.0 * s;
            let max_right = layout.top_bar.right.max(image_w + 8.0 * s);
            let left = (anchor_x - image_w * 0.5)
                .clamp(8.0 * s, (max_right - image_w - 8.0 * s).max(8.0 * s));
            let top = (bubble_top - 6.0 * s - image_h).max(layout.top_bar.bottom + 4.0 * s);
            let frame = Rect {
                left,
                top,
                right: left + image_w,
                bottom: top + image_h,
            };
            if cell.image.width > 0 && cell.image.height > 0 && cell.time_ms == preview_ms {
                let _ = self.draw_image(&cell.image, frame);
                self.stroke_rect(frame, 1.0 * s, &self.panel_border);
            }
        }
    }

    /// Precision seek: one full-width energy/progress bar above one full-width
    /// time ruler. This is the content of the card that the toolbar morphs
    /// into; it deliberately has no title, no close button, no A/B row and no
    /// frame-step field (spacebar and the picture own play/pause).
    unsafe fn draw_precision(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let position = model.drag_preview.unwrap_or(model.position_ms);
        let duration = model.duration_ms;
        // Full-width heatmap track.
        let track = layout.precision_track;
        let track_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(track),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(&track_round, &self.chip);
        self.d2d
            .DrawRoundedRectangle(&track_round, &self.panel_border, 1.0 * s, None);
        let fraction = if duration > 0 {
            (position as f32 / duration as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let play_x = track.left + fraction * track.width();
        if fraction > 0.002 {
            // The played portion is a quiet blue wash, so the row still reads
            // as a progress bar even when the danmaku heatmap is empty.
            let played = D2D1_ROUNDED_RECT {
                rect: to_d2d(Rect {
                    left: track.left + 1.0 * s,
                    top: track.top + 1.0 * s,
                    right: play_x.max(track.left + 2.0 * s),
                    bottom: track.bottom - 1.0 * s,
                }),
                radiusX: 8.0 * s,
                radiusY: 8.0 * s,
            };
            self.d2d.FillRoundedRectangle(&played, &self.loop_fill);
        }
        let count = model.heatmap.len().max(1);
        let gap = 1.0 * s;
        let bar_w = ((track.width() - gap * (count - 1) as f32) / count as f32).max(1.0);
        for (index, value) in model.heatmap.iter().enumerate() {
            if *value == 0 {
                continue;
            }
            let bar_h = (2.0 * s + (*value as f32 / 255.0) * (track.height() - 7.0 * s))
                .min(track.height() - 4.0 * s);
            let left = track.left + index as f32 * (bar_w + gap);
            self.fill(
                Rect {
                    left,
                    top: track.bottom - 2.0 * s - bar_h,
                    right: left + bar_w,
                    bottom: track.bottom - 2.0 * s,
                },
                if *value > 170 {
                    &self.heat_hot
                } else {
                    &self.heat
                },
            );
        }
        self.line(
            track.left,
            track.bottom - 2.0 * s,
            play_x,
            track.bottom - 2.0 * s,
            2.0 * s,
            &self.accent_blue,
        );
        self.line(
            play_x,
            track.top + 3.0 * s,
            play_x,
            track.bottom - 3.0 * s,
            1.5 * s,
            &self.accent_blue,
        );
        // Full-width, endless absolute-time ruler. Every mark belongs to a
        // fixed timestamp on the video timeline, so while playback advances
        // the whole strip glides left at one tick gap per second and each
        // label travels with its own mark. Long marks (every 5 s) carry the
        // time label and keep the old full height, one-second marks use two
        // thirds of the band, and half-second marks use one third.
        let wheel = layout.precision_wheel;
        let wheel_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(wheel),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&wheel_round, &self.chip);
        self.d2d
            .DrawRoundedRectangle(&wheel_round, &self.panel_border, 1.0 * s, None);
        let centre = (wheel.left + wheel.right) * 0.5;
        let label_top = wheel.top + 2.0 * s;
        let label_bottom = wheel.top + 15.0 * s;
        let tick_top = wheel.top + 18.0 * s;
        let tick_bottom = wheel.bottom - 7.0 * s;
        let band = Rect {
            left: centre - 24.0 * s,
            top: wheel.top + 2.0 * s,
            right: centre + 24.0 * s,
            bottom: wheel.bottom - 2.0 * s,
        };
        let band_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(band),
            radiusX: 7.0 * s,
            radiusY: 7.0 * s,
        };
        self.d2d.FillRoundedRectangle(&band_round, &self.loop_fill);

        let clip = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: wheel.left + 1.0 * s,
            top: wheel.top + 1.0 * s,
            right: wheel.right - 1.0 * s,
            bottom: wheel.bottom - 1.0 * s,
        };
        self.d2d
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        let ridge_gap = 12.0 * s;
        let tick_step_ms = 500.0_f64;
        // The needle time is the preview position plus the finger's
        // sub-tick travel during a drag. Playback never resets this offset,
        // so the scale keeps sliding smoothly instead of jumping once a
        // second.
        let view_ms = position as f64
            + (model.tuner_offset as f64 / ridge_gap as f64) * 1000.0;
        let (first, last) =
            tuner_index_range(view_ms, wheel.width() * 0.5, ridge_gap, tick_step_ms);
        let tick_height = tick_bottom - tick_top;
        for index in first..=last {
            let tick_ms = index as f64 * tick_step_ms;
            let x = centre + ((tick_ms - view_ms) / 1000.0) as f32 * ridge_gap;
            if x < wheel.left - 30.0 * s || x > wheel.right + 30.0 * s {
                continue;
            }
            let major = index.rem_euclid(10) == 0;
            let second = index.rem_euclid(2) == 0;
            // Time outside [0, duration] does not exist in the video. Keep
            // its marks full height but neutral gray, so the invalid ends of
            // the endless scale never read as blue playable time.
            let in_range = tick_ms >= 0.0 && tick_ms <= duration as f64;
            // The red aim needle owns the exact centre. Leave the scale's own
            // graduation out there, otherwise its blue cap peeks out from
            // behind the needle as a second, slightly offset "T".
            let at_aim = (x - centre).abs() < 1.0 * s;
            if !at_aim {
                let (height, width, brush): (f32, f32, &ID2D1SolidColorBrush) = if !in_range {
                    (tick_height, 1.0 * s, &self.text_faint)
                } else if major {
                    (tick_height, 1.6 * s, &self.accent_blue)
                } else if second {
                    (tick_height * 2.0 / 3.0, 1.0 * s, &self.text_dim)
                } else {
                    (tick_height / 3.0, 1.0 * s, &self.text_faint)
                };
                self.line(x, tick_bottom - height, x, tick_bottom, width, brush);
            }
            if in_range
                && major
                && x >= wheel.left + 30.0 * s
                && x <= wheel.right - 30.0 * s
            {
                // Labels are the tick's own absolute timestamp, so they move
                // with the mark under the needle rather than being retimed
                // every frame.
                let label = crate::format::format_time(tick_ms.round() as u64);
                self.text_centered(
                    &label,
                    Rect {
                        left: x - 30.0 * s,
                        top: label_top,
                        right: x + 30.0 * s,
                        bottom: label_bottom,
                    },
                    &self.hud_format,
                    &self.text_dim,
                );
            }
        }
        self.d2d.PopAxisAlignedClip();

        // One long red needle marks the exact seek point. It runs past the
        // scale's ticks at both ends and is the only mark at the centre; the
        // scrolling strip always returns here.
        self.line(
            centre,
            label_bottom,
            centre,
            wheel.bottom - 2.0 * s,
            2.0 * s,
            &self.aim_line,
        );

    }

    /// The toolbar is the same home-page paper as the sidebar lane: an opaque
    /// warm-paper pill with the three wallpaper glows and the 3px dot texture,
    /// clipped by the pill's rounded corners. No video bleed, no glass blur.
    /// Rounded home-page surface used by the toolbar and the loading/status
    /// cards. Base paper, the three wallpaper glows, the dot grid and a 1px
    /// hairline are clipped by the rounded rect, so the video never bleeds
    /// through and every floating panel shares one material.
    unsafe fn draw_home_panel(&self, rect: Rect, radius: f32, origin: Rect, light: bool) {
        self.draw_home_panel_stroke(rect, radius, origin, light, true);
    }

    /// The speed card is the whole toolbar: same paper, no rim.
    unsafe fn draw_home_panel_plain(&self, rect: Rect, radius: f32, origin: Rect, light: bool) {
        self.draw_home_panel_stroke(rect, radius, origin, light, false);
    }

    unsafe fn draw_home_panel_stroke(
        &self,
        rect: Rect,
        radius: f32,
        _origin: Rect,
        light: bool,
        stroke: bool,
    ) {
        let s = self.layout.scale;
        let panel = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: radius,
            radiusY: radius,
        };
        self.d2d.FillRoundedRectangle(
            &panel,
            if light {
                &self.window_bg_light
            } else {
                &self.window_bg
            },
        );
        if stroke {
            self.d2d
                .DrawRoundedRectangle(&panel, &self.sidebar_panel_line, 1.0 * s, None);
        }
    }

    /// Accent arc on a faint track. The arc rotates once the caller advances
    /// `phase`; it is used by the centered loading prompt.
    unsafe fn draw_loading_ring(&self, center: Vector2, radius: f32, thickness: f32, phase: f32) {
        let track = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
            point: center,
            radiusX: radius,
            radiusY: radius,
        };
        self.d2d.DrawEllipse(
            &track,
            &self.sidebar_panel_line,
            thickness,
            Some(&self.icon_stroke),
        );
        let start = phase - std::f32::consts::FRAC_PI_2;
        let sweep = 4.4;
        let end = start + sweep;
        let point = |angle: f32| {
            Vector2::new(
                center.X + angle.cos() * radius,
                center.Y + angle.sin() * radius,
            )
        };
        let Ok(geometry) = self._d2d_factory.CreatePathGeometry() else {
            return;
        };
        let Ok(sink) = geometry.Open() else {
            return;
        };
        sink.BeginFigure(point(start), D2D1_FIGURE_BEGIN_FILLED);
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: point(end),
            size: D2D_SIZE_F {
                width: radius,
                height: radius,
            },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: D2D1_ARC_SIZE_LARGE,
        });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        let _ = sink.Close();
        let Ok(geometry) = geometry.cast::<ID2D1Geometry>() else {
            return;
        };
        let Ok(brush) = self.accent.cast::<ID2D1Brush>() else {
            return;
        };
        self.render_target
            .DrawGeometry(&geometry, &brush, thickness, Some(&self.icon_stroke));
    }

    /// Centered prompt while the picture is loading or buffering. It is
    /// deliberately background-free: the ring, stage and live transfer rows
    /// float on the splash paper or the frozen frame instead of a card.
    unsafe fn draw_loading_prompt(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let stage = layout.stage;
        let right = layout.uncovered_right(model.sidebar_open);
        let content_w = (320.0 * s).min(((right - stage.left) - 48.0 * s).max(240.0 * s));
        let content_h = if model.load_network {
            184.0 * s
        } else {
            104.0 * s
        };
        let cx = (stage.left + right) * 0.5;
        let cy = (stage.top + stage.bottom) * 0.5;
        let content = Rect {
            left: cx - content_w * 0.5,
            top: cy - content_h * 0.5,
            right: cx + content_w * 0.5,
            bottom: cy + content_h * 0.5,
        };
        let phase = (self.frames as f32 * 0.085) % std::f32::consts::TAU;
        self.draw_loading_ring(
            Vector2::new(cx, content.top + 18.0 * s),
            16.0 * s,
            2.4 * s,
            phase,
        );
        // Splash means the first picture has not arrived; a buffering frame
        // that is already visible keeps the 正在缓冲 wording.
        let title = if model.status.contains("定位") {
            "正在定位"
        } else if model.buffering && !model.splash {
            "正在缓冲"
        } else {
            "正在加载视频"
        };
        self.loading_text_centered(
            title,
            Rect {
                left: content.left + 12.0 * s,
                top: content.top + 42.0 * s,
                right: content.right - 12.0 * s,
                bottom: content.top + 66.0 * s,
            },
            &self.tab_active_format,
            &self.sidebar_text,
            model.light_sidebar,
        );
        let stage_text = if model.load_stage.is_empty() {
            if model.status.is_empty() {
                "正在准备播放…"
            } else {
                model.status.as_str()
            }
        } else {
            model.load_stage.as_str()
        };
        self.loading_text_centered(
            &format!("阶段  {stage_text}"),
            Rect {
                left: content.left + 12.0 * s,
                top: content.top + 68.0 * s,
                right: content.right - 12.0 * s,
                bottom: content.top + 90.0 * s,
            },
            &self.hint_format,
            &self.sidebar_text_dim,
            model.light_sidebar,
        );
        if !model.load_network {
            return;
        }
        // Required bandwidth follows playback speed: at 2× the stream needs
        // twice its nominal bitrate to keep the same buffer lead.
        let demand_bps = (model
            .video_bitrate
            .saturating_add(model.audio_bitrate) as f64
            * model.speed as f64)
            .round() as u64;
        let speed_bps = (model.net_bps.max(0.0) * 8.0).round() as u64;
        let rows = [
            ("所需码率", format_bitrate(demand_bps)),
            ("下载速度", format_bitrate(speed_bps)),
            ("加载线程", model.download_threads.to_string()),
        ];
        let row_w = (260.0 * s).min(content_w - 24.0 * s);
        let left = cx - row_w * 0.5;
        let right = cx + row_w * 0.5;
        let mut top = content.top + 98.0 * s;
        for (label, value) in rows {
            self.loading_text(
                label,
                left,
                top,
                row_w * 0.46,
                &self.small_format,
                &self.sidebar_text_dim,
                model.light_sidebar,
            );
            self.loading_text_right(
                &value,
                right,
                top,
                row_w * 0.54,
                &self.body_format,
                &self.sidebar_text,
                model.light_sidebar,
            );
            top += 24.0 * s;
        }
    }

    /// Loading-overlay text with a one-pixel halo in the theme's paper/ink
    /// colour. The overlay has no card, so this keeps the copy readable over
    /// bright or busy frames without painting a background box.
    fn loading_text_centered(
        &self,
        text: &str,
        rect: Rect,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
        light: bool,
    ) {
        let halo = if light {
            &self.window_bg_light
        } else {
            &self.window_bg
        };
        self.text_centered(
            text,
            Rect {
                left: rect.left,
                top: rect.top + 1.0,
                right: rect.right,
                bottom: rect.bottom + 1.0,
            },
            format,
            halo,
        );
        self.text_centered(text, rect, format, brush);
    }

    fn loading_text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        max_width: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
        light: bool,
    ) {
        let halo = if light {
            &self.window_bg_light
        } else {
            &self.window_bg
        };
        self.text(text, x, y + 1.0, max_width, format, halo);
        self.text(text, x, y, max_width, format, brush);
    }

    fn loading_text_right(
        &self,
        text: &str,
        right: f32,
        y: f32,
        max_width: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
        light: bool,
    ) {
        let halo = if light {
            &self.window_bg_light
        } else {
            &self.window_bg
        };
        self.text_right(text, right, y + 1.0, max_width, format, halo);
        self.text_right(text, right, y, max_width, format, brush);
    }

    /// Accent frame around the entire client while paused: a crisp 4px line
    /// plus a 1px inner hairline. There is no inner halo band, so the line
    /// sits directly against the picture; the OS window shadow is the only
    /// soft edge. The radius follows the window corners in windowed mode and
    /// goes square in fullscreen / maximize.
    ///
    /// The player window is clipped by a GDI region with a 16 logical-pixel
    /// corner (`window::apply_player_region`). Every arc here is concentric
    /// with that region: a rounded rect inset by `d` gets radius `16*s - d`,
    /// so the stroke's outer edge lands on the window edge instead of leaving
    /// a widening wedge at each corner. Paused uses the red accent; the ended
    /// state keeps the blue frame.
    unsafe fn draw_pause_frame(&self, layout: &Layout, model: &UiModel) {
        let s = layout.scale;
        let width = layout.width;
        let height = layout.height;
        let stroke = 4.0 * s;
        let inset = stroke * 0.5 + 0.1 * s;
        if width <= inset * 2.0 || height <= inset * 2.0 {
            return;
        }
        let window_radius = if model.fullscreen || model.maximized {
            0.0
        } else {
            16.0 * s
        };
        let radius = (window_radius - inset).max(0.0);
        let frame = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: inset,
                top: inset,
                right: width - inset,
                bottom: height - inset,
            }),
            radiusX: radius,
            radiusY: radius,
        };
        // No inner halo band: the old 7px glow showed as a pale strip between
        // the frame and the picture, which read as a corner gap. The window
        // shadow supplies the soft outer edge instead. Paused and finished both
        // use the red accent; the frame is drawn only for those states.
        self.d2d
            .DrawRoundedRectangle(&frame, &self.aim_line, stroke, None);
        let hair_inset = inset + 4.5 * s;
        let hair_radius = (window_radius - hair_inset).max(0.0);
        let inner = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: hair_inset,
                top: hair_inset,
                right: width - hair_inset,
                bottom: height - hair_inset,
            }),
            radiusX: hair_radius,
            radiusY: hair_radius,
        };
        self.d2d
            .DrawRoundedRectangle(&inner, &self.panel_border, 1.0 * s, None);
    }

    unsafe fn draw_toolbar_contents(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;

        // Normal seek bar: the mobile 36-cell grid. Played cells use the app
        // accent, unplayed cells the theme's translucent track tint. There is
        // no knob: dragging fills cells and the time bubble above the bar is
        // the pointer feedback. The advanced precision ruler is drawn by
        // `draw_precision_track` and is deliberately untouched.
        let fraction = if model.duration_ms > 0 {
            (model.drag_preview.unwrap_or(model.position_ms) as f32 / model.duration_ms as f32)
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        let gap = PROGRESS_GRID_GAP * s;
        let cell_h = (PROGRESS_GRID_HEIGHT * s).min(layout.track.height());
        let cell_w = (layout.track.width() - (PROGRESS_GRID_CELLS as f32 - 1.0) * gap)
            / PROGRESS_GRID_CELLS as f32;
        if cell_w > 0.0 {
            let top = layout.track.top + (layout.track.height() - cell_h) * 0.5;
            let filled = progress_grid_filled(fraction);
            for index in 0..PROGRESS_GRID_CELLS {
                let left = layout.track.left + index as f32 * (cell_w + gap);
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(Rect {
                        left,
                        top,
                        right: left + cell_w,
                        bottom: top + cell_h,
                    }),
                    radiusX: PROGRESS_GRID_RADIUS * s,
                    radiusY: PROGRESS_GRID_RADIUS * s,
                };
                self.d2d.FillRoundedRectangle(
                    &rounded,
                    if index < filled {
                        &self.accent_blue
                    } else {
                        &self.grid_empty
                    },
                );
            }
        }

        // Loop menu trigger wears the same chip as every other toolbar cell.
        let loop_hot = model
            .pointer
            .map(|(x, y)| layout.loop_btn.contains(x, y))
            .unwrap_or(false);
        let loop_active = model.loop_menu_open || model.loop_mode == o11a1::settings::LOOP_ONE;
        self.draw_toolbar_cell(layout.loop_btn, loop_active, loop_hot, s);
        self.icon_loop(
            (layout.loop_btn.left + layout.loop_btn.right) * 0.5,
            (layout.loop_btn.top + layout.loop_btn.bottom) * 0.5,
            s,
            loop_active,
        );

        // Divider rules between the three groups.
        self.fill(layout.divider1, &self.panel_border);
        self.fill(layout.divider2, &self.panel_border);
        self.fill(layout.divider3, &self.panel_border);

        // Storyboard / time bubble above the seek band. The time sits on an
        // opaque warm-paper pill so it stays legible over any video frame.
        // While the precision panel is taking over, its own preview owns the
        // bubble so the two never overlap.
        if model.precision_mix < 0.5 {
        if let Some(preview_ms) = model.drag_preview.or(model.hover_preview) {
            let fraction = if model.duration_ms > 0 {
                (preview_ms as f32 / model.duration_ms as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let anchor_x = layout.track.left + layout.track.width() * fraction;
            let bubble_w = 86.0 * s;
            let bubble = Rect {
                left: (anchor_x - bubble_w * 0.5)
                    .clamp(layout.track.left, layout.track.right - bubble_w),
                top: layout.panel.top - 36.0 * s,
                right: 0.0,
                bottom: layout.panel.top - 10.0 * s,
            };
            let bubble = Rect {
                right: bubble.left + bubble_w,
                ..bubble
            };
            let bubble_rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(bubble),
                radiusX: 7.0 * s,
                radiusY: 7.0 * s,
            };
            self.d2d
                .FillRoundedRectangle(&bubble_rounded, &self.stats_panel);
            self.d2d
                .DrawRoundedRectangle(&bubble_rounded, &self.panel_border, 1.0 * s, None);
            self.text_centered(
                &crate::format::format_time_ms(preview_ms),
                bubble,
                &self.body_format,
                &self.text,
            );
            if let Some(cell) = &model.storyboard_cell {
                let image_w = 176.0 * s;
                let image_h = 99.0 * s;
                let max_right = layout.top_bar.right.max(image_w + 8.0 * s);
                let left = (anchor_x - image_w * 0.5)
                    .clamp(8.0 * s, (max_right - image_w - 8.0 * s).max(8.0 * s));
                let top = (bubble.top - 6.0 * s - image_h).max(layout.top_bar.bottom + 4.0 * s);
                let frame = Rect {
                    left,
                    top,
                    right: left + image_w,
                    bottom: top + image_h,
                };
                if cell.image.width > 0 && cell.image.height > 0 && cell.time_ms == preview_ms {
                    let _ = self.draw_image(&cell.image, frame);
                    self.stroke_rect(frame, 1.0 * s, &self.panel_border);
                }
            }
        }
        }

        self.draw_toolbar_buttons(model, layout);
        self.draw_toolbar_tooltip(model, layout);
    }

    /// One toolbar cell. Active toggles/tabs get only a soft blue wash; no
    /// outline, halo or underline. Hover adds a tactile outline; idle stays on
    /// the quiet chip.
    unsafe fn draw_toolbar_cell(&self, rect: Rect, active: bool, hot: bool, s: f32) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        if active {
            self.d2d
                .FillRoundedRectangle(&rounded, &self.toolbar_active);
        } else if hot {
            self.d2d.FillRoundedRectangle(&rounded, &self.hover);
            self.d2d
                .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
        } else {
            self.d2d.FillRoundedRectangle(&rounded, &self.chip);
        }
    }

    unsafe fn draw_toolbar_buttons(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let buttons = layout.toolbar_buttons;
        for (index, rect) in buttons.iter().enumerate() {
            let hot = model
                .pointer
                .map(|(x, y)| rect.contains(x, y))
                .unwrap_or(false);
            let active = match index {
                TB_PRECISION => model.panel == 1 && model.precision_mix > 0.001,
                TB_SPEED => model.panel == 2 && model.precision_mix > 0.001,
                TB_MUTE => model.muted,
                TB_DANMAKU => model.danmaku_popup,
                TB_INFO => model.sidebar_open && model.sidebar_tab == SidebarTab::Info,
                TB_COMMENTS => model.sidebar_open && model.sidebar_tab == SidebarTab::Comments,
                TB_SERIES => model.sidebar_open && model.sidebar_tab == SidebarTab::Episodes,
                TB_PERF => model.sidebar_open && model.sidebar_tab == SidebarTab::Performance,
                TB_SETTINGS => model.sidebar_open && model.sidebar_tab == SidebarTab::Settings,
                TB_CLIP => false,
                _ => false,
            };
            self.draw_toolbar_cell(*rect, active, hot, s);
            let cx = (rect.left + rect.right) * 0.5;
            let cy = (rect.top + rect.bottom) * 0.5;
            let ink = if active { &self.accent } else { &self.text };
            match index {
                TB_PRECISION => self.icon_precision(cx, cy, s, active),
                TB_SPEED => self.icon_speed(cx, cy, s, active),
                TB_MUTE => self.icon_volume(cx, cy, s, model.muted),
                TB_DANMAKU => self.icon_danmaku(
                    cx,
                    cy,
                    s,
                    if active {
                        &self.accent
                    } else if model.danmaku_visible {
                        &self.text
                    } else {
                        &self.text_faint
                    },
                    model.danmaku_visible,
                ),
                TB_INFO => self.icon_info(cx, cy, s, ink),
                TB_COMMENTS => self.icon_comments(cx, cy, s, ink),
                TB_SERIES => self.icon_series(cx, cy, s, ink),
                TB_PERF => self.icon_perf(cx, cy, s, ink),
                TB_SETTINGS => self.icon_gear(cx, cy, s, ink),
                TB_CLIP => self.icon_pine(cx, cy, s, ink),
                _ => {}
            }
        }
    }

    unsafe fn draw_toolbar_tooltip(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let Some((px, py)) = model.pointer else {
            return;
        };
        let mut anchor = None;
        let mut label: Option<String> = None;
        if layout.loop_btn.contains(px, py) {
            anchor = Some(layout.loop_btn);
            label = Some(
                match model.loop_mode {
                    o11a1::settings::LOOP_PAUSE => "结束行为：暂停",
                    o11a1::settings::LOOP_ONE => "结束行为：循环",
                    _ => "结束行为：继续",
                }
                .to_string(),
            );
        } else {
            for (index, rect) in layout.toolbar_buttons.iter().enumerate() {
                if !rect.contains(px, py) {
                    continue;
                }
                anchor = Some(*rect);
                label = Some(match index {
                    TB_PRECISION => {
                        if model.panel == 1 && model.precision_mix > 0.001 {
                            "返回工具栏".to_string()
                        } else {
                            "进阶进度条".to_string()
                        }
                    }
                    TB_SPEED => {
                        if model.panel == 2 && model.precision_mix > 0.001 {
                            "返回工具栏".to_string()
                        } else {
                            "播放速度".to_string()
                        }
                    }
                    TB_MUTE => {
                        if model.muted {
                            "取消静音".to_string()
                        } else {
                            "静音".to_string()
                        }
                    }
                    TB_DANMAKU => {
                        format!("弹幕：{}", if model.danmaku_visible { "开" } else { "关" })
                    }
                    TB_INFO => "视频信息".to_string(),
                    TB_COMMENTS => "评论".to_string(),
                    TB_SERIES => "选集".to_string(),
                    TB_PERF => "性能".to_string(),
                    TB_SETTINGS => "设置".to_string(),
                    TB_CLIP => "赛博松树".to_string(),
                    _ => String::new(),
                });
                break;
            }
        }
        let (Some(anchor), Some(label)) = (anchor, label) else {
            return;
        };
        if label.is_empty() {
            return;
        }
        let width = (label.chars().count() as f32 * 11.0 + 26.0).max(48.0) * s;
        let height = 26.0 * s;
        let left = ((anchor.left + anchor.right) * 0.5 - width * 0.5).clamp(
            layout.stage.left + 8.0 * s,
            (layout.stage.right - width - 8.0 * s).max(8.0 * s),
        );
        let bottom = layout.panel.top - 8.0 * s;
        let rect = Rect {
            left,
            top: bottom - height,
            right: left + width,
            bottom,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 6.0 * s,
            radiusY: 6.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&rounded, &self.sidebar_panel_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.sidebar_panel_line, 1.0 * s, None);
        self.text_centered(&label, rect, &self.hint_format, &self.sidebar_text);
    }

    /// Wheel volume feedback: one full-bleed vertical capsule at the picture's
    /// right edge. The capsule itself is the bar — no wider card around it —
    /// so the track and the accent fill span its whole width. Its glass base
    /// is rebound by `apply_sidebar_theme` every frame: warm translucent paper
    /// in light mode, dark chrome in dark mode, with the video stream still
    /// visible through both.
    unsafe fn draw_volume_osd(&self, model: &UiModel, layout: &Layout) {
        if !model.volume_wheel {
            return;
        }
        let s = layout.scale;
        let stage = layout.stage;
        let track_w = 12.0 * s;
        let track_h = (260.0 * s).min((stage.height() - 210.0 * s).max(120.0 * s));
        let right = layout.uncovered_right(model.sidebar_open) - 24.0 * s;
        let centered_top = stage.top + (stage.height() - track_h) * 0.5;
        let max_bottom = (stage.bottom - 128.0 * s).max(stage.top + track_h + 16.0 * s);
        let top = centered_top
            .min(max_bottom - track_h)
            .max(stage.top + 16.0 * s);
        let bar = Rect {
            left: right - track_w,
            top,
            right,
            bottom: top + track_h,
        };
        let bar_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(bar),
            radiusX: track_w * 0.5,
            radiusY: track_w * 0.5,
        };
        // Glass base: theme-aware and translucent, so the moving picture stays
        // part of the surface instead of being covered by opaque paper.
        self.d2d
            .FillRoundedRectangle(&bar_round, &self.volume_glass);
        // The empty part is the same capsule, only tinted. A separate card
        // would shrink the bar, which is exactly what this design avoids.
        self.d2d
            .FillRoundedRectangle(&bar_round, &self.volume_track);

        let fraction = if model.muted {
            0.0
        } else {
            model.volume_osd.clamp(0.0, 1.0)
        };
        if fraction > 0.002 {
            let fill_h = (bar.height() * fraction).max(track_w);
            let fill = Rect {
                left: bar.left,
                top: bar.bottom - fill_h,
                right: bar.right,
                bottom: bar.bottom,
            };
            let fill_round = D2D1_ROUNDED_RECT {
                rect: to_d2d(fill),
                radiusX: track_w * 0.5,
                radiusY: track_w * 0.5,
            };
            self.d2d.FillRoundedRectangle(&fill_round, &self.accent_blue);
        }
        // Rim last so the capsule keeps its edge at 100% volume.
        self.d2d
            .DrawRoundedRectangle(&bar_round, &self.panel_border, 1.0 * s, None);
    }

    unsafe fn draw_loop_menu(&self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let rect = layout.loop_menu;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 10.0 * s,
            radiusY: 10.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
        let labels = ["循环", "继续", "下一分P", "暂停"];
        for (index, row) in layout.loop_rows.iter().enumerate() {
            let active = model.loop_mode == o11a1::settings::LOOP_MENU_ORDER[index];
            let hot = model
                .pointer
                .map(|(x, y)| row.contains(x, y))
                .unwrap_or(false);
            if active {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(*row),
                    radiusX: 7.0 * s,
                    radiusY: 7.0 * s,
                };
                self.d2d
                    .FillRoundedRectangle(&rounded, &self.toolbar_active);
                self.d2d
                    .DrawRoundedRectangle(&rounded, &self.toolbar_active_line, 1.0 * s, None);
            } else if hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(*row),
                    radiusX: 7.0 * s,
                    radiusY: 7.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.hover);
            }
            self.text_centered(
                labels[index],
                *row,
                &self.body_format,
                if active {
                    &self.text
                } else {
                    &self.text_dim
                },
            );
        }
    }

    /// Floating companion cue over the picture. A quiet paper note for 吐槽 /
    /// 高能 / 提问, and a louder but still paper-toned card for a 跳过 offer with
    /// two explicit buttons. The card sits above the toolbar, clear of the
    /// centered subtitle band, and keeps the same place when chrome hides.
    unsafe fn draw_cue(&self, model: &UiModel, layout: &Layout) {
        let Some(cue) = &model.cue else {
            return;
        };
        let s = layout.scale;
        let geom = cue_card_layout(layout, cue);
        let card = geom.card;
        let (accent, label) = match cue.kind.as_str() {
            "skip_offer" => (&self.info_fav_on, "可跳过"),
            "ask" => (&self.info_like_on, "想问你"),
            "highlight" => (&self.info_coin_on, "高能"),
            _ => (&self.accent_blue, "吐槽"),
        };
        let skip_offer = cue.skip_ms.is_some();
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(card),
            radiusX: 14.0 * s,
            radiusY: 14.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.stats_panel);
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if skip_offer {
                accent
            } else {
                &self.panel_border
            },
            if skip_offer { 1.3 * s } else { 1.0 * s },
            None,
        );
        // Accent rail, inset from the rounded edge so it reads as part of the
        // paper rather than a full-height border.
        let rail = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: card.left + 10.0 * s,
                top: card.top + 15.0 * s,
                right: card.left + 13.0 * s,
                bottom: card.bottom - 15.0 * s,
            }),
            radiusX: 1.5 * s,
            radiusY: 1.5 * s,
        };
        self.d2d.FillRoundedRectangle(&rail, accent);

        let text_left = card.left + 24.0 * s;
        self.text(
            label,
            text_left,
            card.top + 13.0 * s,
            120.0 * s,
            &self.comment_name_format,
            accent,
        );
        let label_w = self.text_width(label, &self.comment_name_format);
        let clock = match cue.skip_ms {
            Some(skip) => format!("{} – {}", format_time(cue.at_ms), format_time(skip)),
            None => format_time(cue.at_ms),
        };
        self.text(
            &clock,
            text_left + label_w + 10.0 * s,
            card.top + 14.0 * s,
            (geom.close.left - text_left - label_w - 44.0 * s).max(52.0 * s),
            &self.small_format,
            &self.text_faint,
        );
        if cue.queued > 0 {
            self.text(
                &format!("+{}", cue.queued),
                geom.close.left - 34.0 * s,
                card.top + 14.0 * s,
                22.0 * s,
                &self.small_format,
                &self.text_faint,
            );
        }

        // Close affordance: a hairline X with a quiet hover disc. Clicking the
        // body of a comment card dismisses it too; a skip offer needs an
        // explicit button so a stray click cannot jump the video.
        let close_hot = model
            .pointer
            .map(|(x, y)| geom.close.contains(x, y))
            .unwrap_or(false);
        if close_hot {
            let disc = D2D1_ROUNDED_RECT {
                rect: to_d2d(geom.close),
                radiusX: 7.0 * s,
                radiusY: 7.0 * s,
            };
            self.d2d.FillRoundedRectangle(&disc, &self.hover);
        }
        let cx = (geom.close.left + geom.close.right) * 0.5;
        let cy = (geom.close.top + geom.close.bottom) * 0.5;
        let ink = if close_hot {
            &self.text
        } else {
            &self.text_faint
        };
        self.line(cx - 3.5 * s, cy - 3.5 * s, cx + 3.5 * s, cy + 3.5 * s, 1.1 * s, ink);
        self.line(cx + 3.5 * s, cy - 3.5 * s, cx - 3.5 * s, cy + 3.5 * s, 1.1 * s, ink);

        let body_top = card.top + 40.0 * s;
        let body_h = if skip_offer {
            64.0 * s
        } else {
            (card.bottom - 18.0 * s - body_top).max(20.0 * s)
        };
        self.text_wrapped(
            &ellipsize(&cue.text, if skip_offer { 100 } else { 130 }),
            text_left,
            body_top,
            (card.right - 24.0 * s - text_left).max(80.0 * s),
            body_h,
            &self.info_body_format,
            &self.text,
        );

        if let Some(skip) = cue.skip_ms {
            let skip_hot = model
                .pointer
                .map(|(x, y)| geom.skip.contains(x, y))
                .unwrap_or(false);
            let keep_hot = model
                .pointer
                .map(|(x, y)| geom.keep.contains(x, y))
                .unwrap_or(false);
            let btn = D2D1_ROUNDED_RECT {
                rect: to_d2d(geom.skip),
                radiusX: 8.0 * s,
                radiusY: 8.0 * s,
            };
            self.d2d.FillRoundedRectangle(&btn, accent);
            if skip_hot {
                self.d2d.FillRoundedRectangle(&btn, &self.hover);
            }
            self.text_centered(
                &format!("跳过 · {}", format_time(skip)),
                geom.skip,
                &self.body_format,
                &self.top_bg,
            );
            let keep = D2D1_ROUNDED_RECT {
                rect: to_d2d(geom.keep),
                radiusX: 8.0 * s,
                radiusY: 8.0 * s,
            };
            self.d2d.FillRoundedRectangle(&keep, &self.chip);
            if keep_hot {
                self.d2d.FillRoundedRectangle(&keep, &self.hover);
            }
            self.d2d
                .DrawRoundedRectangle(&keep, &self.panel_border, 1.0 * s, None);
            self.text_centered("保留", geom.keep, &self.body_format, &self.text_dim);
        }

        // Draining auto-hide line: time left for a comment, distance to the
        // end of the skip range for an offer.
        let track_top = card.bottom - 11.0 * s;
        let track = Rect {
            left: card.left + 18.0 * s,
            top: track_top,
            right: card.right - 18.0 * s,
            bottom: track_top + 2.0 * s,
        };
        let track_rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(track),
            radiusX: 1.0 * s,
            radiusY: 1.0 * s,
        };
        self.d2d.FillRoundedRectangle(&track_rounded, &self.chip);
        let fraction = cue.progress.clamp(0.0, 1.0);
        if fraction > 0.002 {
            let fill = Rect {
                left: track.left,
                top: track.top,
                right: track.left + track.width() * fraction,
                bottom: track.bottom,
            };
            let fill_rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(fill),
                radiusX: 1.0 * s,
                radiusY: 1.0 * s,
            };
            self.d2d.FillRoundedRectangle(&fill_rounded, accent);
        }
    }

    unsafe fn draw_undo_toast(&mut self, undo: &UndoToastUi, layout: &Layout) {
        let s = layout.scale;
        let rect = layout.undo_toast;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 8.0 * s,
            radiusY: 8.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.accent, 1.0 * s, None);
        self.text(
            &undo.text,
            rect.left + 12.0 * s,
            rect.top + 9.0 * s,
            (layout.undo_button.left - rect.left - 18.0 * s).max(60.0),
            &self.small_format,
            &self.text,
        );
        let button = layout.undo_button;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(button),
            radiusX: 6.0 * s,
            radiusY: 6.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.accent);
        self.text_centered("撤销", button, &self.hint_format, &self.text);
    }

    unsafe fn draw_dm_menu(&mut self, model: &UiModel, menu: &DanmakuMenuUi, layout: &Layout) {
        let s = layout.scale;
        let panel = dm_menu_rect(menu.x, menu.y, layout.width, layout.height, s);
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(panel),
            radiusX: 8.0 * s,
            radiusY: 8.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
        self.d2d
            .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
        for (index, label) in DM_MENU_LABELS.iter().enumerate() {
            let row = dm_menu_row(panel, index, s);
            let hot = model
                .pointer
                .map(|(x, y)| row.contains(x, y))
                .unwrap_or(false);
            if hot {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: to_d2d(row),
                    radiusX: 5.0 * s,
                    radiusY: 5.0 * s,
                };
                self.d2d.FillRoundedRectangle(&rounded, &self.hover);
            }
            self.text(
                label,
                row.left + 10.0 * s,
                row.top + 8.0 * s,
                row.width() - 20.0 * s,
                &self.small_format,
                &self.text,
            );
        }
        self.fill(
            Rect {
                left: panel.left + 8.0 * s,
                top: dm_menu_row(panel, DM_MENU_REPORT, s).top - 2.0 * s,
                right: panel.right - 8.0 * s,
                bottom: dm_menu_row(panel, DM_MENU_REPORT, s).top - 1.0 * s,
            },
            &self.panel_border,
        );
        if menu.submenu {
            let report = dm_report_rect(panel, layout.width, layout.height, s);
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(report),
                radiusX: 8.0 * s,
                radiusY: 8.0 * s,
            };
            self.d2d.FillRoundedRectangle(&rounded, &self.toast_bg);
            self.d2d
                .DrawRoundedRectangle(&rounded, &self.panel_border, 1.0 * s, None);
            for (index, label) in DM_REPORT_LABELS.iter().enumerate() {
                let row = dm_report_row(report, index, s);
                let hot = model
                    .pointer
                    .map(|(x, y)| row.contains(x, y))
                    .unwrap_or(false);
                if hot {
                    let rounded = D2D1_ROUNDED_RECT {
                        rect: to_d2d(row),
                        radiusX: 5.0 * s,
                        radiusY: 5.0 * s,
                    };
                    self.d2d.FillRoundedRectangle(&rounded, &self.hover);
                }
                let label = if index < DM_REPORT_LABELS.len() - 1 {
                    format!("{} {}", index + 1, label)
                } else {
                    "其他".to_string()
                };
                self.text(
                    &label,
                    row.left + 10.0 * s,
                    row.top + 8.0 * s,
                    row.width() - 20.0 * s,
                    &self.small_format,
                    &self.text,
                );
            }
        }
    }

    unsafe fn draw_danmaku_popup(&mut self, model: &UiModel, layout: &Layout) {
        let s = layout.scale;
        let popup = layout.popup;
        // Same opaque warm-paper material as the toolbar: the popup used to
        // be a translucent dark toast, which let the video read through the
        // controls and made the settings text noisy.
        self.draw_home_panel(popup, 10.0 * s, popup, model.light_sidebar);
        self.text(
            "弹幕设置",
            popup.left + 16.0 * s,
            popup.top + 12.0 * s,
            160.0 * s,
            &self.comment_name_format,
            &self.text,
        );

        // Send row: a direct time point (blank = current playback), the text
        // and the send button. The time field accepts `83` or `1:23`.
        let time_placeholder = format!("当前 {}", crate::format::format_time(model.position_ms));
        let time_text = if model.danmaku_time.is_empty() {
            time_placeholder.as_str()
        } else {
            model.danmaku_time.as_str()
        };
        self.popup_input_field(
            layout.popup_time,
            time_text,
            model.danmaku_time.is_empty(),
            model.danmaku_time_focus,
            layout,
        );
        let text_text = if model.danmaku_input.is_empty() {
            "发个弹幕…"
        } else {
            model.danmaku_input.as_str()
        };
        self.popup_input_field(
            layout.popup_text,
            text_text,
            model.danmaku_input.is_empty(),
            model.danmaku_input_focus,
            layout,
        );
        let send = layout.popup_send;
        let can_send = !model.danmaku_input.trim().is_empty() && !model.danmaku_sending;
        let send_round = D2D1_ROUNDED_RECT {
            rect: to_d2d(send),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(
            &send_round,
            if can_send {
                &self.accent_blue
            } else {
                &self.chip
            },
        );
        self.text_centered(
            if model.danmaku_sending { "发送中" } else { "发送" },
            send,
            &self.comment_body_format,
            if can_send || model.danmaku_sending {
                &self.text
            } else {
                &self.text_faint
            },
        );

        // Row 0 follows the same label + control geometry as the rows below:
        // the label shares the left column and the switch sits in the right
        // column. The switch has no fill at all — only its border and text
        // colour change with the state.
        let toggle = layout.popup_toggle;
        let hot = model
            .pointer
            .map(|(x, y)| toggle.contains(x, y))
            .unwrap_or(false);
        self.popup_switch("弹幕", toggle, model.danmaku_visible, hot, layout);

        self.popup_slider(
            "透明度",
            layout.popup_opacity,
            model.danmaku_opacity as f32 / 100.0,
            &format!("{}%", model.danmaku_opacity),
            layout,
        );
        self.popup_slider(
            "字号",
            layout.popup_font,
            (model.danmaku_font as f32 - 50.0) / 100.0,
            &format!("{}%", model.danmaku_font),
            layout,
        );
        self.popup_slider(
            "速度",
            layout.popup_speed,
            (model.danmaku_speed as f32 - 50.0) / 150.0,
            &format!("{}%", model.danmaku_speed),
            layout,
        );
        self.popup_label("区域", layout.popup_area[0], layout);
        for (index, rect) in layout.popup_area.iter().enumerate() {
            let value = [25, 50, 75, 100][index];
            self.popup_choice(
                *rect,
                &format!("{value}%"),
                model.danmaku_area == value,
                layout,
            );
        }
        self.popup_label("屏蔽", layout.popup_blocks[0], layout);
        let block_labels = ["滚动", "顶部", "底部"];
        let block_active = [model.block_scroll, model.block_top, model.block_bottom];
        for (index, rect) in layout.popup_blocks.iter().enumerate() {
            self.popup_choice(*rect, block_labels[index], block_active[index], layout);
        }
        let density_hot = model
            .pointer
            .map(|(x, y)| layout.popup_density.contains(x, y))
            .unwrap_or(false);
        self.popup_switch(
            "分布密度",
            layout.popup_density,
            model.density_on,
            density_hot,
            layout,
        );
    }

    /// One rounded text box inside the danmaku popup. Focused boxes get an
    /// accent border; empty text shows `placeholder` in the faint colour.
    unsafe fn popup_input_field(
        &self,
        rect: Rect,
        text: &str,
        placeholder: bool,
        focused: bool,
        layout: &Layout,
    ) {
        let s = layout.scale;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 9.0 * s,
            radiusY: 9.0 * s,
        };
        self.d2d.FillRoundedRectangle(&rounded, &self.chip);
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if focused {
                &self.accent_blue
            } else {
                &self.panel_border
            },
            1.0 * s,
            None,
        );
        self.text_box(
            text,
            Rect {
                left: rect.left + 9.0 * s,
                top: rect.top,
                right: rect.right - 8.0 * s,
                bottom: rect.bottom,
            },
            &self.comment_body_format,
            if placeholder {
                &self.text_faint
            } else {
                &self.text
            },
            0,
        );
        if focused && caret_visible() {
            let width = if placeholder {
                0.0
            } else {
                self.text_width(text, &self.comment_body_format)
            };
            let x = (rect.left + 9.0 * s + width).min(rect.right - 5.0 * s);
            self.fill(
                Rect {
                    left: x,
                    top: rect.top + 7.0 * s,
                    right: x + 1.5 * s,
                    bottom: rect.bottom - 7.0 * s,
                },
                &self.accent_blue,
            );
        }
    }

    /// One popup boolean row: left label plus a right-aligned hollow pill.
    /// Only the border and the 开/关 ink change colour; the popup paper shows
    /// through, so the switch never reads as a filled banner.
    unsafe fn popup_switch(&self, label: &str, row: Rect, on: bool, hot: bool, layout: &Layout) {
        let s = layout.scale;
        self.popup_label(label, row, layout);
        let switch = Rect {
            left: layout.popup.right - 16.0 * s - 54.0 * s,
            top: (row.top + row.bottom) * 0.5 - 14.0 * s,
            right: layout.popup.right - 16.0 * s,
            bottom: (row.top + row.bottom) * 0.5 + 14.0 * s,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(switch),
            radiusX: 14.0 * s,
            radiusY: 14.0 * s,
        };
        self.d2d.DrawRoundedRectangle(
            &rounded,
            if on || hot {
                &self.accent_blue
            } else {
                &self.text_faint
            },
            1.5 * s,
            None,
        );
        self.text_centered(
            if on { "开" } else { "关" },
            switch,
            &self.comment_body_format,
            &self.text,
        );
    }

    /// Uniform left-column label for a 40px popup row; `anchor` is any control
    /// in that row.
    unsafe fn popup_label(&self, label: &str, anchor: Rect, layout: &Layout) {
        let s = layout.scale;
        let mid = (anchor.top + anchor.bottom) * 0.5;
        self.text_box(
            label,
            Rect {
                left: layout.popup.left + 16.0 * s,
                top: mid - 20.0 * s,
                right: layout.popup.left + 96.0 * s,
                bottom: mid + 20.0 * s,
            },
            &self.comment_body_format,
            &self.text_dim,
            0,
        );
    }

    unsafe fn popup_slider(
        &self,
        label: &str,
        track: Rect,
        fraction: f32,
        value: &str,
        layout: &Layout,
    ) {
        let s = layout.scale;
        let mid = (track.top + track.bottom) * 0.5;
        self.text_box(
            label,
            Rect {
                left: layout.popup.left + 16.0 * s,
                top: mid - 20.0 * s,
                right: layout.popup.left + 96.0 * s,
                bottom: mid + 20.0 * s,
            },
            &self.comment_body_format,
            &self.text_dim,
            0,
        );
        let bar = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: track.left,
                top: track.top - 2.0 * s,
                right: track.right,
                bottom: track.bottom + 2.0 * s,
            }),
            radiusX: 4.0 * s,
            radiusY: 4.0 * s,
        };
        self.d2d.FillRoundedRectangle(&bar, &self.track);
        let right = track.left + track.width() * fraction.clamp(0.0, 1.0);
        let filled = D2D1_ROUNDED_RECT {
            rect: to_d2d(Rect {
                left: track.left,
                top: track.top - 2.0 * s,
                right: right.max(track.left + 2.0 * s),
                bottom: track.bottom + 2.0 * s,
            }),
            radiusX: 4.0 * s,
            radiusY: 4.0 * s,
        };
        self.d2d.FillRoundedRectangle(&filled, &self.accent);
        self.d2d.FillEllipse(
            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: Vector2::new(right, mid),
                radiusX: 5.0 * s,
                radiusY: 5.0 * s,
            },
            &self.text,
        );
        self.text_box(
            value,
            Rect {
                left: layout.popup.right - 64.0 * s,
                top: mid - 20.0 * s,
                right: layout.popup.right - 16.0 * s,
                bottom: mid + 20.0 * s,
            },
            &self.comment_body_format,
            &self.text_dim,
            2,
        );
    }

    unsafe fn popup_choice(&self, rect: Rect, label: &str, active: bool, layout: &Layout) {
        let s = layout.scale;
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(rect),
            radiusX: 6.0 * s,
            radiusY: 6.0 * s,
        };
        self.d2d
            .FillRoundedRectangle(&rounded, if active { &self.accent } else { &self.chip });
        self.text_centered(
            label,
            rect,
            &self.comment_meta_format,
            if active {
                &self.accent_fg
            } else {
                &self.text_dim
            },
        );
    }

    unsafe fn line(
        &self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        width: f32,
        brush: &ID2D1SolidColorBrush,
    ) {
        unsafe {
            let _ = self.render_target.DrawLine(
                Vector2::new(x1, y1),
                Vector2::new(x2, y2),
                brush,
                width,
                None,
            );
        }
    }

    unsafe fn stroke_rect(&self, rect: Rect, width: f32, brush: &ID2D1SolidColorBrush) {
        unsafe {
            let _ = self
                .render_target
                .DrawRectangle(&to_d2d(rect), brush, width, None);
        }
    }

    /// Crosshair for the precision-panel toggle: precise seek/selection.
    unsafe fn icon_precision(&self, cx: f32, cy: f32, s: f32, on: bool) {
        let brush = if on { &self.accent } else { &self.text_dim };
        self.icon_path(
            "M 8 2.8 A 5.2 5.2 0 1 1 7.99 2.8 \
             M 8 1.0 L 8 2.6 M 8 13.4 L 8 15.0 \
             M 1.0 8 L 2.6 8 M 13.4 8 L 15.0 8",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
    }

    unsafe fn icon_speed(&self, cx: f32, cy: f32, s: f32, on: bool) {
        let brush = if on { &self.accent } else { &self.text_dim };
        // Open-bottom dial with a needle and centre pin: the standard playback
        // speed metaphor, kept to three strokes so it stays crisp at 16px.
        self.icon_path(
            "M 3.0 12.0 A 6.2 6.2 0 1 1 13.0 12.0 M 8 9.0 L 10.6 5.9",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
        self.d2d.FillEllipse(
            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: Vector2::new(cx, cy + 1.0 * s),
                radiusX: 1.25 * s,
                radiusY: 1.25 * s,
            },
            brush,
        );
    }

    unsafe fn icon_volume(&self, cx: f32, cy: f32, s: f32, muted: bool) {
        let ink = if muted { &self.text_dim } else { &self.text };
        self.icon_path(
            "M 1.75 6.2 L 4.55 6.2 L 7.75 3.2 L 7.75 12.8 L 4.55 9.8 L 1.75 9.8 Z",
            16.0,
            16.0,
            cx,
            cy,
            s,
            ink,
            1.5 * s,
            false,
        );
        if muted {
            self.icon_path(
                "M 9.95 6 L 13.35 9.4 M 13.35 6 L 9.95 9.4",
                16.0,
                16.0,
                cx,
                cy,
                s,
                ink,
                1.5 * s,
                false,
            );
        } else {
            self.icon_path(
                "M 9.75 5.9 C 10.95 6.8 10.95 9.2 9.75 10.1 M 11.95 3.6 C 14.25 5.4 14.25 10.6 11.95 12.4",
                16.0, 16.0, cx, cy, s, ink, 1.5 * s, false,
            );
        }
    }

    unsafe fn icon_loop(&self, cx: f32, cy: f32, s: f32, on: bool) {
        let brush = if on { &self.accent } else { &self.text_dim };
        // Two chasing arrows with rounded corners: a repeat/loop glyph, not a
        // refresh glyph. The arrowheads point along the cycle.
        self.icon_path(
            "M 3.2 6.4 A 2.8 2.8 0 0 1 6 3.6 L 12.2 3.6 \
             M 10.4 1.8 L 12.6 3.6 L 10.4 5.4 \
             M 12.8 9.6 A 2.8 2.8 0 0 1 10 12.4 L 3.8 12.4 \
             M 5.6 10.6 L 3.4 12.4 L 5.6 14.2",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
    }

    unsafe fn icon_interp(&self, cx: f32, cy: f32, s: f32, on: bool) {
        let brush = if on { &self.accent } else { &self.text_dim };
        self.icon_path(
            "M 2.2 5.2 L 9.2 5.2 L 9.2 12.2 L 2.2 12.2 Z M 5.6 2.4 L 13.8 2.4 L 13.8 10.6 L 5.6 10.6 Z",
            16.0, 16.0, cx, cy, s, brush, 1.5 * s, false,
        );
        self.icon_path(
            "M 7.2 7.2 L 11.1 9.2 L 7.2 11.2 Z",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.2 * s,
            false,
        );
        if on {
            self.fill(
                Rect {
                    left: cx + 8.0 * s - 11.0 * s,
                    top: cy - 8.0 * s + 7.0 * s,
                    right: cx + 8.0 * s - 7.0 * s,
                    bottom: cy - 8.0 * s + 11.0 * s,
                },
                &self.accent,
            );
        }
    }

    unsafe fn icon_enhance(&self, cx: f32, cy: f32, s: f32, on: bool) {
        let brush = if on { &self.accent } else { &self.text_dim };
        self.icon_path(
            "M 10.3 1.4 L 11.2 4.2 L 14 5.1 L 11.2 6 L 10.3 8.8 L 9.4 6 L 6.6 5.1 L 9.4 4.2 Z",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
        self.icon_path(
            "M 4.4 8.2 L 5 9.7 L 6.5 10.3 L 5 10.9 L 4.4 12.4 L 3.8 10.9 L 2.3 10.3 L 3.8 9.7 Z",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
    }

    unsafe fn icon_info(&self, cx: f32, cy: f32, s: f32, b: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 8 1.9 A 6.1 6.1 0 0 1 8 14.1 A 6.1 6.1 0 0 1 8 1.9",
            16.0,
            16.0,
            cx,
            cy,
            s,
            b,
            1.5 * s,
            false,
        );
        let top = cy - 8.0 * s;
        self.fill(
            Rect {
                left: cx - 1.1 * s,
                top: top + 4.5 * s,
                right: cx + 1.1 * s,
                bottom: top + 6.7 * s,
            },
            b,
        );
        self.fill(
            Rect {
                left: cx - 1.1 * s,
                top: top + 8.1 * s,
                right: cx + 1.1 * s,
                bottom: top + 12.3 * s,
            },
            b,
        );
    }

    unsafe fn icon_comments(&self, cx: f32, cy: f32, s: f32, b: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 2.5 0.75 L 12.5 0.75 C 13.9 0.75 15 1.85 15 3.25 L 15 7.75 C 15 9.15 13.9 10.25 12.5 10.25 L 6 10.25 L 3.2 12.6 L 3.2 10.25 L 2.5 10.25 C 1.1 10.25 0 9.15 0 7.75 L 0 3.25 C 0 1.85 1.1 0.75 2.5 0.75 Z",
            15.0, 13.0, cx, cy, s, b, 1.5 * s, false,
        );
    }

    unsafe fn icon_series(&self, cx: f32, cy: f32, s: f32, b: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 2.2 3.1 L 4.4 3.1 L 4.4 5.1 L 2.2 5.1 Z M 6.6 4.1 L 13.8 4.1 M 2.2 7 L 4.4 7 L 4.4 9 L 2.2 9 Z M 6.6 8 L 13.8 8 M 2.2 10.9 L 4.4 10.9 L 4.4 12.9 L 2.2 12.9 Z M 6.6 11.9 L 13.8 11.9",
            16.0, 16.0, cx, cy, s, b, 1.5 * s, false,
        );
    }

    unsafe fn icon_perf(&self, cx: f32, cy: f32, s: f32, b: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 1.8 13.6 L 14.2 13.6 M 4.4 13.6 L 4.4 9.2 M 8 13.6 L 8 6.2 M 11.6 13.6 L 11.6 3.2",
            16.0,
            16.0,
            cx,
            cy,
            s,
            b,
            1.5 * s,
            false,
        );
    }

    unsafe fn icon_danmaku(
        &self,
        cx: f32,
        cy: f32,
        s: f32,
        brush: &ID2D1SolidColorBrush,
        visible: bool,
    ) {
        self.icon_path(
            "M 2 4.4 L 10.6 4.4 M 5.4 8 L 14 8 M 2.4 11.6 L 9.4 11.6",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
        if !visible {
            self.icon_path(
                "M 2.6 13 L 13.4 3",
                16.0,
                16.0,
                cx,
                cy,
                s,
                &self.danger_soft,
                1.5 * s,
                false,
            );
        }
    }

    unsafe fn icon_thumb(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 7 10 L 7 20 L 4 20 C 3 20 2 19 2 18 L 2 11 C 2 10 3 9 4 9 L 7 9 M 7 10 L 11 3 C 12.2 3 13 3.8 13 5 L 13 9 L 18.2 9 C 19.4 9 20.2 10 20 11.2 L 18.7 17.4 C 18.5 18.7 17.4 19.6 16.1 19.6 L 7 19.6",
            24.0,
            24.0,
            cx,
            cy,
            s,
            brush,
            1.7 * s,
            false,
        );
    }

    /// `hand.thumbsup.fill`: the same silhouette, filled for the liked state.
    unsafe fn icon_thumb_filled(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 7.2 10.2 L 7.2 20.8 L 4.4 20.8 C 3.1 20.8 2 19.7 2 18.4 L 2 12.6 C 2 11.3 3.1 10.2 4.4 10.2 Z M 8.4 10.4 L 11.7 3.5 C 12.3 2.2 13.5 1.7 14.6 2.2 C 15.7 2.7 16.3 4 16.1 5.3 L 15.5 8.5 L 19.2 8.5 C 21 8.5 22.3 10.1 21.9 11.9 L 20.6 18.7 C 20.3 20.1 19.1 21 17.7 21 L 8.4 21 Z",
            24.0,
            24.0,
            cx,
            cy,
            s,
            brush,
            1.0 * s,
            true,
        );
    }

    /// Stacked coin badge: grey coin at 0, one gold coin at 1, two offset
    /// coins at 2. The 0→1 transition flips from the bottom; 1→2 springs the
    /// second coin out from behind.
    unsafe fn icon_coin_action(
        &self,
        cx: f32,
        cy: f32,
        s: f32,
        coins: i64,
        anim: f32,
        on: bool,
    ) {
        let coin_side = 24.0;
        let clip = to_d2d(Rect {
            left: cx - 13.0 * s,
            top: cy - 13.0 * s,
            right: cx + 13.0 * s,
            bottom: cy + 13.0 * s,
        });
        self.d2d
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        let coins = coins.clamp(0, 2);
        let animating = on && anim > 0.0 && anim < 1.0;
        if coins <= 1 {
            let scale = s * 0.9;
            let mut flip = 1.0f32;
            let ink = if coins == 0 {
                if animating {
                    // 0→1: gold replaces grey halfway through the flip.
                    flip = (1.0 - 2.0 * anim).abs().max(0.04);
                    if anim >= 0.5 {
                        &self.info_coin_on
                    } else {
                        &self.sidebar_text_dim
                    }
                } else {
                    &self.sidebar_text_dim
                }
            } else {
                &self.info_coin_on
            };
            if flip != 1.0 {
                let transform = Matrix3x2 {
                    M11: 1.0,
                    M12: 0.0,
                    M21: 0.0,
                    M22: flip,
                    M31: 0.0,
                    M32: cy * (1.0 - flip),
                };
                self.render_target.SetTransform(&transform);
            }
            self.draw_coin_geometry(cx, cy, scale, ink, coin_side);
            if flip != 1.0 {
                self.render_target.SetTransform(&Matrix3x2::identity());
            }
        } else {
            let ease = if animating {
                1.0 - (1.0 - anim).powi(3)
            } else {
                1.0
            };
            let back_scale = s * 0.75 * (0.68 + 0.32 * ease);
            let front_scale = s * (0.9 - 0.15 * ease);
            let back_dx = -3.5 * s * ease;
            let back_dy = -3.5 * s * ease;
            let front_dx = 2.5 * s * ease;
            let front_dy = 2.5 * s * ease;
            let _ = self.info_coin.SetOpacity(if animating { ease } else { 1.0 });
            self.draw_coin_geometry(
                cx + back_dx,
                cy + back_dy,
                back_scale,
                &self.info_coin,
                coin_side,
            );
            let _ = self.info_coin.SetOpacity(1.0);
            self.draw_coin_geometry(
                cx + front_dx,
                cy + front_dy,
                front_scale,
                &self.info_coin_on,
                coin_side,
            );
        }
        self.d2d.PopAxisAlignedClip();
    }

    unsafe fn draw_coin_geometry(
        &self,
        cx: f32,
        cy: f32,
        scale: f32,
        brush: &ID2D1SolidColorBrush,
        coin_side: f32,
    ) {
        self.icon_path(
            "M 12 2.6 A 9.4 9.4 0 1 0 12 21.4 A 9.4 9.4 0 1 0 12 2.6",
            coin_side,
            coin_side,
            cx,
            cy,
            scale,
            brush,
            0.0,
            true,
        );
        // Clean flat "B" badge: a vertical stem with two rounded bowls, no
        // Bitcoin tick marks or protruding top/bottom bars. The silhouette is
        // painted in the panel colour so it reads as a cut-out; the two
        // counters are painted back in with the coin colour.
        self.icon_path(
            "M 8.0 6.1 L 13.0 6.1 C 15.6 6.1 17.1 7.3 17.1 9.2 C 17.1 10.4 16.3 11.3 15.1 11.8 C 16.7 12.2 17.5 13.3 17.5 14.7 C 17.5 16.9 15.9 18.1 13.0 18.1 L 8.0 18.1 Z",
            coin_side,
            coin_side,
            cx,
            cy,
            scale,
            &self.sidebar_panel_bg,
            0.0,
            true,
        );
        for hole in [
            "M 10.3 8.1 L 12.5 8.1 C 13.8 8.1 14.5 8.6 14.5 9.4 C 14.5 10.2 13.8 10.7 12.5 10.7 L 10.3 10.7 Z",
            "M 10.3 12.7 L 12.8 12.7 C 14.3 12.7 15.0 13.3 15.0 14.3 C 15.0 15.3 14.3 15.8 12.8 15.8 L 10.3 15.8 Z",
        ] {
            self.icon_path(hole, coin_side, coin_side, cx, cy, scale, brush, 0.0, true);
        }
    }

    unsafe fn icon_star_fill(
        &self,
        cx: f32,
        cy: f32,
        s: f32,
        brush: &ID2D1SolidColorBrush,
        filled: bool,
    ) {
        self.icon_path(
            "M 12 3 L 14.6 8.8 L 21 9.6 L 16.3 14 L 17.6 20.3 L 12 17.2 L 6.4 20.3 L 7.7 14 L 3 9.6 L 9.4 8.8 Z",
            24.0,
            24.0,
            cx,
            cy,
            s,
            brush,
            1.7 * s,
            filled,
        );
    }

    /// `square.and.arrow.up`: an open-top tray with an upward arrow.
    unsafe fn icon_share(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 12 15 L 12 3 M 7.6 7.4 L 12 3 L 16.4 7.4 M 5 11 L 5 19 C 5 20.1 5.9 21 7 21 L 17 21 C 18.1 21 19 20.1 19 19 L 19 11",
            24.0,
            24.0,
            cx,
            cy,
            s,
            brush,
            1.7 * s,
            false,
        );
    }

    unsafe fn icon_gear(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 8 3.4 A 4.6 4.6 0 0 1 8 12.6 A 4.6 4.6 0 0 1 8 3.4",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
        self.icon_path("M 13.2 8 L 14.8 8 M 11.68 11.68 L 12.81 12.81 M 8 13.2 L 8 14.8 M 4.32 11.68 L 3.19 12.81 M 2.8 8 L 1.2 8 M 4.32 4.32 L 3.19 3.19 M 8 2.8 L 8 1.2 M 11.68 4.32 L 12.81 3.19", 16.0, 16.0, cx, cy, s, brush, 1.5 * s, false);
        self.icon_path(
            "M 8 6.5 A 1.5 1.5 0 0 1 8 9.5 A 1.5 1.5 0 0 1 8 6.5",
            16.0,
            16.0,
            cx,
            cy,
            s,
            brush,
            1.5 * s,
            false,
        );
    }

    unsafe fn icon_pine(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.icon_path(
            "M 8 1.8 L 12.2 7.6 L 10.1 7.6 L 13.8 12 L 11.3 12 L 14.8 16.4 L 9 16.4 L 9 19 L 7 19 L 7 16.4 L 1.2 16.4 L 4.7 12 L 2.2 12 L 5.9 7.6 L 3.8 7.6 Z",
            16.0,
            20.0,
            cx,
            cy,
            s,
            brush,
            1.35 * s,
            false,
        );
    }

    unsafe fn icon_aspect(&self, cx: f32, cy: f32, s: f32) {
        let b = &self.text_dim;
        let len = 5.0 * s;
        for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let x = cx + sx * 9.0 * s;
            let y = cy + sy * 7.0 * s;
            self.line(x, y, x - sx * len, y, 1.3 * s, b);
            self.line(x, y, x, y - sy * len, 1.3 * s, b);
        }
    }

    unsafe fn icon_camera(&self, cx: f32, cy: f32, s: f32) {
        let b = &self.text_dim;
        self.stroke_rect(
            Rect {
                left: cx - 9.0 * s,
                top: cy - 5.0 * s,
                right: cx + 9.0 * s,
                bottom: cy + 6.0 * s,
            },
            1.3 * s,
            b,
        );
        self.fill(
            Rect {
                left: cx - 4.0 * s,
                top: cy - 8.0 * s,
                right: cx + 4.0 * s,
                bottom: cy - 5.0 * s,
            },
            b,
        );
        unsafe {
            let _ = self.render_target.DrawEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: Vector2::new(cx, cy + 1.0 * s),
                    radiusX: 4.0 * s,
                    radiusY: 4.0 * s,
                },
                b,
                1.3 * s,
                None,
            );
        }
    }

    unsafe fn icon_mini(&self, cx: f32, cy: f32, s: f32) {
        let b = &self.text_dim;
        self.stroke_rect(
            Rect {
                left: cx - 9.0 * s,
                top: cy - 7.0 * s,
                right: cx + 9.0 * s,
                bottom: cy + 7.0 * s,
            },
            1.2 * s,
            b,
        );
        self.fill(
            Rect {
                left: cx + 1.0 * s,
                top: cy + 1.0 * s,
                right: cx + 9.0 * s,
                bottom: cy + 7.0 * s,
            },
            &self.chrome_soft,
        );
    }

    unsafe fn icon_fullscreen(&self, cx: f32, cy: f32, s: f32) {
        let b = &self.text_dim;
        let len = 5.0 * s;
        for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let x = cx + sx * 9.0 * s;
            let y = cy + sy * 7.0 * s;
            self.line(x, y, x - sx * len, y, 1.3 * s, b);
            self.line(x, y, x, y - sy * len, 1.3 * s, b);
        }
    }

    unsafe fn icon_playlist(&self, cx: f32, cy: f32, s: f32) {
        let b = &self.text_dim;
        for row in 0..3 {
            self.line(
                cx - 9.0 * s,
                cy - 5.0 * s + row as f32 * 5.0 * s,
                cx + 5.0 * s,
                cy - 5.0 * s + row as f32 * 5.0 * s,
                1.2 * s,
                b,
            );
        }
        self.fill(
            Rect {
                left: cx + 5.0 * s,
                top: cy - 1.0 * s,
                right: cx + 10.0 * s,
                bottom: cy + 7.0 * s,
            },
            b,
        );
    }

    unsafe fn icon_sidebar(&self, cx: f32, cy: f32, s: f32, brush: &ID2D1SolidColorBrush) {
        self.stroke_rect(
            Rect {
                left: cx - 9.0 * s,
                top: cy - 7.0 * s,
                right: cx + 9.0 * s,
                bottom: cy + 7.0 * s,
            },
            1.2 * s,
            brush,
        );
        self.line(
            cx + 2.0 * s,
            cy - 7.0 * s,
            cx + 2.0 * s,
            cy + 7.0 * s,
            1.2 * s,
            brush,
        );
    }

    fn text_wrapped(
        &self,
        text: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        if !self.text_ok {
            return;
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                unsafe {
                    gdi.draw(
                        &self.render_target,
                        text,
                        *style,
                        x,
                        y,
                        width,
                        height,
                        0,
                        false,
                        true,
                        brush_rgba(brush),
                    );
                }
                return;
            }
        }
        if let Some(layout) = make_layout(&self.dwrite, format, text, width, height) {
            let y = snap_layout_y(&layout, y);
            unsafe {
                self.d2d.DrawTextLayout(
                    Vector2::new(x.round(), y),
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
            }
        }
    }

    unsafe fn draw_image(&mut self, data: &ImageData, dest: Rect) -> bool {
        let Some(bitmap) = self.bitmap_for(data) else {
            return false;
        };
        unsafe {
            let rect = to_d2d(dest);
            let _ = self.render_target.DrawBitmap(
                &bitmap,
                Some(&rect),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        true
    }

    /// A copy glyph: two offset outlined cards, drawn with the same hairline
    /// weight as the other quiet icons.
    unsafe fn draw_copy_icon(
        &self,
        rect: Rect,
        s: f32,
        brush: &ID2D1SolidColorBrush,
    ) {
        let w = 7.0 * s;
        let h = 8.5 * s;
        let centre_x = (rect.left + rect.right) * 0.5;
        let centre_y = (rect.top + rect.bottom) * 0.5;
        let back = Rect {
            left: centre_x - w * 0.10 + w * 0.32,
            top: centre_y - h * 0.58,
            right: centre_x - w * 0.10 + w * 1.32,
            bottom: centre_y - h * 0.58 + h,
        };
        let front = Rect {
            left: centre_x - w * 0.58,
            top: centre_y - h * 0.22,
            right: centre_x - w * 0.58 + w,
            bottom: centre_y - h * 0.22 + h,
        };
        for shape in [back, front] {
            let rounded = D2D1_ROUNDED_RECT {
                rect: to_d2d(shape),
                radiusX: 1.7 * s,
                radiusY: 1.7 * s,
            };
            self.d2d
                .DrawRoundedRectangle(&rounded, brush, 1.1 * s, None);
        }
    }

    /// Cover image clipped to a rounded rectangle. Falls back to a plain
    /// draw if the driver rejects the layer, so the cover never disappears.
    unsafe fn draw_image_rounded(&mut self, data: &ImageData, dest: Rect, radius: f32) -> bool {
        let Some(bitmap) = self.bitmap_for(data) else {
            return false;
        };
        // Fill the banner without distorting the thumbnail: crop the source
        // to the same aspect as the destination before the rounded mask.
        let source = cover_source_rect(data, dest);
        let source_rect = D2D_RECT_F {
            left: source.left,
            top: source.top,
            right: source.right,
            bottom: source.bottom,
        };
        let rounded = D2D1_ROUNDED_RECT {
            rect: to_d2d(dest),
            radiusX: radius,
            radiusY: radius,
        };
        let geometry = match unsafe { self._d2d_factory.CreateRoundedRectangleGeometry(&rounded) } {
            Ok(geometry) => geometry,
            Err(_) => return self.draw_image(data, dest),
        };
        let mask: windows::Win32::Graphics::Direct2D::ID2D1Geometry =
            match geometry.cast() {
                Ok(mask) => mask,
                Err(_) => return self.draw_image(data, dest),
            };
        let layer = match unsafe { self.d2d.CreateLayer(None) } {
            Ok(layer) => layer,
            Err(_) => return self.draw_image(data, dest),
        };
        let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
            contentBounds: to_d2d(dest),
            geometricMask: ManuallyDrop::new(Some(mask)),
            maskAntialiasMode:
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: ManuallyDrop::new(None),
            layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
        };
        unsafe { self.d2d.PushLayer(&params, &layer) };
        let rect = to_d2d(dest);
        let _ = self.render_target.DrawBitmap(
            &bitmap,
            Some(&rect),
            1.0,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            Some(&source_rect),
        );
        unsafe { self.d2d.PopLayer() };
        true
    }


    /// Draw an avatar clipped to its circle. D2D's geometric-mask layer is the
    /// only cheap path here; if the driver rejects the layer the image is drawn
    /// inset inside the already-painted circle instead of overflowing it.
    unsafe fn draw_image_circular(&mut self, data: &ImageData, dest: Rect) -> bool {
        let Some(bitmap) = self.bitmap_for(data) else {
            return false;
        };
        let center = Vector2::new(
            (dest.left + dest.right) * 0.5,
            (dest.top + dest.bottom) * 0.5,
        );
        let ellipse = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
            point: center,
            radiusX: dest.width() * 0.5,
            radiusY: dest.height() * 0.5,
        };
        let geometry = match unsafe { self._d2d_factory.CreateEllipseGeometry(&ellipse) } {
            Ok(geometry) => geometry,
            Err(_) => return self.draw_image_contained(&bitmap, dest, 3.0 * self.layout.scale),
        };
        let mask: windows::Win32::Graphics::Direct2D::ID2D1Geometry = match geometry.cast() {
            Ok(mask) => mask,
            Err(_) => return self.draw_image_contained(&bitmap, dest, 3.0 * self.layout.scale),
        };
        let layer = match unsafe { self.d2d.CreateLayer(None) } {
            Ok(layer) => layer,
            Err(_) => return self.draw_image_contained(&bitmap, dest, 3.0 * self.layout.scale),
        };
        let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
            contentBounds: to_d2d(dest),
            geometricMask: ManuallyDrop::new(Some(mask)),
            maskAntialiasMode:
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: ManuallyDrop::new(None),
            layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
        };
        unsafe { self.d2d.PushLayer(&params, &layer) };
        unsafe {
            let rect = to_d2d(dest);
            let _ = self.render_target.DrawBitmap(
                &bitmap,
                Some(&rect),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
            self.d2d.PopLayer();
        }
        true
    }

    unsafe fn draw_image_contained(&self, bitmap: &ID2D1Bitmap1, dest: Rect, inset: f32) -> bool {
        let contained = Rect {
            left: dest.left + inset,
            top: dest.top + inset,
            right: dest.right - inset,
            bottom: dest.bottom - inset,
        };
        unsafe {
            let rect = to_d2d(contained);
            let _ = self.render_target.DrawBitmap(
                bitmap,
                Some(&rect),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        true
    }

    /// Like [`Self::draw_image_contained`] but fits the bitmap inside the
    /// destination without changing its aspect ratio. Comment pictures use a
    /// square cell and letterbox wide/tall images instead of stretching them.
    unsafe fn draw_image_fit(&self, bitmap: &ID2D1Bitmap1, dest: Rect, inset: f32) -> bool {
        let size = unsafe { bitmap.GetSize() };
        if size.width <= 0.0 || size.height <= 0.0 {
            return false;
        }
        let avail_w = (dest.width() - inset * 2.0).max(1.0);
        let avail_h = (dest.height() - inset * 2.0).max(1.0);
        let scale = (avail_w / size.width)
            .min(avail_h / size.height)
            .max(0.0001);
        let width = size.width * scale;
        let height = size.height * scale;
        let left = dest.left + (dest.width() - width) * 0.5;
        let top = dest.top + (dest.height() - height) * 0.5;
        let rect = to_d2d(Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        });
        unsafe {
            let _ = self.render_target.DrawBitmap(
                bitmap,
                Some(&rect),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        true
    }

    unsafe fn bitmap_for(&mut self, data: &ImageData) -> Option<ID2D1Bitmap1> {
        if let Some(bitmap) = self.bitmaps.get(&data.id) {
            return Some(bitmap.clone());
        }
        if data.width == 0 || data.height == 0 {
            return None;
        }
        let mut bgra = Vec::with_capacity(data.rgba.len());
        for pixel in data.rgba.chunks_exact(4) {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bitmap = unsafe {
            self.d2d
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: data.width,
                        height: data.height,
                    },
                    Some(bgra.as_ptr() as *const _),
                    data.width * 4,
                    &properties as *const _,
                )
                .ok()?
        };
        if self.bitmaps.len() > 64 {
            self.bitmaps.clear();
        }
        self.bitmaps.insert(data.id, bitmap.clone());
        Some(bitmap)
    }

    /// Emote PNGs have straight alpha; D2D wants premultiplied BGRA so the
    /// transparent corners do not turn into a black square.
    unsafe fn alpha_bitmap_for(&mut self, data: &ImageData) -> Option<ID2D1Bitmap1> {
        if let Some(bitmap) = self.alpha_bitmaps.get(&data.id) {
            return Some(bitmap.clone());
        }
        if data.width == 0 || data.height == 0 {
            return None;
        }
        let mut bgra = Vec::with_capacity(data.rgba.len());
        for pixel in data.rgba.chunks_exact(4) {
            let alpha = pixel[3] as u16;
            bgra.push(((pixel[2] as u16 * alpha / 255) as u8));
            bgra.push(((pixel[1] as u16 * alpha / 255) as u8));
            bgra.push(((pixel[0] as u16 * alpha / 255) as u8));
            bgra.push(pixel[3]);
        }
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bitmap = unsafe {
            self.d2d
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: data.width,
                        height: data.height,
                    },
                    Some(bgra.as_ptr() as *const _),
                    data.width * 4,
                    &properties as *const _,
                )
                .ok()?
        };
        if self.alpha_bitmaps.len() > 96 {
            self.alpha_bitmaps.clear();
        }
        self.alpha_bitmaps.insert(data.id, bitmap.clone());
        Some(bitmap)
    }

    unsafe fn media_bitmap_for(
        &mut self,
        data: &MediaImageData,
        frame: usize,
    ) -> Option<ID2D1Bitmap1> {
        if data.width == 0 || data.height == 0 || data.frames.is_empty() {
            return None;
        }
        let frame = frame.min(data.frames.len() - 1);
        let key = (data.id, frame);
        if let Some(bitmap) = self.media_bitmaps.get(&key) {
            return Some(bitmap.clone());
        }
        let rgba = &data.frames[frame].rgba;
        let mut bgra = Vec::with_capacity(rgba.len());
        for pixel in rgba.chunks_exact(4) {
            let alpha = pixel[3] as u16;
            bgra.push(((pixel[2] as u16 * alpha / 255) as u8));
            bgra.push(((pixel[1] as u16 * alpha / 255) as u8));
            bgra.push(((pixel[0] as u16 * alpha / 255) as u8));
            bgra.push(pixel[3]);
        }
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bitmap = unsafe {
            self.d2d
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: data.width,
                        height: data.height,
                    },
                    Some(bgra.as_ptr() as *const _),
                    data.width * 4,
                    &properties as *const _,
                )
                .ok()?
        };
        if self.media_bitmaps.len() > 128 {
            self.media_bitmaps.clear();
        }
        self.media_bitmaps.insert(key, bitmap.clone());
        Some(bitmap)
    }

    fn media_frame_at(data: &MediaImageData, elapsed_ms: u128) -> usize {
        if data.frames.len() <= 1 {
            return 0;
        }
        let total: u128 = data
            .frames
            .iter()
            .map(|frame| frame.delay_ms.max(20) as u128)
            .sum();
        if total == 0 {
            return 0;
        }
        let mut at = elapsed_ms % total;
        for (index, frame) in data.frames.iter().enumerate() {
            let delay = frame.delay_ms.max(20) as u128;
            if at < delay {
                return index;
            }
            at -= delay;
        }
        0
    }

    unsafe fn icon_path(
        &self,
        commands: &str,
        view_w: f32,
        view_h: f32,
        cx: f32,
        cy: f32,
        s: f32,
        brush: &ID2D1SolidColorBrush,
        stroke: f32,
        filled: bool,
    ) {
        let dest = Rect {
            left: cx - view_w * 0.5 * s,
            top: cy - view_h * 0.5 * s,
            right: cx + view_w * 0.5 * s,
            bottom: cy + view_h * 0.5 * s,
        };
        let Some(geometry) = (unsafe { self.build_icon_geometry(commands, view_w, view_h, dest) })
        else {
            return;
        };
        let Ok(geometry) = geometry.cast::<ID2D1Geometry>() else {
            return;
        };
        let Ok(brush_any) = brush.cast::<ID2D1Brush>() else {
            return;
        };
        unsafe {
            if filled {
                let _ = self
                    .render_target
                    .FillGeometry(&geometry, &brush_any, None::<&ID2D1Brush>);
            } else {
                let _ = self.render_target.DrawGeometry(
                    &geometry,
                    &brush_any,
                    stroke,
                    Some(&self.icon_stroke),
                );
            }
        }
    }

    unsafe fn build_icon_geometry(
        &self,
        commands: &str,
        view_w: f32,
        view_h: f32,
        dest: Rect,
    ) -> Option<ID2D1PathGeometry1> {
        #[derive(Clone, Copy)]
        enum Token {
            Cmd(char),
            Num(f32),
        }
        let mut tokens = Vec::new();
        let mut chars = commands.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_alphabetic() {
                tokens.push(Token::Cmd(ch));
                chars.next();
            } else if ch == ',' || ch.is_whitespace() {
                chars.next();
            } else {
                let mut number = String::new();
                while let Some(&next) = chars.peek() {
                    if next == ',' || next.is_whitespace() || next.is_ascii_alphabetic() {
                        break;
                    }
                    number.push(next);
                    chars.next();
                }
                if let Ok(value) = number.parse::<f32>() {
                    tokens.push(Token::Num(value));
                }
            }
        }
        let geometry = unsafe { self._d2d_factory.CreatePathGeometry().ok()? };
        let sink = unsafe { geometry.Open().ok()? };
        let map = |x: f32, y: f32| {
            Vector2::new(
                dest.left + x / view_w * dest.width(),
                dest.top + y / view_h * dest.height(),
            )
        };
        let mut index = 0usize;
        let mut command = ' ';
        let mut current = Vector2::new(0.0, 0.0);
        let mut start = current;
        let mut figure_open = false;
        while index < tokens.len() {
            if let Token::Cmd(next) = tokens[index] {
                command = next;
                index += 1;
                if command == 'Z' {
                    if figure_open {
                        unsafe { sink.EndFigure(D2D1_FIGURE_END_CLOSED) };
                        figure_open = false;
                    }
                    current = start;
                }
                continue;
            }
            let args = match command {
                'M' | 'L' => 2,
                'C' => 6,
                'A' => 7,
                _ => break,
            };
            if index + args > tokens.len() {
                break;
            }
            let mut nums = [0.0f32; 7];
            for slot in nums.iter_mut().take(args) {
                match tokens[index] {
                    Token::Num(value) => *slot = value,
                    Token::Cmd(_) => break,
                }
                index += 1;
            }
            match command {
                'M' => {
                    if figure_open {
                        unsafe { sink.EndFigure(D2D1_FIGURE_END_OPEN) };
                    }
                    current = map(nums[0], nums[1]);
                    start = current;
                    unsafe { sink.BeginFigure(current, D2D1_FIGURE_BEGIN_FILLED) };
                    figure_open = true;
                    command = 'L';
                }
                'L' => {
                    if !figure_open {
                        unsafe { sink.BeginFigure(current, D2D1_FIGURE_BEGIN_FILLED) };
                        figure_open = true;
                    }
                    let point = map(nums[0], nums[1]);
                    unsafe { sink.AddLine(point) };
                    current = point;
                }
                'C' => {
                    if !figure_open {
                        unsafe { sink.BeginFigure(current, D2D1_FIGURE_BEGIN_FILLED) };
                        figure_open = true;
                    }
                    let segment = D2D1_BEZIER_SEGMENT {
                        point1: map(nums[0], nums[1]),
                        point2: map(nums[2], nums[3]),
                        point3: map(nums[4], nums[5]),
                    };
                    unsafe { sink.AddBezier(&segment) };
                    current = segment.point3;
                }
                'A' => {
                    if !figure_open {
                        unsafe { sink.BeginFigure(current, D2D1_FIGURE_BEGIN_FILLED) };
                        figure_open = true;
                    }
                    let point = map(nums[5], nums[6]);
                    let segment = D2D1_ARC_SEGMENT {
                        point,
                        size: D2D_SIZE_F {
                            width: (nums[0] / view_w * dest.width()).abs(),
                            height: (nums[1] / view_h * dest.height()).abs(),
                        },
                        rotationAngle: nums[2],
                        sweepDirection: if nums[4] != 0.0 {
                            D2D1_SWEEP_DIRECTION_CLOCKWISE
                        } else {
                            D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                        },
                        arcSize: if nums[3] != 0.0 {
                            D2D1_ARC_SIZE_LARGE
                        } else {
                            D2D1_ARC_SIZE_SMALL
                        },
                    };
                    unsafe { sink.AddArc(&segment) };
                    current = point;
                }
                _ => break,
            }
        }
        if figure_open {
            unsafe { sink.EndFigure(D2D1_FIGURE_END_OPEN) };
        }
        unsafe { sink.Close().ok()? };
        Some(geometry)
    }

    fn fill(&self, rect: Rect, brush: &ID2D1SolidColorBrush) {
        unsafe {
            self.render_target.FillRectangle(&to_d2d(rect), brush);
        }
    }

    fn fill_brush(&self, rect: Rect, brush: &ID2D1Brush) {
        unsafe {
            self.render_target.FillRectangle(&to_d2d(rect), brush);
        }
    }

    /// Paint the opaque plate outside the picture. The overlay sits above the
    /// video, so only the letterbox / pillarbox axis is filled; the picture
    /// itself stays edge-to-edge and gets no outline.
    unsafe fn fill_stage_plate(
        &self,
        layout: &Layout,
        video: Rect,
        radius: f32,
        brush: &ID2D1SolidColorBrush,
        light: bool,
    ) {
        let stage_w = layout.stage.right;
        let height = layout.height;
        // The letterbox / pillarbox bands use the same home wallpaper as the
        // lane, so the picture sits directly in one continuous paper surface.
        if video.top > 0.0 {
            self.draw_home_backdrop(
                Rect {
                    left: 0.0,
                    top: 0.0,
                    right: stage_w,
                    bottom: video.top.min(height),
                },
                layout.stage,
                light,
            );
        }
        if video.bottom < height {
            self.draw_home_backdrop(
                Rect {
                    left: 0.0,
                    top: video.bottom.max(0.0),
                    right: stage_w,
                    bottom: height,
                },
                layout.stage,
                light,
            );
        }
        if video.left > 0.0 {
            self.draw_home_backdrop(
                Rect {
                    left: 0.0,
                    top: video.top.max(0.0),
                    right: video.left.min(stage_w),
                    bottom: video.bottom.min(height),
                },
                layout.stage,
                light,
            );
        }
        if video.right < stage_w {
            self.draw_home_backdrop(
                Rect {
                    left: video.right.max(0.0),
                    top: video.top.max(0.0),
                    right: stage_w,
                    bottom: video.bottom.min(height),
                },
                layout.stage,
                light,
            );
        }

        let r = radius
            .min(video.width() * 0.5)
            .min(video.height() * 0.5)
            .max(0.0);
        if r > 0.5 {
            self.fill_video_corner(0, video, r, brush);
            self.fill_video_corner(1, video, r, brush);
            self.fill_video_corner(2, video, r, brush);
            self.fill_video_corner(3, video, r, brush);
        }
    }

    /// Cover one corner square outside the rounded picture with the plate
    /// colour. The four masks are what make the video itself look rounded.
    fn fill_video_corner(&self, corner: u8, v: Rect, r: f32, brush: &ID2D1SolidColorBrush) {
        let (outer, start, end, sweep) = match corner {
            0 => (
                Vector2::new(v.left, v.top),
                Vector2::new(v.left + r, v.top),
                Vector2::new(v.left, v.top + r),
                D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
            ),
            1 => (
                Vector2::new(v.right, v.top),
                Vector2::new(v.right - r, v.top),
                Vector2::new(v.right, v.top + r),
                D2D1_SWEEP_DIRECTION_CLOCKWISE,
            ),
            2 => (
                Vector2::new(v.right, v.bottom),
                Vector2::new(v.right, v.bottom - r),
                Vector2::new(v.right - r, v.bottom),
                D2D1_SWEEP_DIRECTION_CLOCKWISE,
            ),
            _ => (
                Vector2::new(v.left, v.bottom),
                Vector2::new(v.left + r, v.bottom),
                Vector2::new(v.left, v.bottom - r),
                D2D1_SWEEP_DIRECTION_CLOCKWISE,
            ),
        };
        unsafe {
            let geometry: ID2D1PathGeometry1 = match self._d2d_factory.CreatePathGeometry() {
                Ok(geometry) => geometry,
                Err(_) => return,
            };
            let sink = match geometry.Open() {
                Ok(sink) => sink,
                Err(_) => return,
            };
            sink.BeginFigure(outer, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(start);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: end,
                size: D2D_SIZE_F {
                    width: r,
                    height: r,
                },
                rotationAngle: 0.0,
                sweepDirection: sweep,
                arcSize: D2D1_ARC_SIZE_SMALL,
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            self.d2d.FillGeometry(&geometry, brush, None);
        }
    }

    /// Width of one line in the given face, using the same DirectWrite
    /// metrics that `text_right` uses. The GDI rasteriser follows those metrics
    /// closely enough for the precision header's sequential spacing.
    fn text_width(&self, text: &str, format: &IDWriteTextFormat) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        if let Some(layout) = make_layout(&self.dwrite, format, text, 4096.0, 64.0) {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            unsafe {
                if layout.GetMetrics(&mut metrics).is_ok() {
                    return metrics.width;
                }
            }
        }
        text.chars().count() as f32 * 8.0
    }

    /// Draw one line with its baseline exactly on `baseline`, so the mixed
    /// sizes in the precision header share one optical bottom edge.
    fn text_on_baseline(
        &self,
        text: &str,
        x: f32,
        baseline: f32,
        max_width: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        let offset = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
            .map(|style| style.baseline)
            .unwrap_or(12.0);
        self.text(text, x, baseline - offset, max_width, format, brush);
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        max_width: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        if !self.text_ok {
            return;
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                unsafe {
                    gdi.draw(
                        &self.render_target,
                        text,
                        *style,
                        x,
                        y,
                        max_width,
                        42.0,
                        0,
                        false,
                        false,
                        brush_rgba(brush),
                    );
                }
                return;
            }
        }
        if let Some(layout) = make_layout(&self.dwrite, format, text, max_width, 42.0) {
            let y = snap_layout_y(&layout, y);
            unsafe {
                self.d2d.DrawTextLayout(
                    Vector2::new(x.round(), y),
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
            }
        }
    }

    /// Single-line text centred inside a box with explicit horizontal
    /// alignment (0 left, 1 centre, 2 right). It uses the same line metrics as
    /// `text_centered`, so row labels and their chips share one baseline.
    fn text_box(
        &self,
        text: &str,
        rect: Rect,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
        align: u8,
    ) {
        if !self.text_ok {
            return;
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                let offset = ((rect.height() - style.line_height) * 0.5).max(0.0);
                unsafe {
                    gdi.draw(
                        &self.render_target,
                        text,
                        *style,
                        rect.left,
                        rect.top + offset,
                        rect.width().max(20.0),
                        rect.height().max(16.0),
                        align,
                        false,
                        false,
                        brush_rgba(brush),
                    );
                }
                return;
            }
        }
        let line_height = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
            .map(|style| style.line_height)
            .unwrap_or(16.0);
        let y = rect.top + ((rect.height() - line_height).max(0.0)) * 0.5;
        if align == 2 {
            self.text_right(text, rect.right, y, rect.width(), format, brush);
        } else {
            self.text(text, rect.left, y, rect.width(), format, brush);
        }
    }

    fn text_centered(
        &self,
        text: &str,
        rect: Rect,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        if !self.text_ok {
            return;
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                let offset = ((rect.height() - style.line_height) * 0.5).max(0.0);
                unsafe {
                    gdi.draw(
                        &self.render_target,
                        text,
                        *style,
                        rect.left,
                        rect.top + offset,
                        rect.width().max(20.0),
                        rect.height().max(16.0),
                        1,
                        false,
                        false,
                        brush_rgba(brush),
                    );
                }
                return;
            }
        }
        if let Some(layout) = make_layout(
            &self.dwrite,
            format,
            text,
            rect.width().max(20.0),
            rect.height().max(16.0),
        ) {
            let line_height = self
                .styles
                .get(&(windows::core::Interface::as_raw(format) as usize))
                .map(|style| style.line_height)
                .unwrap_or(16.0);
            let y = snap_layout_y(
                &layout,
                rect.top + ((rect.height() - line_height).max(0.0)) * 0.5,
            );
            unsafe {
                self.d2d.DrawTextLayout(
                    Vector2::new(rect.left.round(), y),
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
            }
        }
    }

    fn text_right(
        &self,
        text: &str,
        right: f32,
        y: f32,
        max_width: f32,
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        if !self.text_ok {
            return;
        }
        if let Some(style) = self
            .styles
            .get(&(windows::core::Interface::as_raw(format) as usize))
        {
            if let Some(gdi) = self.gdi.borrow_mut().as_mut() {
                unsafe {
                    gdi.draw(
                        &self.render_target,
                        text,
                        *style,
                        right - max_width,
                        y,
                        max_width,
                        30.0,
                        2,
                        false,
                        false,
                        brush_rgba(brush),
                    );
                }
                return;
            }
        }
        if let Some(layout) = make_layout(&self.dwrite, format, text, max_width, 30.0) {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            let width = unsafe {
                layout
                    .GetMetrics(&mut metrics)
                    .map(|_| metrics.width)
                    .unwrap_or(max_width)
            };
            let y = snap_layout_y(&layout, y);
            unsafe {
                self.d2d.DrawTextLayout(
                    Vector2::new((right - width).round(), y),
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
            }
        }
    }
}

/// DirectWrite exposes the bundled files as one family
/// (`Alibaba PuHuiTi 3.0`) with 55 R / 65 M / 75 SB / 85 B faces, so it
/// always asks for that family and lets the requested weight select the face.
pub(crate) fn player_font_family() -> PCWSTR {
    if player_font_loaded() {
        w!("Alibaba PuHuiTi 3.0")
    } else {
        w!("Microsoft YaHei UI")
    }
}

/// GDI exposes the bundled weights as separate families. The official 85 Bold
/// file carries the legacy family name `55 Regular` (its style is Bold), so the
/// bold slot asks for that family and the 700 weight selects the real Bold face.
pub(crate) fn player_font_family_gdi(weight: u16) -> PCWSTR {
    if player_font_loaded() {
        if weight >= 700 {
            w!("Alibaba PuHuiTi 3.0 55 Regular")
        } else if weight >= 600 {
            w!("Alibaba PuHuiTi 3.0 75 SemiBold")
        } else if weight >= 500 {
            w!("Alibaba PuHuiTi 3.0 65 Medium")
        } else {
            w!("Alibaba PuHuiTi 3.0 55 Regular")
        }
    } else {
        w!("Microsoft YaHei UI")
    }
}

/// Danmaku uses the same family as the rest of the player, so comments and
/// controls share one voice. Kept separate from `player_font_family` so a
/// future design can give danmaku its own face without touching the UI.
pub(crate) fn danmaku_font_family() -> PCWSTR {
    if player_font_loaded() {
        w!("Alibaba PuHuiTi 3.0")
    } else {
        w!("Microsoft YaHei UI")
    }
}

pub(crate) fn player_font_available() -> bool {
    player_font_loaded()
}

fn font_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("assets/fonts"));
            dirs.push(dir.join("../assets/fonts"));
        }
    }
    dirs.push(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/fonts"));
    dirs.push(std::path::PathBuf::from("assets/fonts"));
    dirs
}

fn load_font_file(path: &std::path::Path) -> bool {
    if !path.exists() {
        return false;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        AddFontResourceExW(
            PCWSTR(wide.as_ptr()),
            FONT_RESOURCE_CHARACTERISTICS(FR_NOT_ENUM.0),
            None,
        ) > 0
    }
}

/// Font files loaded into this process. They are deliberately not FR_PRIVATE:
/// DirectWrite's system collection cannot see private GDI resources, which is
/// what made the header and danmaku fall back to YaHei while the rest of the
/// chrome used the rounded face. FR_NOT_ENUM keeps them out of font pickers;
/// the paths are removed when the player process exits.
fn loaded_font_files() -> &'static OnceLock<Vec<std::path::PathBuf>> {
    static LOADED_FONTS: OnceLock<Vec<std::path::PathBuf>> = OnceLock::new();
    &LOADED_FONTS
}

fn player_font_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        let files = [
            "AlibabaPuHuiTi-3-55-Regular.ttf",
            "AlibabaPuHuiTi-3-65-Medium.ttf",
            "AlibabaPuHuiTi-3-75-SemiBold.ttf",
            "AlibabaPuHuiTi-3-85-Bold.ttf",
        ];
        for dir in font_dirs() {
            let mut paths = Vec::new();
            for file in files {
                let path = dir.join(file);
                if load_font_file(&path) {
                    paths.push(path);
                }
            }
            if !paths.is_empty() {
                let _ = loaded_font_files().set(paths);
                return true;
            }
        }
        false
    })
}

/// Drop the non-private font resources at process exit.
pub(crate) fn unload_player_fonts() {
    let Some(paths) = loaded_font_files().get() else {
        return;
    };
    for path in paths {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = RemoveFontResourceExW(PCWSTR(wide.as_ptr()), FR_NOT_ENUM.0, None);
        }
    }
}

fn text_style(
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    size: f32,
    weight: u16,
) -> gdi_text::Style {
    let mut baseline = size * 0.88;
    let mut line_height = size * 1.2;
    let probe: Vec<u16> = "国".encode_utf16().collect();
    unsafe {
        if let Ok(layout) = dwrite.CreateTextLayout(&probe, format, 200.0, 200.0) {
            let mut metrics = [DWRITE_LINE_METRICS::default(); 1];
            let mut count = 0u32;
            let _ = layout.GetLineMetrics(Some(&mut metrics), &mut count);
            if count > 0 {
                baseline = metrics[0].baseline;
                line_height = metrics[0].height.max(1.0);
            }
        }
    }
    gdi_text::Style {
        size,
        weight,
        baseline,
        line_height,
    }
}

fn brush_rgba(brush: &ID2D1SolidColorBrush) -> [f32; 4] {
    let color = unsafe { brush.GetColor() };
    [color.r, color.g, color.b, color.a]
}

fn text_format(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
) -> Result<IDWriteTextFormat> {
    // One family everywhere; DirectWrite selects its 55 R / 65 M / 75 SB /
    // 85 B faces from the requested weight.
    let family = player_font_family();
    unsafe {
        let format = dwrite.CreateTextFormat(
            family,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-cn"),
        )?;
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(format)
    }
}

/// Compact readout for the debug FPS and the frame ruler. It uses the same
/// rounded family as every other control so no monospace face leaks into the
/// toolbar or precision panel.
fn mono_format(dwrite: &IDWriteFactory, size: f32) -> Result<IDWriteTextFormat> {
    mono_format_weight(dwrite, size, DWRITE_FONT_WEIGHT_NORMAL)
}

fn mono_format_weight(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
) -> Result<IDWriteTextFormat> {
    unsafe {
        let format = dwrite.CreateTextFormat(
            player_font_family(),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-cn"),
        )?;
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(format)
    }
}

fn solid(d2d: &ID2D1RenderTarget, color: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
    unsafe {
        Ok(d2d.CreateSolidColorBrush(
            &color,
            Some(&D2D1_BRUSH_PROPERTIES {
                opacity: 1.0,
                transform: Matrix3x2::identity(),
            }),
        )?)
    }
}

/// Snap the first line's baseline to a whole pixel without changing the text
/// format's line metrics.
fn snap_layout_y(layout: &IDWriteTextLayout, y: f32) -> f32 {
    let mut metrics = [DWRITE_LINE_METRICS::default(); 1];
    let mut count = 0u32;
    let _ = unsafe { layout.GetLineMetrics(Some(&mut metrics), &mut count) };
    if count > 0 {
        let baseline = metrics[0].baseline;
        (y.round() + baseline).round() - baseline
    } else {
        y.round()
    }
}

fn make_layout(
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    text: &str,
    width: f32,
    height: f32,
) -> Option<IDWriteTextLayout> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        dwrite
            .CreateTextLayout(&utf16, format, width.max(1.0), height.max(1.0))
            .ok()
    }
}

fn color(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    let t = t.clamp(0.0, 1.0);
    Rect {
        left: a.left + (b.left - a.left) * t,
        top: a.top + (b.top - a.top) * t,
        right: a.right + (b.right - a.right) * t,
        bottom: a.bottom + (b.bottom - a.bottom) * t,
    }
}

/// Tick indices that can be visible for an unbounded ruler drag. Deriving the
/// range from the offset keeps the strip endless: it never runs out of marks
/// when the pointer is dragged far past the panel width.
/// Inclusive tick-index range that covers a wheel of `half_width` pixels
/// around the needle when the timeline is at `view_ms`. Ticks sit on fixed
/// multiples of `step_ms`, so the range is derived from the timeline instead
/// of a pixel offset and stays correct at any playback position.
fn tuner_index_range(
    view_ms: f64,
    half_width: f32,
    gap: f32,
    step_ms: f64,
) -> (i64, i64) {
    if !(gap > 0.0) || !(step_ms > 0.0) || !view_ms.is_finite() {
        return (0, 0);
    }
    let half_ms = (half_width.max(0.0) as f64 / gap as f64) * 1000.0;
    let first = ((view_ms - half_ms) / step_ms).floor() as i64 - 1;
    let last = ((view_ms + half_ms) / step_ms).ceil() as i64 + 1;
    (first, last)
}

/// Source rectangle that center-crops `data` to the aspect of `dest`, so a
/// wide banner keeps the thumbnail's proportions instead of stretching it.
fn cover_source_rect(data: &ImageData, dest: Rect) -> D2D_RECT_F {
    let image_w = data.width.max(1) as f32;
    let image_h = data.height.max(1) as f32;
    let dest_aspect = (dest.width() / dest.height().max(1.0)).max(0.01);
    let image_aspect = image_w / image_h;
    if image_aspect > dest_aspect {
        let width = image_h * dest_aspect;
        let left = (image_w - width) * 0.5;
        D2D_RECT_F {
            left,
            top: 0.0,
            right: left + width,
            bottom: image_h,
        }
    } else {
        let height = image_w / dest_aspect;
        let top = (image_h - height) * 0.5;
        D2D_RECT_F {
            left: 0.0,
            top,
            right: image_w,
            bottom: top + height,
        }
    }
}

fn to_d2d(rect: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: rect.left,
        top: rect.top,
        right: rect.right.max(rect.left),
        bottom: rect.bottom.max(rect.top),
    }
}

fn compact_number(value: u64) -> String {
    if value >= 100_000_000 {
        format!("{:.1}亿", value as f64 / 100_000_000.0)
    } else if value >= 10_000 {
        format!("{:.1}万", value as f64 / 10_000.0)
    } else {
        value.to_string()
    }
}

/// Human bitrate for the performance panel; unknown direct streams read as a
/// dash rather than a fake zero.
fn format_bitrate(bits_per_second: u64) -> String {
    if bits_per_second == 0 {
        "—".to_string()
    } else if bits_per_second >= 1_000_000 {
        format!("{:.2} Mbps", bits_per_second as f64 / 1_000_000.0)
    } else if bits_per_second >= 1_000 {
        format!("{:.0} kbps", bits_per_second as f64 / 1_000.0)
    } else {
        format!("{bits_per_second} bps")
    }
}

/// Compact byte amount for data totals and the loading-grid caption.
fn format_bytes(bytes: f64) -> String {
    if !bytes.is_finite() || bytes <= 0.0 {
        return "—".to_string();
    }
    if bytes >= 1_073_741_824.0 {
        format!("{:.2} GB", bytes / 1_073_741_824.0)
    } else if bytes >= 1_048_576.0 {
        format!("{:.1} MB", bytes / 1_048_576.0)
    } else if bytes >= 1_024.0 {
        format!("{:.0} KB", bytes / 1_024.0)
    } else {
        format!("{bytes:.0} B")
    }
}

fn format_date(unix: i64) -> String {
    if unix <= 0 {
        return String::new();
    }
    let days = unix / 86_400;
    let (year, month, day) = o11a1::civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Blink phase for focused text fields. The UI redraws at monitor rate while
/// a lane or popup is open, so a time-based value is enough; no timer state is
/// needed in the overlay.
fn caret_visible() -> bool {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    (millis / 500) % 2 == 0
}

/// Relative comment time for the row's second header line.
fn format_comment_time(unix: i64) -> String {
    if unix <= 0 {
        return String::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(unix);
    let delta = (now - unix).max(0);
    if delta < 60 {
        "刚刚".to_string()
    } else if delta < 3_600 {
        format!("{} 分钟前", delta / 60)
    } else if delta < 86_400 {
        format!("{} 小时前", delta / 3_600)
    } else if delta < 172_800 {
        "昨天".to_string()
    } else if delta < 604_800 {
        format!("{} 天前", delta / 86_400)
    } else {
        format_date(unix)
    }
}

/// Fallback wrap for a machine where the GDI mask could not be created. It
/// keeps CJK at roughly one em and Latin at roughly half an em.
fn wrap_text_estimate(text: &str, width: f32, size: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0.0f32;
    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut line));
            used = 0.0;
            continue;
        }
        let advance = if ch.is_ascii_whitespace() {
            size * 0.28
        } else if ch.is_ascii() {
            size * 0.56
        } else {
            size
        };
        if used + advance > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0.0;
        }
        line.push(ch);
        used += advance;
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

fn comment_text_without_emotes(message: &str, emotes: &[CommentEmoteUi]) -> String {
    let mut text = message.to_string();
    for emote in emotes {
        if !emote.token.is_empty() {
            text = text.replace(&emote.token, "");
        }
    }
    text.trim().to_string()
}

/// Close target for the full-window comment preview, in client pixels.
pub fn comment_preview_close_rect(layout: &Layout) -> Rect {
    let s = layout.scale.max(0.75);
    Rect {
        left: layout.width - 52.0 * s,
        top: 14.0 * s,
        right: layout.width - 18.0 * s,
        bottom: 48.0 * s,
    }
}

fn ellipsize(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

// Keep the unused width field warning-free while making the size explicit in
// the struct (useful in a debugger).
#[allow(dead_code)]
fn _size(overlay: &Overlay) -> (u32, u32) {
    (overlay.surface_width, overlay.surface_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_tab_indices_follow_the_rust_strip() {
        assert_eq!(SidebarTab::from_index(0), SidebarTab::Info);
        assert_eq!(SidebarTab::from_index(1), SidebarTab::Episodes);
        assert_eq!(SidebarTab::from_index(2), SidebarTab::Related);
        assert_eq!(SidebarTab::from_index(3), SidebarTab::Comments);
        assert_eq!(SidebarTab::from_index(4), SidebarTab::Performance);
        assert_eq!(SidebarTab::from_index(5), SidebarTab::Settings);
        assert_eq!(SidebarTab::Settings.label(), "设置");
        assert_eq!(SidebarTab::Related.tab_index(), Some(2));
        assert_eq!(
            SidebarTab::History.tab_index(),
            SidebarTab::Comments.tab_index()
        );
    }

    #[test]
    fn progress_grid_matches_the_mobile_cell_rule() {
        assert_eq!(progress_grid_filled(0.0), 0);
        assert_eq!(progress_grid_filled(0.001), 1);
        assert_eq!(progress_grid_filled(0.5), 18);
        assert_eq!(progress_grid_filled(0.999), 36);
        assert_eq!(progress_grid_filled(1.0), 36);
        assert_eq!(progress_grid_filled(-1.0), 0);
        assert_eq!(progress_grid_filled(2.0), 36);
    }

    fn part(duration: u64, progress_ms: u64) -> PageUi {
        PageUi {
            cid: 7,
            title: String::new(),
            duration,
            progress_ms,
        }
    }

    #[test]
    fn episode_progress_uses_the_live_clock_on_the_active_row() {
        let stored = part(600, 120_000);
        let idle = episode_watch(&stored, false, 300_000, 600_000);
        assert_eq!(idle.position_ms, 120_000);
        assert_eq!(idle.duration_ms, 600_000);
        assert!(!idle.finished);

        let playing = episode_watch(&stored, true, 300_000, 600_000);
        assert_eq!(playing.position_ms, 300_000);
        assert_eq!(playing.duration_ms, 600_000);

        // Before the first frame the live clock is zero; keep the stored bar.
        let starting = episode_watch(&stored, true, 0, 0);
        assert_eq!(starting.position_ms, 120_000);
        assert_eq!(starting.duration_ms, 600_000);
    }

    #[test]
    fn episode_progress_marks_only_near_end_rows_finished() {
        assert!(!episode_watch(&part(600, 594_000), false, 0, 0).finished);
        assert!(episode_watch(&part(600, 595_000), false, 0, 0).finished);
        assert!(episode_watch(&part(600, 900_000), false, 0, 0).finished);
        assert_eq!(
            episode_watch(&part(600, 900_000), false, 0, 0).position_ms,
            600_000
        );
        assert!(!episode_watch(&part(0, 5_000), false, 0, 0).finished);
    }

    #[test]
    fn owner_dots_fit_the_uploader_card() {
        let card = Rect {
            left: 10.0,
            top: 20.0,
            right: 346.0,
            bottom: 128.0,
        };
        assert!(owner_dot_rects(card, 1.0, 1).is_empty());
        let dots = owner_dot_rects(card, 1.0, 3);
        assert_eq!(dots.len(), 3);
        for dot in &dots {
            assert!(dot.left >= card.left && dot.right <= card.right);
            assert!(dot.top >= card.top && dot.bottom <= card.bottom);
        }
        assert!(dots.windows(2).all(|pair| pair[0].right <= pair[1].left));
        let many = owner_dot_rects(card, 1.0, 12);
        assert_eq!(many.len(), 12);
        assert!(many.last().unwrap().right <= card.right);
    }

    #[test]
    fn precision_is_one_bar_and_one_full_width_wheel() {
        for width in [640.0, 800.0, 1200.0, 1600.0] {
            let layout = Layout::new(width, 700.0, 1.0, false, false, false);
            let panel = layout.precision;
            assert!(
                (panel.height() - 112.0).abs() < 0.01,
                "precision panel should have only two rows at {width}: {panel:?}"
            );
            assert!(
                layout.precision_track.left >= panel.left
                    && layout.precision_track.right <= panel.right,
                "progress bar leaves the panel at {width}"
            );
            assert!(
                (layout.precision_track.left - layout.precision_wheel.left).abs() < 0.01
                    && (layout.precision_track.right - layout.precision_wheel.right).abs() < 0.01,
                "wheel must span the same full width as the progress bar at {width}"
            );
            assert!(
                layout.precision_wheel.top > layout.precision_track.bottom
                    && layout.precision_wheel.bottom <= panel.bottom,
                "wheel is not the second row at {width}"
            );
            assert!(
                layout.precision_wheel.width() > 0.0,
                "wheel has no width at {width}"
            );
        }
    }

    #[test]
    fn loop_menu_has_four_rows_above_the_toolbar() {
        let layout = Layout::new(1000.0, 600.0, 1.0, true, false, true);
        assert_eq!(layout.loop_rows.len(), 4);
        assert!(layout.loop_menu.bottom <= layout.panel.top);
        for (index, row) in layout.loop_rows.iter().enumerate() {
            assert!(row.left >= layout.loop_menu.left);
            assert!(row.right <= layout.loop_menu.right);
            if index > 0 {
                assert!(layout.loop_rows[index - 1].bottom <= row.top);
            }
        }
    }

    #[test]
    fn endless_ruler_keeps_ticks_at_large_offsets() {
        // The ruler is absolute-time based now: at any playback position
        // (including hours in), the derived index range must still cover the
        // whole visible strip with room to spare at both edges.
        for view_ms in [
            -2_000.0,
            0.0,
            1_234.0,
            3_600_000.0,
            43_200_000.0,
            86_399_500.0,
        ] {
            let (first, last) = tuner_index_range(view_ms, 250.0, 12.0, 500.0);
            let left = ((first as f64 * 500.0 - view_ms) / 1000.0) as f32 * 12.0;
            let right = ((last as f64 * 500.0 - view_ms) / 1000.0) as f32 * 12.0;
            assert!(first < last, "empty tick range at {view_ms}");
            assert!(
                left <= -250.0 && right >= 250.0,
                "range does not cover the ruler at {view_ms}: {first}..{last}"
            );
        }
    }

    #[test]
    fn theme_colors_are_bound_before_set_color() {
        // Release builds turned the danger brushes into garbage when
        // `SetColor` received a `&color(...)` temporary, which made the
        // precision panel's 清空 chip disappear entirely. Keep the literals
        // split so this test's own source does not match the pattern.
        let source = include_str!("overlay.rs");
        let forbidden = format!("SetColor({}", "&color(");
        assert!(
            !source.contains(&forbidden),
            "bind theme colors to named locals before calling SetColor"
        );
    }

    #[test]
    fn context_menu_clamps_inside_the_window() {
        let top_left = dm_menu_rect(0.0, 0.0, 1280.0, 720.0, 1.0);
        assert!(top_left.left >= 8.0);
        assert!(top_left.top >= 8.0);
        assert!(top_left.right <= 1280.0 - 8.0 + 0.01);
        assert!(top_left.bottom <= 720.0 - 8.0 + 0.01);

        let bottom_right = dm_menu_rect(1279.0, 719.0, 1280.0, 720.0, 1.0);
        assert!(bottom_right.left >= 8.0);
        assert!(bottom_right.top >= 8.0);
        assert!(bottom_right.right <= 1272.0 + 0.01);
        assert!(bottom_right.bottom <= 712.0 + 0.01);
        // It stays adjacent to the pointer even after clamping.
        assert!(bottom_right.left < 1279.0);
        assert!(bottom_right.top < 719.0);
    }

    #[test]
    fn context_menu_rows_hit_in_order() {
        let menu = dm_menu_rect(200.0, 200.0, 1280.0, 720.0, 1.0);
        for index in 0..DM_MENU_LABELS.len() {
            let row = dm_menu_row(menu, index, 1.0);
            assert!(menu.contains((row.left + row.right) * 0.5, (row.top + row.bottom) * 0.5));
            if index + 1 < DM_MENU_LABELS.len() {
                let next = dm_menu_row(menu, index + 1, 1.0);
                assert!(row.bottom < next.top + 0.01);
            }
        }
    }

    #[test]
    fn report_menu_flips_left_near_the_right_edge() {
        let menu = dm_menu_rect(1270.0, 200.0, 1280.0, 720.0, 1.0);
        let report = dm_report_rect(menu, 1280.0, 720.0, 1.0);
        assert!(report.right <= 1272.0 + 0.01);
        // It cannot overlap the parent menu after the flip.
        assert!(report.right <= menu.left + 0.01);
        for index in 0..DM_REPORT_LABELS.len() {
            let row = dm_report_row(report, index, 1.0);
            assert!(report.contains((row.left + row.right) * 0.5, (row.top + row.bottom) * 0.5));
        }
    }

    #[test]
    fn fit_fills_one_axis_without_a_frame() {
        let layout = Layout::new(1000.0, 800.0, 1.0, false, false, false);
        assert_eq!(layout.stage.left, 0.0);
        assert_eq!(layout.stage.top, 0.0);
        assert_eq!(layout.stage.right, 1000.0);
        assert_eq!(layout.stage.bottom, 800.0);

        let (x, y, width, height) = layout.stage_video_bounds(1920, 1080, AspectMode::Fit);
        // 16:9 in a 5:4 window touches left/right and leaves only top/bottom
        // bars; there is no uniform frame on the other two sides.
        assert!((x - 0.0).abs() < 0.01);
        assert!((width - 1000.0).abs() < 0.01);
        assert!((y - 118.75).abs() < 0.01);
        assert!((height - 562.5).abs() < 0.01);
        assert!(y > 0.0);
        assert!(y + height < 800.0);
    }

    #[test]
    fn comments_composer_and_danmaku_send_row_have_room() {
        for (width, height, external) in [(1000.0, 700.0, true), (1200.0, 800.0, false)] {
            let layout = Layout::new(width, height, 1.0, true, false, external);
            assert!(layout.comments_compose.bottom <= layout.sidebar_content.bottom + 0.01);
            assert!(layout.comments_compose.top > layout.comments_header.bottom);
            assert!(layout.comments_input.right > layout.comments_input.left + 80.0);
            assert!(layout.comments_send.left > layout.comments_input.right);
            assert!(layout.popup_time.right > layout.popup_time.left);
            assert!(layout.popup_text.right > layout.popup_text.left + 80.0);
            assert!(layout.popup_send.left > layout.popup_text.right);
            assert!((layout.popup.bottom - layout.popup.top - 386.0).abs() < 0.01);
            assert!(layout.popup_toggle.top >= layout.popup_text.bottom);
        }
    }

    #[test]
    fn sidebar_is_external_windowed_and_covers_fullscreen() {        // Windowed: the lane starts exactly at the video window's right edge;
        // the picture keeps the full window and the toolbar stays centred.
        let windowed = Layout::new(1600.0, 900.0, 1.0, true, false, true);
        assert!((windowed.stage.right - 1600.0).abs() < 0.01);
        assert!((windowed.sidebar.left - 1600.0).abs() < 0.01);
        assert!((windowed.sidebar.right - 1960.0).abs() < 0.01);
        assert!((windowed.uncovered_right(true) - 1600.0).abs() < 0.01);
        assert!((windowed.panel.left - 530.5).abs() < 0.01);

        // Fullscreen: the lane covers the right edge, but the toolbar keeps
        // the same centred position instead of shifting left.
        let fullscreen = Layout::new(1600.0, 900.0, 1.0, true, true, false);
        assert!((fullscreen.stage.right - 1600.0).abs() < 0.01);
        assert!((fullscreen.sidebar.left - 1240.0).abs() < 0.01);
        assert!((fullscreen.uncovered_right(true) - 1240.0).abs() < 0.01);
        assert!((fullscreen.uncovered_right(false) - 1600.0).abs() < 0.01);
        assert!((fullscreen.panel.left - 530.5).abs() < 0.01);
    }

    #[test]
    fn layout_has_six_tabs_and_the_rust_toolbar_grid() {
        let layout = Layout::new(1000.0, 600.0, 1.0, true, false, true);
        assert_eq!(layout.sidebar_tabs.len(), 6);
        // Windowed strip: full height and 360 logical px, Rust f214.
        assert_eq!(layout.sidebar.right - layout.sidebar.left, 360.0);
        assert_eq!(layout.sidebar.top, 0.0);
        assert_eq!(layout.sidebar.bottom, 600.0);
        // Pill: 10 | 22 seek | 8 | 36 | 10 = 86 tall, 539 wide at 100%.
        assert!((layout.panel.height() - 86.0).abs() < 0.01);
        assert!((layout.panel.width() - 539.0).abs() < 0.01);
        assert!((layout.loop_btn.width() - 36.0).abs() < 0.01);
        assert_eq!(layout.toolbar_buttons.len(), 10);
        // Cell order: precision, speed | mute, danmaku, 赛博松树
        // | info, comments, series | performance, settings. Play and the
        // clock column are gone.
        for pair in layout.toolbar_buttons.windows(2) {
            assert!(pair[0].right <= pair[1].left + 0.01);
        }
        assert!(layout.loop_btn.right <= layout.toolbar_buttons[TB_PRECISION].left);
        assert!(layout.divider1.right <= layout.toolbar_buttons[TB_MUTE].left);
        assert!(layout.divider2.right <= layout.toolbar_buttons[TB_PERF].left);
        assert!(layout.divider3.left >= layout.toolbar_buttons[TB_CLIP].right);
        assert!(layout.divider3.right <= layout.toolbar_buttons[TB_INFO].left);
        assert!((layout.precision.width() - 760.0).abs() < 0.01);
        assert!((layout.speed_panel.height() - layout.panel.height()).abs() < 0.01);
        assert!((layout.speed_panel.width() - layout.panel.width()).abs() < 0.01);
        assert!((layout.speed_wheel.left - layout.speed_panel.left).abs() < 0.01);
        assert!((layout.speed_wheel.right - layout.speed_panel.right).abs() < 0.01);
        assert!((layout.speed_wheel.top - layout.speed_panel.top).abs() < 0.01);
        assert!((layout.speed_wheel.bottom - layout.speed_panel.bottom).abs() < 0.01);
        assert!(
            ((layout.precision.left + layout.precision.right)
                - (layout.panel.left + layout.panel.right))
                .abs()
                < 3.0
        );
        assert!(layout.track.bottom < layout.loop_btn.top);
        assert!(layout.undo_toast.bottom <= layout.panel.top);
        assert!(layout.undo_button.right <= layout.undo_toast.right);
        assert!(layout.undo_button.left >= layout.undo_toast.left);
        // The info tab reads top-down: cover, title, uploader card, meta row
        // (id sits inside it), actions, description. The id row and its copy
        // target must stay inside the side content.
        assert!(layout.info_cover.bottom > layout.info_cover.top);
        assert!(layout.info_title.top >= layout.info_cover.bottom);
        assert!(
            layout.info_owner.top - layout.info_title.bottom <= 4.0 * layout.scale + 0.01,
            "the UP card must sit right under the title"
        );
        assert!(layout.info_stats.top >= layout.info_owner.bottom);
        assert!((layout.info_id.top - layout.info_stats.top).abs() < 0.01);
        assert!((layout.info_id.bottom - layout.info_stats.bottom).abs() < 0.01);
        assert!(layout.info_id_copy.left > layout.info_id.left + 40.0);
        assert!(layout.info_id_copy.right <= layout.info_id.right);
        assert!(layout.info_id_copy.top >= layout.info_stats.top);
        assert!(layout.info_id_copy.bottom <= layout.info_stats.bottom);
        assert!(layout.info_id_copy.height() < layout.info_stats.height());
        assert!(
            (layout.info_id_copy.width() - layout.info_id_copy.height()).abs() < 0.01,
            "the copy affordance is a square inside the meta row"
        );
        assert!(
            layout.info_id_copy.left - layout.info_id.left <= 112.0 * layout.scale + 0.01,
            "the copy affordance stays in the compact BVID span"
        );
        assert!(layout.info_actions[0].top > layout.info_id.bottom);
        assert!((layout.info_actions[3].right - layout.sidebar_content.right).abs() < 0.01);
        assert!((layout.info_actions[0].width() - layout.info_actions[3].width()).abs() < 0.01);
        assert!(layout.info_description.top > layout.info_actions[0].bottom);
        assert!(layout.fav_picker.left >= layout.sidebar_content.left);
        assert!(layout.fav_picker.right <= layout.sidebar_content.right + 0.01);
        assert!(layout.fav_picker_list.top > layout.fav_picker.top);
        assert!(layout.fav_picker_list.bottom < layout.fav_picker_new.top);
        assert!(layout.fav_create_card.left >= layout.sidebar_content.left);
        assert!(layout.fav_create_card.right <= layout.sidebar_content.right + 0.01);
    }
}

#[cfg(test)]
mod font_probe_tests {
    use super::*;
    use windows::core::BOOL;
    use windows::Win32::Graphics::DirectWrite::IDWriteFontCollection;

    #[test]
    fn dwrite_sees_bundled_family_names() {
        unsafe {
            assert!(player_font_loaded(), "bundled font files did not load");
            let dwrite: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).expect("dwrite");
            let mut collection: Option<IDWriteFontCollection> = None;
            let _ = dwrite.GetSystemFontCollection(&mut collection, false);
            let collection = collection.expect("collection");
            for name in [
                "Alibaba PuHuiTi 3.0",
                "Alibaba PuHuiTi 3.0 55 Regular",
                "Alibaba PuHuiTi 3.0 65 Medium",
                "Alibaba PuHuiTi 3.0 75 SemiBold",
                "Alibaba PuHuiTi 3.0 85 Bold",
            ] {
                let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                let mut index = 0u32;
                let mut exists = BOOL(0);
                let _ = collection.FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists);
                println!("{name}: exists={} index={index}", exists.as_bool());
                if name == "Alibaba PuHuiTi 3.0" {
                    assert!(exists.as_bool(), "DirectWrite cannot see the bundled family");
                }
            }
        }
    }
}
