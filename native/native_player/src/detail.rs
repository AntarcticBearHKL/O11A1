//! Background metadata/comments worker for the player's right strip.
//!
//! The player thread never blocks on the network. This thread reuses the
//! session that resolved the media, fetches `video_view` once, then serves the
//! 信息/评论 tabs and the like/coin/favourite actions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Result};

use crate::log;
use crate::overlay::{ImageData, MediaFrame, MediaImageData, RelatedVideoUi};

static IMAGE_ID: AtomicU64 = AtomicU64::new(1);
static THUMB_CACHE: OnceLock<Mutex<HashMap<String, MediaImageData>>> = OnceLock::new();

#[derive(Clone, Default)]
pub struct PageData {
    pub cid: u64,
    pub title: String,
    pub duration: u64,
}

#[derive(Clone, Default)]
pub struct OwnerData {
    pub mid: i64,
    pub name: String,
    pub face: Option<ImageData>,
    /// Joint-submission role label, e.g. `UP主` / `参演` / `策划`.
    pub role: String,
}

#[derive(Clone, Default)]
pub struct InfoData {
    pub aid: i64,
    pub owner: String,
    pub owner_mid: i64,
    pub owner_face: Option<ImageData>,
    /// Every collaborator on a joint submission, primary owner first. Empty
    /// for local/direct sources; the primary fields above remain the fallback.
    pub owners: Vec<OwnerData>,
    pub title: String,
    pub views: u64,
    pub pubdate: i64,
    pub likes: u64,
    pub coins: u64,
    pub favorites: u64,
    pub description: String,
    pub pages: Vec<PageData>,
    pub current_page: usize,
    pub cover: Option<ImageData>,
}

/// One favourite folder row in the player's picker. `member` is the video's
/// membership; `count` is the folder's own item count.
#[derive(Clone, Default)]
pub struct FavFolderData {
    pub id: i64,
    pub name: String,
    pub count: u32,
    pub member: bool,
}

#[derive(Clone, Default)]
pub struct CommentData {
    pub rpid: i64,
    pub user: String,
    pub message: String,
    pub likes: u64,
    pub ctime: i64,
    pub pinned: bool,
    pub reply_count: i64,
    pub avatar_url: String,
    pub replies: Vec<CommentData>,
    /// Emote token (`"[笑哭]"`) and its image URL.
    pub emotes: Vec<(String, String)>,
    /// Image/GIF attachments in API order.
    pub pictures: Vec<CommentPictureData>,
}

#[derive(Clone, Default)]
pub struct CommentPictureData {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub animated: bool,
}

#[derive(Clone, Default)]
pub struct CommentsData {
    pub comments: Vec<CommentData>,
    pub total: i64,
    pub cursor: String,
    pub end: bool,
    pub reset: bool,
    pub hot: bool,
}

#[derive(Clone, Default)]
pub struct CommentRepliesData {
    pub root_rpid: i64,
    pub replies: Vec<CommentData>,
    pub total: i64,
    pub page: i64,
    pub has_more: bool,
}

pub enum DetailRequest {
    Info,
    Related,
    Comments {
        hot: bool,
        reset: bool,
        cursor: String,
    },
    CommentReplies {
        root_rpid: i64,
        page: i64,
    },
    Like,
    Coin,
    FavFolders,
    FavToggle {
        folder_id: i64,
        on: bool,
    },
    FavCreate {
        title: String,
    },
    Share {
        title: String,
    },
}

pub enum DetailEvent {
    Info(Result<InfoData, String>),
    Related(Result<Vec<RelatedVideoUi>, String>),
    Comments(Result<CommentsData, String>),
    CommentReplies(Result<CommentRepliesData, String>),
    Avatars(Vec<(String, ImageData)>),
    Pictures(Vec<(String, MediaImageData)>),
    PicturesFailed(Vec<String>),
    Toast {
        text: String,
        error: bool,
    },
    States {
        liked: bool,
        /// Number of coins the active account has given this video (0-2).
        coins: i64,
        favorited: bool,
    },
    FavFolders(Result<Vec<FavFolderData>, String>),
    FavToggled {
        folder_id: i64,
        on: bool,
        favorited: bool,
        ok: bool,
    },
    FavCreated(Result<FavFolderData, String>),
    ShareText(String),
}

fn runtime() -> Option<&'static tokio::runtime::Runtime> {
    o11a1::bilibili::shared_runtime()
}

fn image(id: u64, (rgba, width, height): (Vec<u8>, u32, u32)) -> ImageData {
    ImageData {
        id,
        width,
        height,
        rgba: Arc::new(rgba),
    }
}

/// Spawn the worker. The returned request channel and event receiver are wired
/// into the engine; dropping the sender ends the thread.
pub fn spawn(
    session: Arc<o11a1::bilibili::Session>,
    bvid: String,
    cid: u64,
) -> (Sender<DetailRequest>, Receiver<DetailEvent>) {
    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("player-detail".into())
        .spawn(move || run(session, bvid, cid, request_rx, event_tx));
    (request_tx, event_rx)
}

fn run(
    session: Arc<o11a1::bilibili::Session>,
    bvid: String,
    cid: u64,
    requests: Receiver<DetailRequest>,
    events: Sender<DetailEvent>,
) {
    let mut info: Option<InfoData> = None;
    let mut liked = false;
    let mut coins = 0i64;
    let mut favorited = false;
    let mut folders: Vec<FavFolderData> = Vec::new();
    while let Ok(request) = requests.recv() {
        match request {
            DetailRequest::Info => match load_info(&session, &bvid, cid) {
                Ok(data) => {
                    if let Ok(state) =
                        runtime()
                            .ok_or_else(|| anyhow!("no runtime"))
                            .map(|runtime| {
                                runtime.block_on(async {
                                    let liked = session.like_state(&bvid).await.unwrap_or(0) > 0;
                                    let coins = session.coin_state(&bvid).await.unwrap_or(0);
                                    let favorited = session
                                        .fav_state(data.aid)
                                        .await
                                        .map(|(fav, _)| fav)
                                        .unwrap_or(false);
                                    (liked, coins, favorited)
                                })
                            })
                    {
                        let _ = events.send(DetailEvent::States {
                            liked: state.0,
                            coins: state.1,
                            favorited: state.2,
                        });
                        liked = state.0;
                        coins = state.1;
                        favorited = state.2;
                    }
                    info = Some(data.clone());
                    let _ = events.send(DetailEvent::Info(Ok(data)));
                }
                Err(error) => {
                    let _ = events.send(DetailEvent::Info(Err(format!("{error:#}"))));
                }
            },
            DetailRequest::Related => match load_related(&session, &bvid) {
                Ok(items) => {
                    let _ = events.send(DetailEvent::Related(Ok(items)));
                }
                Err(error) => {
                    let _ = events.send(DetailEvent::Related(Err(format!("{error:#}"))));
                }
            },
            DetailRequest::Comments { hot, reset, cursor } => {
                let Some(data) = info.as_ref() else {
                    let _ = events.send(DetailEvent::Comments(Err("视频信息尚未加载".into())));
                    continue;
                };
                match load_comments(&session, data.aid, hot, &cursor, reset) {
                    Ok((comments, total, next, end)) => {
                        let urls = collect_avatar_urls(&comments);
                        let picture_urls = collect_picture_urls(&comments);
                        let _ = events.send(DetailEvent::Comments(Ok(CommentsData {
                            comments,
                            total,
                            cursor: next,
                            end,
                            reset,
                            hot,
                        })));
                        spawn_avatars(Arc::clone(&session), urls, events.clone());
                        spawn_pictures(Arc::clone(&session), picture_urls, events.clone());
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::Comments(Err(format!("{error:#}"))));
                    }
                }
            }
            DetailRequest::CommentReplies { root_rpid, page } => {
                let Some(data) = info.as_ref() else {
                    let _ =
                        events.send(DetailEvent::CommentReplies(Err("视频信息尚未加载".into())));
                    continue;
                };
                match load_comment_replies(&session, data.aid, root_rpid, page) {
                    Ok((replies, total, page, has_more)) => {
                        let urls = collect_avatar_urls(&replies);
                        let picture_urls = collect_picture_urls(&replies);
                        let _ = events.send(DetailEvent::CommentReplies(Ok(CommentRepliesData {
                            root_rpid,
                            replies,
                            total,
                            page,
                            has_more,
                        })));
                        spawn_avatars(Arc::clone(&session), urls, events.clone());
                        spawn_pictures(Arc::clone(&session), picture_urls, events.clone());
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::CommentReplies(Err(format!("{error:#}"))));
                    }
                }
            }
            DetailRequest::Like => {
                let result = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            let next = !liked;
                            session.like(&bvid, next).await?;
                            Ok(next)
                        })
                    });
                match result {
                    Ok(next) => {
                        liked = next;
                        let _ = events.send(DetailEvent::States {
                            liked,
                            coins,
                            favorited,
                        });
                        let _ = events.send(DetailEvent::Toast {
                            text: if next { "已点赞" } else { "已取消点赞" }.into(),
                            error: false,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::Toast {
                            text: format!("点赞失败：{error}"),
                            error: true,
                        });
                    }
                }
            }
            DetailRequest::Coin => {
                let result = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| runtime.block_on(session.add_coin(&bvid, 1, false)));
                match result {
                    Ok(()) => {
                        coins = (coins + 1).min(2);
                        let _ = events.send(DetailEvent::States {
                            liked,
                            coins,
                            favorited,
                        });
                        let _ = events.send(DetailEvent::Toast {
                            text: "已投币".into(),
                            error: false,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::Toast {
                            text: format!("投币失败：{error}"),
                            error: true,
                        });
                    }
                }
            }
            DetailRequest::FavFolders => {
                let Some(data) = info.as_ref() else {
                    let _ = events.send(DetailEvent::FavFolders(Err("视频信息尚未加载".into())));
                    continue;
                };
                let result = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| {
                        runtime.block_on(session.fav_folders_all(data.aid))
                    })
                    .map(|list| {
                        list.into_iter()
                            .map(|folder| FavFolderData {
                                id: folder.id,
                                name: folder.name,
                                count: folder.count,
                                member: folder.member == Some(true),
                            })
                            .collect::<Vec<_>>()
                    });
                if let Ok(list) = &result {
                    folders = list.clone();
                    favorited = folders.iter().any(|folder| folder.member);
                    let _ = events.send(DetailEvent::States {
                        liked,
                        coins,
                        favorited,
                    });
                }
                let _ = events.send(DetailEvent::FavFolders(
                    result.map_err(|error| format!("{error:#}")),
                ));
            }
            DetailRequest::FavToggle { folder_id, on } => {
                let Some(data) = info.as_ref() else {
                    let _ = events.send(DetailEvent::FavToggled {
                        folder_id,
                        on,
                        favorited,
                        ok: false,
                    });
                    continue;
                };
                let result = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            if on {
                                session.fav_deal(data.aid, &[folder_id], &[]).await
                            } else {
                                session.fav_deal(data.aid, &[], &[folder_id]).await
                            }
                        })
                    });
                match result {
                    Ok(()) => {
                        if let Some(folder) = folders.iter_mut().find(|row| row.id == folder_id) {
                            folder.member = on;
                            folder.count = if on {
                                folder.count.saturating_add(1)
                            } else {
                                folder.count.saturating_sub(1)
                            };
                        }
                        favorited = folders.iter().any(|folder| folder.member);
                        let _ = events.send(DetailEvent::FavToggled {
                            folder_id,
                            on,
                            favorited,
                            ok: true,
                        });
                        let _ = events.send(DetailEvent::States {
                            liked,
                            coins,
                            favorited,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::FavToggled {
                            folder_id,
                            on,
                            favorited,
                            ok: false,
                        });
                        let _ = events.send(DetailEvent::Toast {
                            text: format!("收藏失败：{error:#}"),
                            error: true,
                        });
                    }
                }
            }
            DetailRequest::FavCreate { title } => {
                let Some(data) = info.as_ref() else {
                    let _ = events.send(DetailEvent::FavCreated(Err("视频信息尚未加载".into())));
                    continue;
                };
                let result = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            let id = session.fav_create(&title, 0).await?;
                            session.fav_deal(data.aid, &[id], &[]).await?;
                            Ok(id)
                        })
                    });
                match result {
                    Ok(id) => {
                        let created = FavFolderData {
                            id,
                            name: title.trim().to_string(),
                            count: 1,
                            member: true,
                        };
                        folders.push(created.clone());
                        favorited = true;
                        let _ = events.send(DetailEvent::FavCreated(Ok(created)));
                        let _ = events.send(DetailEvent::States {
                            liked,
                            coins,
                            favorited,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(DetailEvent::FavCreated(Err(format!("{error:#}"))));
                    }
                }
            }
            DetailRequest::Share { title } => {
                let fallback = share_fallback(&title, &bvid, info.as_ref().map(|data| data.aid));
                let Some(data) = info.as_ref() else {
                    let _ = events.send(DetailEvent::ShareText(fallback));
                    continue;
                };
                let text = runtime()
                    .ok_or_else(|| anyhow!("no runtime"))
                    .and_then(|runtime| {
                        runtime.block_on(session.share_content(data.aid, title.trim()))
                    })
                    .map(|content| {
                        let content = content.trim().to_string();
                        if content.is_empty() {
                            fallback.clone()
                        } else {
                            content
                        }
                    })
                    .unwrap_or_else(|error| {
                        log::line(&format!("share content fallback reason={error:#}"));
                        fallback
                    });
                let _ = events.send(DetailEvent::ShareText(text));
            }
        }
    }
    log::line("detail worker stopped");
}

/// Official share text needs the aid, but the player can open local or direct
/// sources without one. Mirror the mobile fallback: a bracketed title and the
/// long video link, whichever of the two exists.
fn share_fallback(title: &str, bvid: &str, aid: Option<i64>) -> String {
    let clean_title = title.trim();
    let bvid = bvid.trim();
    let id = if !bvid.is_empty() {
        bvid.to_string()
    } else {
        aid.filter(|aid| *aid > 0)
            .map(|aid| format!("av{aid}"))
            .unwrap_or_default()
    };
    let link = if id.is_empty() {
        String::new()
    } else {
        format!("https://www.bilibili.com/video/{id}")
    };
    if clean_title.is_empty() {
        link
    } else if link.is_empty() {
        format!("《{clean_title}》")
    } else {
        format!("《{clean_title}》 {link}")
    }
}

fn load_info(session: &o11a1::bilibili::Session, bvid: &str, cid: u64) -> Result<InfoData> {
    let runtime = runtime().ok_or_else(|| anyhow!("no runtime"))?;
    let detail = runtime
        .block_on(session.video_view(bvid))
        .map_err(|error| anyhow!("video_view: {error:#}"))?;
    let cover = runtime
        .block_on(session.fetch_thumb(&detail.pic))
        .ok()
        .map(|data| {
            let id = IMAGE_ID.fetch_add(1, Ordering::Relaxed);
            image(id, data)
        });
    // Joint submissions list every collaborator in `staff`. Build one ordered
    // owner list (primary first), merge repeated staff rows, then fetch all
    // avatars concurrently so the info tab does not pay one round trip each.
    let mut owner_specs: Vec<(i64, String, String, String)> = Vec::new();
    let primary_role = detail
        .staff
        .iter()
        .find(|member| member.mid == detail.owner_mid)
        .map(|member| member.title.clone())
        .unwrap_or_default();
    if detail.owner_mid > 0 || !detail.owner_name.trim().is_empty() {
        owner_specs.push((
            detail.owner_mid,
            detail.owner_name.clone(),
            detail.owner_face.clone(),
            primary_role,
        ));
    }
    for member in &detail.staff {
        if member.mid <= 0 || member.name.trim().is_empty() {
            continue;
        }
        if let Some(existing) = owner_specs.iter_mut().find(|spec| spec.0 == member.mid) {
            if existing.1.trim().is_empty() {
                existing.1 = member.name.clone();
            }
            if existing.2.trim().is_empty() {
                existing.2 = member.face.clone();
            }
            if existing.3.trim().is_empty() {
                existing.3 = member.title.clone();
            }
        } else {
            owner_specs.push((
                member.mid,
                member.name.clone(),
                member.face.clone(),
                member.title.clone(),
            ));
        }
    }
    let face_urls: Vec<String> = owner_specs
        .iter()
        .map(|spec| spec.2.clone())
        .collect();
    let fetched_faces = runtime.block_on(async {
        futures::future::join_all(face_urls.iter().map(|url| async {
            let url = url.trim();
            if url.is_empty() {
                None
            } else {
                session.fetch_thumb(url).await.ok()
            }
        }))
        .await
    });
    let owners: Vec<OwnerData> = owner_specs
        .into_iter()
        .zip(fetched_faces)
        .map(|((mid, name, _, role), face)| OwnerData {
            mid,
            name,
            face: face.map(|data| {
                let id = IMAGE_ID.fetch_add(1, Ordering::Relaxed);
                image(id, data)
            }),
            role,
        })
        .collect();
    let owner_face = owners.first().and_then(|owner| owner.face.clone());
    let pages: Vec<PageData> = detail
        .pages
        .iter()
        .map(|page| PageData {
            cid: page.cid as u64,
            title: page.title.clone(),
            duration: page.duration,
        })
        .collect();
    let current_page = pages.iter().position(|page| page.cid == cid).unwrap_or(0);
    log::line(&format!(
        "detail info bvid={bvid} aid={} owner={:?} owners={} pages={} cover={}",
        detail.aid,
        detail.owner_name,
        owners.len(),
        pages.len(),
        u8::from(cover.is_some())
    ));
    Ok(InfoData {
        aid: detail.aid,
        owner: detail.owner_name,
        owner_mid: detail.owner_mid,
        owner_face,
        owners,
        title: detail.title,
        views: detail.stat_view,
        pubdate: detail.pubdate,
        likes: detail.stat_like,
        coins: detail.stat_coin,
        favorites: detail.stat_favorite,
        description: detail.description,
        pages,
        current_page,
        cover,
    })
}

fn load_related(
    session: &o11a1::bilibili::Session,
    bvid: &str,
) -> Result<Vec<RelatedVideoUi>> {
    let runtime = runtime().ok_or_else(|| anyhow!("no runtime"))?;
    let mut items = runtime
        .block_on(session.related(bvid))
        .map_err(|error| anyhow!("related: {error:#}"))?;
    // The endpoint returns a bounded list; cap the cover downloads so a video
    // with a long related list cannot pin dozens of images per open.
    items.truncate(24);
    let covers = runtime.block_on(async {
        futures::future::join_all(items.iter().map(|item| async {
            let url = item.pic.trim();
            if url.is_empty() {
                None
            } else {
                session.fetch_thumb(url).await.ok()
            }
        }))
        .await
    });
    let related = items
        .into_iter()
        .zip(covers)
        .map(|(item, cover)| RelatedVideoUi {
            bvid: item.bvid,
            cid: item.cid,
            title: item.title,
            owner: item.owner,
            views: item.view,
            duration: item.duration,
            cover: cover.map(|data| {
                let id = IMAGE_ID.fetch_add(1, Ordering::Relaxed);
                image(id, data)
            }),
        })
        .collect::<Vec<_>>();
    log::line(&format!(
        "detail related bvid={bvid} n={} covers={}",
        related.len(),
        related.iter().filter(|item| item.cover.is_some()).count()
    ));
    Ok(related)
}

fn load_comments(
    session: &o11a1::bilibili::Session,
    aid: i64,
    hot: bool,
    cursor: &str,
    _reset: bool,
) -> Result<(Vec<CommentData>, i64, String, bool)> {
    let runtime = runtime().ok_or_else(|| anyhow!("no runtime"))?;
    let page = runtime
        .block_on(session.comments(aid, hot, cursor))
        .map_err(|error| anyhow!("comments: {error:#}"))?;
    let mut comments = Vec::new();
    if let Some(top) = page.top {
        // Some payloads return a pinned shell without a member/message. An
        // empty row is worse than dropping the pin; a picture-only pin still
        // has something to show.
        if !top.user.uname.trim().is_empty()
            && (!top.message.trim().is_empty()
                || !top.emote.is_empty()
                || !top.pictures.is_empty())
        {
            comments.push(comment_from(top, true));
        }
    }
    comments.extend(
        page.comments
            .into_iter()
            .map(|comment| comment_from(comment, false)),
    );
    log::line(&format!(
        "detail comments aid={aid} hot={} n={} total={} end={}",
        u8::from(hot),
        comments.len(),
        page.total,
        u8::from(page.is_end)
    ));
    Ok((comments, page.total, page.cursor, page.is_end))
}

fn load_comment_replies(
    session: &o11a1::bilibili::Session,
    aid: i64,
    root_rpid: i64,
    page: i64,
) -> Result<(Vec<CommentData>, i64, i64, bool)> {
    let runtime = runtime().ok_or_else(|| anyhow!("no runtime"))?;
    let page_data = runtime
        .block_on(session.comment_replies(aid, root_rpid, page))
        .map_err(|error| anyhow!("comment replies: {error:#}"))?;
    let replies: Vec<CommentData> = page_data
        .replies
        .into_iter()
        .map(|reply| comment_from(reply, false))
        .collect();
    log::line(&format!(
        "detail comment replies root={root_rpid} page={} n={} total={} more={}",
        page_data.page,
        replies.len(),
        page_data.total,
        u8::from(page_data.has_more)
    ));
    Ok((replies, page_data.total, page_data.page, page_data.has_more))
}

fn comment_from(comment: o11a1::bilibili::Comment, pinned: bool) -> CommentData {
    let avatar = https_media_url(&comment.user.avatar);
    let emotes: Vec<(String, String)> = comment
        .emote
        .into_iter()
        .filter(|(_, emote)| !emote.url.is_empty())
        .map(|(token, emote)| (token, https_media_url(&emote.url)))
        .collect();
    let pictures: Vec<CommentPictureData> = comment
        .pictures
        .into_iter()
        .filter(|picture| !picture.img_src.is_empty())
        .map(|picture| {
            let url = https_media_url(&picture.img_src);
            let lower = url.to_ascii_lowercase();
            CommentPictureData {
                animated: lower.contains(".gif"),
                url,
                width: picture.img_width.max(0) as u32,
                height: picture.img_height.max(0) as u32,
            }
        })
        .collect();
    CommentData {
        rpid: comment.rpid,
        user: comment.user.uname,
        message: comment.message.replace('\n', " "),
        likes: comment.like,
        ctime: comment.ctime,
        pinned,
        reply_count: comment.rcount,
        avatar_url: avatar,
        replies: comment
            .replies
            .into_iter()
            .map(|reply| comment_from(reply, false))
            .collect(),
        emotes,
        pictures,
    }
}

/// Unique avatar URLs for a page, top-level authors first, so the visible
/// comments get faces before the nested previews.
fn collect_avatar_urls(comments: &[CommentData]) -> Vec<String> {
    fn push(comment: &CommentData, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        if !comment.avatar_url.is_empty() && seen.insert(comment.avatar_url.clone()) {
            out.push(comment.avatar_url.clone());
        }
        for (_, url) in &comment.emotes {
            if !url.is_empty() && seen.insert(url.clone()) {
                out.push(url.clone());
            }
        }
        for reply in &comment.replies {
            push(reply, seen, out);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for comment in comments {
        push(comment, &mut seen, &mut out);
    }
    out
}

/// Unique comment image/GIF URLs for one page. Pictures decode on their own
/// thread because animated GIFs are much heavier than avatars.
fn collect_picture_urls(comments: &[CommentData]) -> Vec<String> {
    fn push(comment: &CommentData, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        for picture in &comment.pictures {
            if !picture.url.is_empty() && seen.insert(picture.url.clone()) {
                out.push(picture.url.clone());
            }
        }
        for reply in &comment.replies {
            push(reply, seen, out);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for comment in comments {
        push(comment, &mut seen, &mut out);
    }
    out.sort_by_key(|url| u8::from(!url.to_ascii_lowercase().contains(".gif")));
    out
}

/// Avatar/emote/image URLs are served over HTTPS; older comment members still
/// carry `http://` and fail from the native HTTP client.
fn https_media_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

/// Avatar downloads are slow and irrelevant to the comment request queue.
/// Run them on a short-lived thread so a sort switch or a reply request never
/// waits behind a dozen CDN fetches.
fn spawn_avatars(
    session: Arc<o11a1::bilibili::Session>,
    urls: Vec<String>,
    events: Sender<DetailEvent>,
) {
    if urls.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("player-avatars".into())
        .spawn(move || load_avatars(&session, urls, &events));
}

fn load_avatars(
    session: &o11a1::bilibili::Session,
    urls: Vec<String>,
    events: &Sender<DetailEvent>,
) {
    if urls.is_empty() {
        return;
    }
    let Some(runtime) = runtime() else {
        return;
    };
    log::line(&format!("detail avatars request n={}", urls.len()));
    let total = urls.len();
    let mut failures = 0usize;
    let mut loaded = Vec::new();
    for (index, url) in urls.into_iter().take(96).enumerate() {
        match runtime.block_on(session.fetch_avatar(&url)) {
            Ok(data) => {
                let id = IMAGE_ID.fetch_add(1, Ordering::Relaxed);
                loaded.push((url, image(id, data)));
                if loaded.len() >= 4 {
                    let _ = events.send(DetailEvent::Avatars(std::mem::take(&mut loaded)));
                }
            }
            Err(error) => {
                failures += 1;
                if index < 3 {
                    log::line(&format!("detail avatar failed url={url} err={error:#}"));
                }
            }
        }
    }
    log::line(&format!(
        "detail avatars loaded n={} total={total} failed={failures}",
        loaded.len()
    ));
    if !loaded.is_empty() {
        let _ = events.send(DetailEvent::Avatars(loaded));
    }
}

/// Comment pictures are downloaded and decoded (including GIF frames) on a
/// separate thread so animated images never hold up the comment list.
fn spawn_pictures(
    session: Arc<o11a1::bilibili::Session>,
    urls: Vec<String>,
    events: Sender<DetailEvent>,
) {
    if urls.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("player-comment-pictures".into())
        .spawn(move || load_pictures(session, urls, &events));
}

fn load_pictures(
    session: Arc<o11a1::bilibili::Session>,
    urls: Vec<String>,
    events: &Sender<DetailEvent>,
) {
    if urls.is_empty() {
        return;
    }
    let Some(runtime) = runtime() else {
        return;
    };
    let started = std::time::Instant::now();
    let total = urls.len();
    let cache = THUMB_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending = VecDeque::new();
    if let Ok(cache) = cache.lock() {
        for url in urls {
            if let Some(image) = cache.get(&url) {
                let _ = events.send(DetailEvent::Pictures(vec![(url.clone(), image.clone())]));
            } else {
                pending.push_back(url);
            }
        }
    } else {
        pending.extend(urls);
    }
    let queue = Arc::new(Mutex::new(pending));
    if queue.lock().map(|queue| queue.is_empty()).unwrap_or(true) {
        log::line(&format!(
            "detail comment pictures loaded all-cached total={total} ms={}",
            started.elapsed().as_millis()
        ));
        return;
    }
    let failed = Arc::new(Mutex::new(Vec::new()));
    let workers = total.min(32).max(1);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let session = session.clone();
        let queue = queue.clone();
        let failed = failed.clone();
        let events = events.clone();
        handles.push(std::thread::spawn(move || {
            loop {
                let next = queue.lock().ok().and_then(|mut queue| queue.pop_front());
                let Some(url) = next else { break };
                let started = std::time::Instant::now();
                match runtime.block_on(session.fetch_comment_thumb(&url)) {
                    Ok((rgba, width, height)) => {
                        if started.elapsed().as_millis() > 400 {
                            log::line(&format!(
                                "detail comment picture slow url={url} ms={}",
                                started.elapsed().as_millis()
                            ));
                        }
                        if width == 0 || height == 0 || rgba.is_empty() {
                            if let Ok(mut failed) = failed.lock() {
                                failed.push(url);
                            }
                            continue;
                        }
                        let id = IMAGE_ID.fetch_add(1, Ordering::Relaxed);
                        let image = MediaImageData {
                            id,
                            width,
                            height,
                            frames: Arc::new(vec![MediaFrame {
                                rgba: Arc::new(rgba),
                                delay_ms: 0,
                            }]),
                        };
                        if let Ok(mut cache) = THUMB_CACHE
                            .get_or_init(|| Mutex::new(HashMap::new()))
                            .lock()
                        {
                            if cache.len() > 512 {
                                cache.clear();
                            }
                            cache.insert(url.clone(), image.clone());
                        }
                        let _ = events.send(DetailEvent::Pictures(vec![(url, image)]));
                    }
                    Err(error) => {
                        log::line(&format!(
                            "detail comment picture failed url={url} err={error:#}"
                        ));
                        if let Ok(mut failed) = failed.lock() {
                            failed.push(url);
                        }
                    }
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    let failed = failed.lock().map(|list| list.clone()).unwrap_or_default();
    let ok = total.saturating_sub(failed.len());
    log::line(&format!(
        "detail comment pictures loaded ok={ok} total={total} failed={} ms={}",
        failed.len(),
        started.elapsed().as_millis()
    ));
    if !failed.is_empty() {
        let _ = events.send(DetailEvent::PicturesFailed(failed));
    }
}

#[cfg(test)]
mod tests {
    use super::share_fallback;

    #[test]
    fn share_fallback_puts_title_before_the_long_link() {
        assert_eq!(
            share_fallback("  标题  ", "BV1xx411c7mD", Some(7)),
            "《标题》 https://www.bilibili.com/video/BV1xx411c7mD"
        );
    }

    #[test]
    fn share_fallback_degrades_to_aid_then_title_then_link() {
        assert_eq!(
            share_fallback("标题", "", Some(7)),
            "《标题》 https://www.bilibili.com/video/av7"
        );
        assert_eq!(share_fallback("标题", "", None), "《标题》");
        assert_eq!(
            share_fallback("", "BV1xx411c7mD", None),
            "https://www.bilibili.com/video/BV1xx411c7mD"
        );
    }
}
