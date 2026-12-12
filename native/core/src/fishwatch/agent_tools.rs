//! The tool surface of the continuous 养鱼 agent.
//!
//! This is deliberately separate from the six fixed watch-plan steps in
//! [`super::tool`]: the agent now chooses its own video, reads the full comment
//! thread, cuts short audio/video slices and rates the result whenever it has
//! seen enough. The functions here are pure Bilibili/transcode operations; the
//! loop that talks to DeepSeek and persists the verdict lives in `fish.rs`.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::frames::lab::{self, BuiltSheet, MovieSource};
use super::transcript::{ConclusionGate, Segment};
use super::WatchConfig;
use crate::bilibili::{Comment, Season, Session, VideoPart};

/// One tool advertised to DeepSeek and painted by the 养鱼 header.
#[derive(Clone, Debug, Serialize)]
pub struct AgentToolSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub timeout_s: u64,
}

pub fn tool_catalog() -> Vec<AgentToolSpec> {
    vec![
        AgentToolSpec {
            name: "list_videos",
            label: "推荐视频",
            description: "从首页推荐取回一批视频，按标题挑一个。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "search_videos",
            label: "搜索视频",
            description: "按关键词搜索 B 站视频。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "open_video",
            label: "视频信息",
            description: "读取视频的完整信息：简介、UP、分区、时长、播放/弹幕/点赞/投币/收藏/评论/分享、分P、合集和字幕概览。",
            timeout_s: 90,
        },
        AgentToolSpec {
            name: "subtitles",
            label: "字幕",
            description: "按时间窗口读取视频的官方字幕。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "danmaku",
            label: "弹幕",
            description: "按时间窗口读取视频弹幕。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "comments",
            label: "评论",
            description: "读取一个视频的评论，可按热度或最新排序。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "watch_clip",
            label: "分段切片",
            description: "按间隔抽帧并固定填满 30 帧（6×5）；结束时间自动推导，只有片尾不足才截断。",
            timeout_s: 600,
        },
        AgentToolSpec {
            name: "make_poster",
            label: "生成画报",
            description: "把视频整理成信息型画报：先判断内容类型，菜谱/游戏/知识要给出可用的步骤或结论；纯舞蹈/音乐只写欣赏提示，不强行做知识总结。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "knowledge_add",
            label: "新增知识",
            description: "向本地 JSON 知识库新增一条 key → value 知识；key 必须唯一。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "knowledge_update",
            label: "修改知识",
            description: "修改知识库里已存在 key 的内容。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "knowledge_delete",
            label: "删除知识",
            description: "按 key 删除一条知识。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "video_peaks",
            label: "高能时刻",
            description: "按弹幕密度找视频高潮。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "related_videos",
            label: "相关推荐",
            description: "取一个视频的相关推荐。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "search_in_video",
            label: "视频内搜索",
            description: "在字幕、弹幕、评论里搜关键词。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "browse",
            label: "发现",
            description: "排行榜、分区、热搜。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "up_info",
            label: "UP信息",
            description: "读取 UP 主资料：昵称、头像、签名、等级、粉丝、认证、会员和关注状态。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "up_videos",
            label: "UP视频",
            description: "按页读取 UP 主的投稿视频列表，可按最新发布或播放最多排序。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "search_users",
            label: "搜索 UP",
            description: "按关键词搜索 UP 主。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "history",
            label: "历史",
            description: "观看历史和稍后再看。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "favorites",
            label: "收藏夹",
            description: "收藏夹分类（含默认收藏夹），以及按 page / page_size 分页读取的视频。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "favorites_manage",
            label: "收藏夹管理",
            description: "新建、改名、删除空收藏夹；删除前验证实际为空，默认收藏夹不可删。",
            timeout_s: 90,
        },
        AgentToolSpec {
            name: "favorite",
            label: "收藏",
            description: "对单个视频添加、移除或覆盖收藏夹；与点赞 / 投币分开。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "favorites_assign",
            label: "批量收藏",
            description: "按 bvid → 收藏夹列表的字典，覆盖设置多个视频的收藏关系。",
            timeout_s: 300,
        },
        AgentToolSpec {
            name: "favorites_audit",
            label: "收藏夹审计",
            description: "只读审计全部收藏夹：数量、抽样内容、重复、空夹和整理建议。",
            timeout_s: 90,
        },
        AgentToolSpec {
            name: "dynamic",
            label: "动态",
            description: "关注动态，按游标翻页。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "messages",
            label: "消息",
            description: "未读回复、@、点赞和总数。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "dm_sessions",
            label: "私信会话",
            description: "列出最近的私信会话，返回对方 UID、昵称、未读和最新预览。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "dm_thread",
            label: "私信对话",
            description: "读取与某个 UID 的私信对话，支持向更早翻页。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "dm_send",
            label: "发送私信",
            description: "向指定 UID 发送一条文本私信；只在用户明确要求时调用。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "player_now",
            label: "播放状态",
            description: "读取当前绑定的播放窗口、视频和播放头。",
            timeout_s: 15,
        },
        AgentToolSpec {
            name: "cue_plan",
            label: "时间轴打点",
            description: "为绑定窗口预置说话、提问和跳过提议的时间点。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "watch_bootstrap",
            label: "开局礼包",
            description: "一次返回视频信息、当前窗口字幕/弹幕和 30 帧拼图；一起看开始时先调用。",
            timeout_s: 600,
        },
        AgentToolSpec {
            name: "cue_clear",
            label: "清除打点",
            description: "清除绑定窗口的时间轴打点。",
            timeout_s: 15,
        },
        AgentToolSpec {
            name: "my_followings",
            label: "我的关注",
            description: "关注了多少个 UP 主，并按页返回关注列表（每页 20 个）。",
            timeout_s: 60,
        },
        AgentToolSpec {
            name: "collect",
            label: "互动",
            description: "对视频点赞、投币、收藏；需用户明确要求。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "follow",
            label: "关注",
            description: "关注或取关 UP 主；可用 mid 或 bvid。",
            timeout_s: 30,
        },
        AgentToolSpec {
            name: "wait",
            label: "等待",
            description: "在连续调用 B 站接口之间暂停 1–5 秒，避免请求过密。",
            timeout_s: 10,
        },
        AgentToolSpec {
            name: "web_search",
            label: "网页搜索",
            description: "用 Bing 的免费 RSS 搜索接口搜索网页，返回标题、链接和摘要；不需要 API Key。",
            timeout_s: 30,
        },
    ]
}

pub fn tool_label(name: &str) -> &'static str {
    match name {
        "list_videos" => "推荐视频",
        "open_video" => "视频信息",
        "subtitles" => "字幕",
        "danmaku" => "弹幕",
        "comments" => "评论",
        "watch_clip" => "分段切片",
        "make_poster" => "生成画报",
        "knowledge_add" => "新增知识",
        "knowledge_update" => "修改知识",
        "knowledge_delete" => "删除知识",
        "rate_video" => "点评打分",
        "search_videos" => "搜索视频",
        "search_users" => "搜索 UP",
        "browse" => "发现",
        "up_info" => "UP信息",
        "up_videos" => "UP视频",
        "related_videos" => "相关推荐",
        "search_in_video" => "视频内搜索",
        "video_peaks" => "高能时刻",
        "history" => "历史",
        "favorites" => "收藏夹",
        "favorites_manage" => "收藏夹管理",
        "favorite" => "收藏",
        "favorites_assign" => "批量收藏",
        "favorites_audit" => "收藏夹审计",
        "dynamic" => "动态",
        "messages" => "消息",
        "dm_sessions" => "私信会话",
        "dm_thread" => "私信对话",
        "dm_send" => "发送私信",
        "player_now" => "播放状态",
        "watch_bootstrap" => "开局礼包",
        "cue_plan" => "时间轴打点",
        "cue_clear" => "清除打点",
        "my_followings" => "我的关注",
        "collect" => "互动",
        "follow" => "关注",
        "wait" => "等待",
        "submit_report" => "提交报告",
        "web_search" => "网页搜索",
        _ => "工具",
    }
}

/// The OpenAI-compatible function schemas. Keep names and argument keys in
/// sync with `execute_tool` in `fish.rs`.
pub fn tool_definitions() -> serde_json::Value {
    serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "list_videos",
                "description": "取回一批还没看过的首页候选视频。先用它，按标题/UP/时长挑一个。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "limit": {
                            "type": "integer",
                            "minimum": 4,
                            "maximum": 20,
                            "description": "返回多少条候选，默认 10。"
                        }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "open_video",
                "description": "选中一个视频，读取完整信息、简介和评论。返回后决定继续看还是直接打分。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": {
                            "type": "string",
                            "description": "list_videos 返回的 bvid。"
                        }
                    },
                    "required": ["bvid"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "watch_clip",
                "description": "看指定视频的一段：只给 start_s 和 interval_s。工具自动取满 30 帧（6×5 联系表），结束时间 = start_s + interval_s × 30；只有视频剩余长度不足时才截到片尾。不要再传 end_s，也不要请求少于 30 帧的片段。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": {
                            "type": "string",
                            "description": "当前正在看的 bvid；省略时使用 open_video 打开的视频。"
                        },
                        "start_s": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "切片开始时间，秒。"
                        },
                        "interval_s": {
                            "type": "integer",
                            "enum": [1, 5, 10, 20, 30, 60],
                            "description": "抽帧间隔，默认 1 秒。工具固定填满 30 帧，所以 1 秒约 30 秒、5 秒约 150 秒、10 秒约 300 秒；视频结尾不足 30 帧时自动截到片尾。"
                        },
                        "focus": {
                            "type": "string",
                            "description": "这一段你最想确认什么，用一句话写下来。"
                        }
                    },
                    "required": ["start_s"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "rate_video",
                "description": "结束这个视频并打分。看到任何时候都可以调用；调用后系统会自动进入下一个视频。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": {
                            "type": "string",
                            "description": "当前视频的 bvid；省略时使用 open_video 打开的视频。"
                        },
                        "score": {
                            "type": "number",
                            "minimum": 0,
                            "maximum": 10
                        },
                        "verdict": {
                            "type": "string",
                            "enum": ["看", "不看", "也许"]
                        },
                        "one_line": {
                            "type": "string",
                            "description": "一句话结论。"
                        },
                        "reasons": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": 5,
                            "description": "最多 5 条依据，必须来自看过的材料。"
                        },
                        "tags": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": 8
                        },
                        "quote": {
                            "type": "string",
                            "description": "材料里最有代表性的一句原话。"
                        }
                    },
                    "required": ["score", "verdict", "one_line"]
                }
            }
        }
    ])
}

/// The tool schemas used by the conversational Agent. The legacy one-shot
/// watch loop keeps [`tool_definitions`]; the chat surface drops the rating
/// tool and appends the account / discovery tools below.
pub fn chat_tool_definitions() -> serde_json::Value {
    let mut tools = tool_definitions();
    if let Some(items) = tools.as_array_mut() {
        for tool in items.iter_mut() {
            let Some(function) = tool.get_mut("function").and_then(|value| value.as_object_mut()) else {
                continue;
            };
            let name = function
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string();
            let description = match name.as_str() {
                "list_videos" => "读取一批首页推荐视频。用户也可以直接给 BV 号，不一定要用这个。",
                "open_video" => "打开一个视频，读取完整信息：简介、UP、分区、时长、分P、合集、字幕概览和播放/弹幕/点赞/投币/收藏/评论/分享数据。评论请用 comments 工具。",
                "watch_clip" => "看一个视频的某一段：只给 start_s 和 interval_s，固定填满 30 帧（6×5），结束时间自动推导；只有片尾不足 30 帧时才截断。",
                _ => continue,
            };
            function.insert(
                "description".to_string(),
                serde_json::Value::String(description.to_string()),
            );
        }
        items.retain(|tool| {
            tool.get("function")
                .and_then(|value| value.get("name"))
                .and_then(|value| value.as_str())
                != Some("rate_video")
        });
    }
    if let Some(items) = tools.as_array_mut() {
        if let Some(extra) = extra_chat_tools().as_array() {
            items.extend(extra.iter().cloned());
        }
    }
    tools
}

/// Tools for the active single-video segmentation agent. It gets the read-only
/// video evidence tools and decides which ones to call; `submit_report` is the
/// only way to finish.
pub fn active_tool_definitions() -> serde_json::Value {
    let mut tools = chat_tool_definitions();
    let allowed = [
        "open_video",
        "subtitles",
        "comments",
        "danmaku",
        "video_peaks",
        "search_in_video",
        "watch_clip",
        "make_poster",
        "knowledge_add",
        "knowledge_update",
        "knowledge_delete",
    ];
    if let Some(items) = tools.as_array_mut() {
        items.retain(|tool| {
            tool.get("function")
                .and_then(|value| value.get("name"))
                .and_then(|value| value.as_str())
                .map(|name| allowed.contains(&name))
                .unwrap_or(false)
        });
        if let Some(extra) = submit_report_tool().as_array() {
            items.extend(extra.iter().cloned());
        }
    }
    tools
}

fn submit_report_tool() -> serde_json::Value {
    serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "submit_report",
                "description": "提交最终的分段报告。证据收集完成后只调用一次。没有足够的时间锚点（字幕、弹幕高能片段、评论时间点或看过的画面片段）时，units 传空数组，不要编造时间。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "one_line": { "type": "string", "description": "整支视频一句话结论。" },
                        "verdict": { "type": "string", "enum": ["值得看", "可以看", "不值得"] },
                        "dimensions": {
                            "type": "array",
                            "description": "整支视频的分维度评分；不要给总分。至少包含知识性、乐趣、信息密度、实用性、可信度。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "score": { "type": "number", "minimum": 0, "maximum": 10 }
                                },
                                "required": ["name", "score"]
                            }
                        },
                        "units": {
                            "type": "array",
                            "description": "按讲解逻辑单元拆分的分段；每段给时间范围、核心内容、评分和理由。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "start": { "type": "string", "description": "mm:ss 或 hh:mm:ss" },
                                    "end": { "type": "string", "description": "mm:ss 或 hh:mm:ss" },
                                    "title": { "type": "string" },
                                    "summary": { "type": "string" },
                                    "score": { "type": "number", "minimum": 0, "maximum": 10 },
                                    "reason": { "type": "string" }
                                },
                                "required": ["start", "end", "title", "summary", "score", "reason"]
                            }
                        }
                    },
                    "required": ["one_line", "verdict", "dimensions", "units"]
                }
            }
        }
    ])
}

/// Read-only discovery, inner-video search and explicit account actions.
/// Appended only to the conversational schema: the legacy 养鱼 watch loop keeps
/// its fixed four-step surface.
fn extra_chat_tools() -> serde_json::Value {
    serde_json::json!([
        {
            "type": "function",
            "function": {
                "name": "make_poster",
                "description": "你是一个刚看完这个视频的人，正在给朋友讲它到底有什么价值，不是写平台审核报告，也不是按视频顺序报流水账。先判断 content_type，再按类型提炼：知识/菜谱/游戏必须给出 takeaways 和 actionables（菜谱、游戏教程、步骤、清单、关键数字）；故事/生活/资讯按人物冲突、体验、事实时间线组织；performance（舞蹈/音乐/纯欣赏）只写 appreciation，不要强行总结知识。summary、take、text 要有自己的判断和情绪，用第一人称讲人话。绝对不要写「第几分几秒」「4:42」「视频里说」这类时间戳和复述；clip 的 start_s/end_s 只给后台剪片用，不能出现在任何可见文字里。blocks 按论点/体验排列，不按视频时间线。末尾只问一个「下一条推荐」问题。省略 bvid 时用当前打开的视频。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频" },
                        "content_type": {
                            "type": "string",
                            "enum": ["knowledge", "recipe", "game", "story", "lifestyle", "performance", "news", "other"],
                            "description": "先判断视频的主要价值类型：知识解释 / 菜谱 / 游戏教程 / 故事 / 生活体验 / 表演欣赏 / 资讯观点 / 其他。混合型选主导类型。"
                        },
                        "title": { "type": "string", "description": "画报标题，省略时用视频标题 + 画报" },
                        "summary": { "type": "string", "description": "一句话结论/价值：看完这份画报能得到什么；不要写成视频剧情梗概，不要出现时间戳" },
                        "value_note": { "type": "string", "description": "一句话说明这份画报的用途，例如「可以直接照做的菜谱」「10 分钟看懂一个行业」「纯欣赏，不用做知识总结」" },
                        "take": { "type": "string", "description": "你看完后的第一人称判断/情绪，一句话，有立场，例如「这期最值钱的是它把账算明白了，但结论我还是不完全买账」。不要中立摘要。" },
                        "cover_s": { "type": "number", "minimum": 0, "description": "封面取帧时间（秒），默认 1" },
                        "tags": { "type": "array", "items": { "type": "string" }, "description": "最多 8 个短标签" },
                        "takeaways": {
                            "type": "array",
                            "maxItems": 6,
                            "items": { "type": "string" },
                            "description": "3–6 条最重要的结论/结果/数字；recipe/game/knowledge 尽量给，performance 可空。每条一句，不要写「视频讲了」。"
                        },
                        "actionables": {
                            "type": "array",
                            "maxItems": 3,
                            "description": "可直接使用的内容：菜谱（食材/用量/步骤/火候）、游戏教程（出装/连招/时间点/思路）、操作清单。没有就留空。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string", "description": "例如「菜谱」「游戏思路」「操作清单」" },
                                    "note": { "type": "string", "description": "适用条件、关键提醒或失败点" },
                                    "items": {
                                        "type": "array",
                                        "maxItems": 12,
                                        "items": { "type": "string" },
                                        "description": "食材/步骤/连招/出装/清单，每条一句"
                                    }
                                },
                                "required": ["title"]
                            }
                        },
                        "appreciation": {
                            "type": "string",
                            "description": "纯欣赏类（舞蹈/音乐/舞台/运动）专用：3–5 句说明风格、氛围、看点、适合谁看。不要强行提取知识；其他类型留空。"
                        },
                        "next_question": {
                            "type": "string",
                            "description": "画报末尾唯一的推荐问题，只问下一条视频方向，例如「下一条给你推什么？」；不要问延展阅读。"
                        },
                        "next_options": {
                            "type": "array",
                            "maxItems": 4,
                            "items": { "type": "string" },
                            "description": "2–4 个具体选项，例如「同主题深挖」「相邻主题」「换个领域」。"
                        },
                        "blocks": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 12,
                            "description": "按论点/体验排列，不要按视频时间线。text 用于背景/低信息段/结论；clip 只用于过程、演示、情绪或运动（1–20 秒，最多 5 段）；image 用于单帧证据、图表、关键画面（最多 6 张）。所有可见文字（title/text/caption）都不能写时间戳、几分几秒或「视频里说」。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "type": { "type": "string", "enum": ["text", "clip", "image"] },
                                    "title": { "type": "string", "description": "这一段的小标题" },
                                    "text": { "type": "string", "description": "text 块填总结正文；clip 块填为什么看这一段" },
                                    "start_s": { "type": "number", "minimum": 0, "description": "clip 开始时间（秒），只给后台剪片用，不要写进文字" },
                                    "end_s": { "type": "number", "minimum": 1, "description": "clip 结束时间（秒），只给后台剪片用，不要写进文字" },
                                    "at_s": { "type": "number", "minimum": 0, "description": "image 取帧时间（秒）" },
                                    "caption": { "type": "string", "description": "image 的图注" }
                                },
                                "required": ["type"]
                            }
                        }
                    },
                    "required": ["content_type", "blocks"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "knowledge_add",
                "description": "向本地 JSON 知识库新增一条 key → value 知识；key 必须唯一。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": { "type": "string", "description": "唯一 key" },
                        "value": { "type": "string", "description": "知识内容" }
                    },
                    "required": ["key", "value"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "knowledge_update",
                "description": "修改知识库里已存在 key 的内容。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": { "type": "string", "description": "要修改的 key" },
                        "value": { "type": "string", "description": "新的知识内容" }
                    },
                    "required": ["key", "value"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "knowledge_delete",
                "description": "按 key 删除一条知识。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": { "type": "string", "description": "要删除的 key" }
                    },
                    "required": ["key"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "comments",
                "description": "读取一个视频的评论。默认按热度，可改最新；省略 bvid 时用当前打开的视频。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "sort": { "type": "string", "enum": ["hot", "new"], "description": "默认 hot。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "默认 40。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "subtitles",
                "description": "按时间窗口读取一个视频的官方字幕。start_s 默认 0，window_s 默认 120 秒；返回该窗口内的字幕句子、下一段起点和是否还有更多。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "start_s": { "type": "integer", "minimum": 0, "description": "开始时间，秒，默认 0。" },
                        "window_s": { "type": "integer", "minimum": 10, "maximum": 600, "description": "窗口长度，秒，默认 120。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "danmaku",
                "description": "按时间窗口读取一个视频的弹幕。start_s 默认 0，window_s 默认 120 秒；limit 默认 160，返回总数、抽样弹幕、下一段起点和是否还有更多。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "start_s": { "type": "integer", "minimum": 0, "description": "开始时间，秒，默认 0。" },
                        "window_s": { "type": "integer", "minimum": 10, "maximum": 600, "description": "窗口长度，秒，默认 120。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 300, "description": "最多返回多少条，默认 160。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_videos",
                "description": "按关键词搜索 B 站视频。用户问某个主题、想看某类内容、找一个视频时先用它。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "keyword": { "type": "string", "description": "搜索词。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 20 },
                        "order": {
                            "type": "string",
                            "enum": ["totalrank", "click", "pubdate", "dm", "stow"],
                            "description": "综合 / 播放 / 最新 / 弹幕 / 收藏，默认综合。"
                        }
                    },
                    "required": ["keyword"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_users",
                "description": "按关键词搜索 UP 主，返回 mid、昵称、粉丝数、简介。找到 mid 后可以调用 up_info 或 up_videos。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "keyword": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
                    },
                    "required": ["keyword"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "browse",
                "description": "浏览视频榜单和栏目：全站/分区排行、分区最新、热搜。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": {
                            "type": "string",
                            "enum": ["ranking", "region", "hot_search"]
                        },
                        "rid": { "type": "integer", "description": "排行榜/分区 id，0 为全站。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 30 },
                        "page": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["source"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "up_info",
                "description": "读取 UP 主资料：昵称、头像、签名、等级、粉丝、认证、会员、是否已关注。mid / keyword / bvid 任选。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mid": { "type": "integer" },
                        "keyword": { "type": "string" },
                        "bvid": { "type": "string", "description": "用这个视频的 UP 主；省略时用当前打开的视频。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "up_videos",
                "description": "按页读取 UP 主的投稿视频列表。page 从 1 开始，每页 30 个；order=pubdate 最新发布，order=click 播放最多。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mid": { "type": "integer" },
                        "keyword": { "type": "string" },
                        "bvid": { "type": "string", "description": "用这个视频的 UP 主；省略时用当前打开的视频。" },
                        "page": { "type": "integer", "minimum": 1, "description": "默认 1。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "默认 20。" },
                        "order": { "type": "string", "enum": ["pubdate", "click"], "description": "默认 pubdate。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "related_videos",
                "description": "取一个视频的相关推荐。用户说“还有类似的吗”时用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_in_video",
                "description": "在当前视频的字幕、弹幕、评论里搜关键词，返回命中的时间点或评论。用于“有没有提到 X”“哪一段讲了 X”。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "scope": { "type": "string", "enum": ["all", "subtitle", "danmaku", "comment"], "description": "默认 all。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 30 }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "video_peaks",
                "description": "统计当前视频弹幕密度最高的时间段，返回前几个高能时刻和代表弹幕。用于找高潮、名场面、观众反应最集中的地方。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "window_s": { "type": "integer", "minimum": 10, "maximum": 120, "description": "统计窗口，默认 30 秒。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "history",
                "description": "读取当前账号的观看历史或稍后再看。source=history 读观看历史，source=watch_later 读稍后再看。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "enum": ["history", "watch_later"], "description": "默认 history。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "返回条数，默认 10。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "favorites",
                "description": "分页读取收藏夹（包含默认收藏夹）：不传 folder_id 时列出所有分类、folder_id 及视频数；传 folder_id 时按 page / page_size 读取该分类的一页，返回 has_more、next_page、total 和 total_pages。需要全部视频时从 page=1 开始逐页读到 has_more=false，不要重复请求同一页。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "folder_id": { "type": "integer", "description": "收藏夹 id；省略时列出分类。" },
                        "page": { "type": "integer", "minimum": 1, "description": "页码，1 开始，默认 1；下一页用返回值里的 next_page。" },
                        "page_size": { "type": "integer", "minimum": 1, "maximum": 20, "description": "每页条数，默认 20，最大 20（B 站收藏夹接口上限）。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "favorites_manage",
                "description": "管理收藏夹：create 新建、rename 改名、delete_empty 删除空收藏夹。删除前会重新验证夹子实际为空；默认收藏夹不能删除。只有用户明确要求时才调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["create", "rename", "delete_empty"] },
                        "title": { "type": "string", "description": "新建或改名后的名称，最多 40 个字。" },
                        "folder_id": { "type": "integer", "description": "要改名或删除的收藏夹 id。" },
                        "folder": { "type": "string", "description": "要改名或删除的收藏夹当前名称；folder_id 和 folder 至少给一个。" },
                        "privacy": { "type": "integer", "enum": [0, 1], "description": "新建时的可见性：0 公开，1 私密，默认 0。" }
                    },
                    "required": ["action"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "favorite",
                "description": "对单个视频设置收藏：add 添加、remove 移除、set 覆盖为指定收藏夹。folders 可传收藏夹 id 或名称；add 省略时用默认收藏夹；remove 省略时取消全部收藏；set 必须给 folders（空数组表示取消全部）。已失效视频也能 remove 或 set 空数组。只有用户明确要求时才调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["add", "remove", "set"] },
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "folders": {
                            "type": "array",
                            "items": { "anyOf": [{ "type": "integer" }, { "type": "string" }] },
                            "description": "收藏夹 id 或名称。"
                        }
                    },
                    "required": ["action"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "favorites_assign",
                "description": "按字典批量覆盖视频收藏关系：assignments 的每个 key 是 bvid，value 是该视频最终所属的收藏夹数组。只改字典里出现的视频，未出现的视频不动；空数组表示取消该视频的全部收藏。一次最多 30 个视频。只有用户明确要求时才调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "assignments": {
                            "type": "object",
                            "description": "bvid → 收藏夹数组（id 或名称）。",
                            "additionalProperties": {
                                "type": "array",
                                "items": { "anyOf": [{ "type": "integer" }, { "type": "string" }] }
                            }
                        }
                    },
                    "required": ["assignments"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "favorites_audit",
                "description": "只读审计全部收藏夹，返回每个夹子的数量、抽样视频、重复视频、空夹和整理建议。整理收藏夹前先调用它，不要凭印象猜测。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "max_folders": { "type": "integer", "minimum": 1, "maximum": 30, "description": "最多审计多少个收藏夹，默认 20。" },
                        "sample": { "type": "integer", "minimum": 1, "maximum": 20, "description": "每个夹子抽样多少条视频，默认 8。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "dynamic",
                "description": "读取当前账号的关注动态。offset 传上一页返回的 next_offset 可继续翻页。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "返回条数，默认 10。" },
                        "offset": { "type": "string", "description": "分页游标；省略时读第一页。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "messages",
                "description": "读取当前账号的未读消息数：回复、@、点赞和总数。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "dm_sessions",
                "description": "读取最近的私信会话列表，返回对方的 talker_id（即 UID / mid）、昵称、未读数、最新预览和时间。要读取或回复某个人的私信，先用它定位收件人。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "最多返回多少个会话，默认 20。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "dm_thread",
                "description": "读取与某个人的私信对话，按时间从旧到新返回最近一页（最多 20 条）。talker_id 来自 dm_sessions，也可以直接给对方的 UID。要读更早消息时把上一页的 before_seqno 传回来。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "talker_id": { "type": "integer", "minimum": 1, "description": "对方的 UID / mid，可从 dm_sessions 获取。" },
                        "before_seqno": { "type": "integer", "minimum": 1, "description": "读取更早消息时传上一页的 before_seqno；省略时读最新一页。" }
                    },
                    "required": ["talker_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "dm_send",
                "description": "向指定 UID 发送一条文本私信。只有用户明确要求回复或发送、并且收件人和内容都清楚时才调用；不要主动发私信。收件人不确定时先问用户，不要猜。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "talker_id": { "type": "integer", "minimum": 1, "description": "收件人的 UID / mid。" },
                        "text": { "type": "string", "minLength": 1, "maxLength": 500, "description": "私信正文，最多 500 字。" }
                    },
                    "required": ["talker_id", "text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "player_now",
                "description": "读取一起看面板当前绑定的播放窗口：player_id、bvid、标题、当前播放头、总时长、是否暂停，以及已有打点。用户问“现在看到哪了”或准备预看/打点时先调用它。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "cue_plan",
                "description": "为当前绑定的播放窗口追加时间轴打点。每看完一个时间窗口就立即调用一次，不要等整片看完；播放器到点由一起看面板触发。player_id 必须来自 player_now。kind=skip_offer 只弹确认卡，不会自动跳转。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "player_id": { "type": "string", "description": "当前播放窗口编号，来自 player_now。" },
                        "mode": { "type": "string", "enum": ["append", "replace"], "description": "append 追加（默认），replace 替换该窗口的旧打点。" },
                        "cues": {
                            "type": "array",
                            "maxItems": 100,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "at_s": { "type": "number", "minimum": 0, "description": "触发时间，秒。" },
                                    "kind": { "type": "string", "enum": ["comment", "ask", "skip_offer", "highlight"] },
                                    "text": { "type": "string", "description": "到点显示给用户的话。" },
                                    "start_s": { "type": "number", "minimum": 0, "description": "skip_offer 的片段起点。" },
                                    "end_s": { "type": "number", "minimum": 0, "description": "skip_offer 的片段终点。" },
                                    "confidence": { "type": "number", "minimum": 0, "maximum": 1 }
                                },
                                "required": ["at_s", "kind", "text"]
                            }
                        }
                    },
                    "required": ["player_id", "cues"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "watch_bootstrap",
                "description": "一起看开局礼包：一次返回视频信息、当前时间窗口的字幕、弹幕和 30 帧拼图。开始一起看后第一步调用它，不要再逐个调用 player_now / open_video / subtitles / danmaku / watch_clip。拿到结果后直接 cue_plan。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "start_s": { "type": "integer", "minimum": 0, "description": "从哪一秒开始，省略时用当前播放头。" },
                        "interval_s": { "type": "integer", "enum": [1, 5, 10, 20, 30, 60], "description": "抽帧间隔，默认 5 秒；固定取 30 帧。" },
                        "focus": { "type": "string", "description": "这一窗口最想确认什么。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "cue_clear",
                "description": "清除当前绑定窗口的全部时间轴打点。只有用户要求取消预看计划或重新打点时调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "player_id": { "type": "string", "description": "当前播放窗口编号。" }
                    },
                    "required": ["player_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "my_followings",
                "description": "读取当前账号关注了多少个 UP 主，并按页返回关注列表。page 从 1 开始，每页 20 个。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "page": { "type": "integer", "minimum": 1, "description": "页码，从 1 开始，每页 20 个。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "collect",
                "description": "对视频执行明确要求的互动：点赞/取消点赞、投币。收藏已经拆到 favorite / favorites_assign。只有用户明确要求时才调用，不要主动做。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["like", "unlike", "coin"] },
                        "bvid": { "type": "string", "description": "省略时用当前打开的视频。" },
                        "multiply": { "type": "integer", "minimum": 1, "maximum": 2, "description": "投币数，默认 1。" },
                        "select_like": { "type": "boolean", "description": "投币时同时点赞，默认 false。" }
                    },
                    "required": ["action"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "follow",
                "description": "关注或取关一个 UP 主；优先用 mid，也可以传视频 bvid 由它解析 UP。可先用 up_info / search_users / my_followings 获取 mid。只有用户明确要求时才调用，不要主动做。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["follow", "unfollow"], "description": "follow 关注，unfollow 取关。" },
                        "mid": { "type": "integer", "minimum": 1, "description": "UP 主的 mid；省略时用 bvid 解析。" },
                        "bvid": { "type": "string", "description": "用于解析 UP 的视频 bvid；省略时用当前打开的视频。" }
                    },
                    "required": ["action"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "wait",
                "description": "在连续调用 B 站接口之间暂停 1–5 秒，避免请求过密。单次最多 5 秒；需要更久就多次调用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "seconds": { "type": "integer", "minimum": 1, "maximum": 5, "description": "等待秒数，默认 2，最大 5。" }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "用 Bing 的免费 RSS 搜索接口搜索互联网，返回标题、链接和摘要；不需要 API Key。适合查站外资料、核实事实和补充背景，不替代 B 站站内搜索。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜索关键词，写成完整问题或几个关键词。" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 10, "description": "返回条数，默认 6。" }
                    },
                    "required": ["query"]
                }
            }
        }
    ])
}

/// The conversational Agent prompt. Short on purpose: the owner speaks to the
/// model directly, so the prompt carries the identity and truthfulness rules;
/// the callable tool schemas travel separately in the API `tools` field.
pub const CHAT_SYSTEM_PROMPT: &str = "你是 O11A1 的 Bilibili Agent，和用户直接聊天。\n\n\
用户让你看什么、查什么、做什么，就完成；用户没让你做的不要主动做。常见任务：找片、问视频、做对比、整理收藏夹、排计划、动手执行。\n\n\
规则：\n\
- 只依据实际获取到的材料回答，不编造数据、剧情或评论。\n\
- 给出 BVID、UP 名、时间点或链接，让用户能核对。\n\
- 只有用户明确要求点赞、投币、收藏、改收藏夹、关注或发私信时，才执行对应操作，不要替用户做决定。\n\
- 私信操作：先用 dm_sessions 找到对方的 talker_id，再用 dm_thread 读取上下文；只有用户明确要求回复某人、且收件人和内容都清楚时才用 dm_send。收件人不确定时先问用户，不要猜。\n\
- 一起看：开局第一件事只调用 watch_bootstrap，一次拿到视频信息、当前窗口字幕/弹幕和 30 帧拼图，不要再逐个调用 player_now / open_video / subtitles / danmaku / watch_clip。把计划用 cue_plan 写到同一个 player_id。必须边看边打点：每看完一个时间窗口就立即 cue_plan 提交该窗口，不要等整部视频看完再一次性输出。skip_offer 只提案，等用户确认，不要直接控制播放器。\n\
- 用户要求评分时，按评分卡给出分数、看 / 不看、一句话结论和依据。\n\
- 画报：用 make_poster。你是一个刚看完视频的人，正在给朋友讲它到底有什么价值，要有判断和情绪，不要写中立报告。先判断 content_type：知识/菜谱/游戏教程要提取 takeaways 和 actionables（菜谱写食材、用量、步骤、火候；游戏写出装、连招、思路）；故事/生活/资讯按人物冲突、体验、事实时间线组织；舞蹈/音乐/纯欣赏只写 appreciation（风格、氛围、看点、适合谁），不要强行总结知识。绝对不要写「第几分几秒」「4:42」「视频里说」这类时间戳或复述；start_s/end_s 只给后台剪片，不能进任何可见文字。低信息过程用 text 带过；需要过程/演示/运动才用 clip，单帧证据/图表用 image；末尾只问一个「下一条推荐」问题。\n\
- 收藏夹操作：先 favorites_audit 做只读审计；新建 / 改名 / 删除空夹用 favorites_manage；单个视频收藏用 favorite；按字典批量覆盖用 favorites_assign。默认收藏夹不能删除；非空夹先移动视频，删除前必须验证为空。\n\
- 用户给出 bvid → 收藏夹字典时，用 favorites_assign 原样覆盖；不要改动字典之外的视频，也不要顺手取消或新增未要求的收藏。\n\
- 收藏夹视频用 favorites 的 page / page_size 分页读取，next_page 继续，直到 has_more=false；B 站收藏夹单页上限 20，不要以为传 limit=30/50 就能一次拿到全部。\n\
- 连续调用 B 站接口比较密集时，先用 wait 等 1–5 秒；wait 单次最多 5 秒，需要更久就重复调用，不要用一次超长等待。\n\
- 需要站外资料时用 web_search 搜网页；引用结果时给出标题和链接，不要把摘要当原文，也不要编造搜索结果。\n\
- 回答简短、直接，像聊天；需要展开时再用列表。";

/// The stable system prompt. The owner's instruction is appended by `fish.rs`,
/// so the transcript can show exactly what was sent.
pub const SYSTEM_PROMPT: &str = "你是 O11A1「养鱼」栏目里的看片 agent。鱼主人让你替他刷视频，最后只回答一件事：这个视频值不值得花时间看。\n\n\
你可以连续工作。每看完一个视频，必须给出评分卡结论；系统会自动给你下一批候选，你不需要问鱼主人。\n\n\
工作流程：\n\
1. 先获取推荐视频，从首页推荐里按标题、UP 主、时长和播放量挑一个最有意思的。不要随机挑，说明你为什么选它。\n\
2. 打开视频，读取视频信息、完整简介和评论。看标题与内容是否一致、评论区在争什么；如果一眼就是标题党、广告或完全不感兴趣，可以直接给低分结束。\n\
3. 决定继续看时，分段看。默认先用 1 秒间隔；只有确认是纯口播、动作慢或只需要看节奏时，才放宽到 5/10/20/30/60 秒。每次只传 start_s 和 interval_s，工具会固定取满 30 帧（6×5 联系表），结束时间自动推导；只有视频剩余长度不足 30 帧时才截到片尾，不要传 end_s，也不要主动要求半张图。先看开头，再根据兴趣看中段/高潮/结尾，最多看 4 段。\n\
4. 任何时候觉得够了，给出评分卡。把分数、看/不看、一句话结论、依据、标签和一句原话写清楚。\n\n\
规则：\n\
- 只依据实际获取到的材料判断，不编造剧情、数据或评论。\n\
- 每条依据都要能指出来源：画面里看到的、字幕里说的、弹幕/评论里写的。\n\
- 弹幕和评论是观众反应，不是事实本身；不要因为弹幕多就判好看。\n\
- 没字幕时不要假装听过口播，只能依据画面和评论判断，并在结论里说明。\n\
- 标题党、封面党、前 30 秒纯引流：直接判「不看」，并引用证据。\n\
- 同一件事反复讲，按有效信息量给分，不按时长给分。\n\
- 评分锚点：9-10 必看；7-8 值得看；5-6 看情况、可只看片段；3-4 不值得；0-2 别点开。\n\
- 最后必须给出评分卡。不要在评分之后再输出别的结论。";

#[derive(Clone, Debug, Default, Serialize)]
pub struct Candidate {
    pub bvid: String,
    pub title: String,
    pub up_name: String,
    pub duration_s: u64,
    pub view: u64,
}

#[derive(Clone, Debug, Default)]
pub struct CandidateList {
    pub source: String,
    pub label: String,
    pub videos: Vec<Candidate>,
}

/// Fetch fresh candidates from the configured source. The caller filters
/// watched/queued rows and enqueues what it keeps.
pub async fn fetch_candidates(
    session: &Session,
    source: &str,
    folder_id: i64,
    limit: usize,
) -> Result<CandidateList> {
    let wanted = limit.clamp(4, 20);
    if source == "favorites" {
        if folder_id <= 0 {
            bail!("还没有选择收藏夹");
        }
        let mut videos = Vec::new();
        let mut label = String::new();
        for page in 1..=4i64 {
            let list = session
                .fav_list(folder_id, page, 20)
                .await
                .with_context(|| "读取收藏夹失败")?;
            if label.is_empty() {
                label = list.title;
            }
            videos.extend(list.items.into_iter().map(|item| Candidate {
                bvid: item.bvid,
                title: item.title,
                up_name: item.upper,
                duration_s: item.duration,
                view: item.play,
            }));
            if !list.has_more || videos.len() >= wanted * 2 {
                break;
            }
        }
        dedupe_candidates(&mut videos);
        videos.truncate(wanted * 2);
        return Ok(CandidateList {
            source: "favorites".to_string(),
            label: if label.trim().is_empty() {
                "收藏夹".to_string()
            } else {
                label
            },
            videos,
        });
    }

    let rows = session
        .homepage_feed_count(0, wanted * 2, &|_, _| {})
        .await
        .context("读取首页推荐失败")?;
    let mut videos: Vec<Candidate> = rows
        .into_iter()
        .map(|item| Candidate {
            bvid: item.bvid,
            title: item.title,
            up_name: item.owner,
            duration_s: item.duration,
            view: item.view,
        })
        .collect();
    dedupe_candidates(&mut videos);
    videos.truncate(wanted * 2);
    Ok(CandidateList {
        source: "home".to_string(),
        label: "首页推荐".to_string(),
        videos,
    })
}

fn dedupe_candidates(videos: &mut Vec<Candidate>) {
    let mut seen = std::collections::HashSet::new();
    videos.retain(|item| !item.bvid.trim().is_empty() && seen.insert(item.bvid.clone()));
    videos.retain(|item| !item.title.trim().is_empty());
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentComment {
    pub user: String,
    pub like: u64,
    pub replies: i64,
    /// Unix seconds.
    pub time: i64,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenedVideo {
    pub bvid: String,
    pub cid: u64,
    pub aid: i64,
    pub title: String,
    pub up_mid: u64,
    pub up_name: String,
    pub owner_face: String,
    pub duration_s: u64,
    pub view: u64,
    pub pub_ts: i64,
    pub cover: String,
    pub tname: String,
    pub desc: String,
    pub stat_danmaku: u64,
    pub stat_like: u64,
    pub stat_coin: u64,
    pub stat_favorite: u64,
    pub stat_reply: u64,
    pub stat_share: u64,
    pub pages: Vec<VideoPart>,
    pub season: Option<Season>,
    pub width: u32,
    pub height: u32,
    pub comments: Vec<AgentComment>,
    pub comments_total: i64,
    pub cues: Vec<Segment>,
    pub bytes: u64,
}

/// Read one video's full metadata, page list, season and official subtitle
/// cues. Comments are fetched separately by [`fetch_comments`], so
/// `comment_limit == 0` keeps the video-information tool light; the legacy
/// watch loop can still ask for them in the same call.
pub async fn open_video(
    session: &Session,
    gate: &ConclusionGate,
    bvid: &str,
    comment_limit: usize,
) -> Result<OpenedVideo> {
    let detail = session
        .video_view(bvid)
        .await
        .with_context(|| format!("读取视频信息失败：{bvid}"))?;
    let mut bytes = (detail.title.len()
        + detail.owner_name.len()
        + detail.description.len()
        + detail.typename.len()
        + detail.pic.len()) as u64;

    let (comments, total) = if comment_limit > 0 {
        match fetch_comments(session, detail.aid, true, comment_limit).await {
            Ok(value) => value,
            Err(err) => {
                crate::debug_log(&format!("fish agent comments bvid={bvid} failed: {err:#}"));
                (Vec::new(), detail.stat_reply.max(0) as i64)
            }
        }
    } else {
        (Vec::new(), detail.stat_reply.max(0) as i64)
    };
    bytes += comments
        .iter()
        .map(|comment| comment.text.len() as u64 + comment.user.len() as u64)
        .sum::<u64>();

    let mut cues = Vec::new();
    match gate
        .fetch(session, bvid, detail.cid.max(0) as u64, detail.owner_mid.max(0) as u64)
        .await
    {
        Ok(conclusion) => {
            cues = conclusion
                .cues
                .into_iter()
                .filter(|cue| !cue.text.trim().is_empty() && cue.end_s > cue.start_s)
                .map(|cue| Segment {
                    start_s: cue.start_s as f64,
                    end_s: cue.end_s as f64,
                    text: cue.text.trim().to_string(),
                })
                .collect();
            bytes += cues.iter().map(|cue| cue.text.len() as u64).sum::<u64>();
        }
        Err(err) => {
            crate::debug_log(&format!("fish agent conclusion bvid={bvid} failed: {err:#}"));
        }
    }

    Ok(OpenedVideo {
        bvid: bvid.to_string(),
        cid: detail.cid.max(0) as u64,
        aid: detail.aid,
        title: detail.title,
        up_mid: detail.owner_mid.max(0) as u64,
        up_name: detail.owner_name,
        owner_face: detail.owner_face,
        duration_s: detail.duration,
        view: detail.stat_view,
        pub_ts: detail.pubdate,
        cover: detail.pic,
        tname: detail.typename,
        desc: crate::bilibili::strip_html(&detail.description)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        stat_danmaku: detail.stat_danmaku,
        stat_like: detail.stat_like,
        stat_coin: detail.stat_coin,
        stat_favorite: detail.stat_favorite,
        stat_reply: detail.stat_reply,
        stat_share: detail.stat_share,
        pages: detail.pages,
        season: detail.season,
        width: detail.width,
        height: detail.height,
        comments,
        comments_total: total.max(detail.stat_reply.max(0) as i64),
        cues,
        bytes,
    })
}

/// Fetch one video's comments. `sort_hot` selects the API's hot order; `false`
/// keeps chronological order. The API is cursor-paginated internally, and this
/// helper walks a few pages until `limit` is reached.
pub async fn fetch_comments(
    session: &Session,
    aid: i64,
    sort_hot: bool,
    limit: usize,
) -> Result<(Vec<AgentComment>, i64)> {
    let limit = limit.clamp(1, 120);
    let mut raw: Vec<Comment> = Vec::new();
    let mut total = 0i64;
    let mut cursor = String::new();
    for _ in 0..8 {
        let page = session.comments(aid, sort_hot, &cursor).await?;
        total = page.total.max(total);
        if let Some(top) = page.top {
            raw.push(top);
        }
        raw.extend(page.comments);
        if page.is_end || page.cursor.trim().is_empty() || raw.len() >= limit {
            break;
        }
        cursor = page.cursor;
    }
    let mut seen = std::collections::HashSet::new();
    raw.retain(|comment| seen.insert(comment.rpid));
    if sort_hot {
        raw.sort_by(|a, b| b.like.cmp(&a.like));
    }
    raw.truncate(limit);
    let comments = raw
        .into_iter()
        .filter_map(|comment| {
            let text = clip(comment.message.trim(), 320);
            if text.is_empty() {
                return None;
            }
            Some(AgentComment {
                user: comment.user.uname,
                like: comment.like,
                replies: comment.rcount,
                time: comment.ctime,
                text,
            })
        })
        .collect();
    Ok((comments, total.max(0)))
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DanmakuLine {
    /// Seconds from the start of the video (fractional for precision).
    pub at_s: f64,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct ClipData {
    pub start_s: u64,
    pub end_s: u64,
    pub subtitles: Vec<Segment>,
    pub danmaku: Vec<DanmakuLine>,
    pub danmaku_total: usize,
    pub sheets: Vec<BuiltSheet>,
    pub frame_count: usize,
    pub image_bytes: u64,
    pub bytes: u64,
}

/// Cut one range from the cached movie and filter the cached cues/danmaku.
pub async fn build_clip(
    config: &WatchConfig,
    session: &Session,
    movie: &MovieSource,
    cid: u64,
    work: &Path,
    start_s: u64,
    end_s: u64,
    interval_s: u64,
    cues: &[Segment],
    include_danmaku: bool,
    cancel: &AtomicBool,
) -> Result<ClipData> {
    let sheets = lab::build_range_sheets(
        config,
        movie,
        work,
        start_s,
        end_s,
        interval_s,
        cancel,
    )?;
    clip_from_sheets(session, cid, start_s, end_s, cues, include_danmaku, sheets).await
}

/// Shared post-processing once the contact sheets exist, whether they came from
/// a cached movie or directly from the CDN.
pub async fn clip_from_sheets(
    session: &Session,
    cid: u64,
    start_s: u64,
    end_s: u64,
    cues: &[Segment],
    include_danmaku: bool,
    sheets: Vec<BuiltSheet>,
) -> Result<ClipData> {
    let image_bytes = sheets
        .iter()
        .filter_map(|sheet| std::fs::metadata(&sheet.path).ok())
        .map(|meta| meta.len())
        .sum::<u64>();
    let frame_count = sheets.iter().map(|sheet| sheet.times.len()).sum::<usize>();
    let subtitles: Vec<Segment> = cues
        .iter()
        .filter(|cue| cue.end_s >= start_s as f64 && cue.start_s <= end_s as f64)
        .cloned()
        .collect();
    let (danmaku_total, danmaku) = if include_danmaku {
        let danmaku_raw = session.danmaku_range(cid, start_s, end_s).await;
        let total = danmaku_raw.len();
        let lines: Vec<DanmakuLine> = sample_danmaku(&danmaku_raw, 160)
            .into_iter()
            .map(|item| DanmakuLine {
                at_s: item.progress_ms as f64 / 1_000.0,
                text: clip(item.text.trim(), 100),
            })
            .filter(|item| !item.text.is_empty())
            .collect();
        (total, lines)
    } else {
        (0, Vec::new())
    };
    let bytes = image_bytes
        + subtitles.iter().map(|cue| cue.text.len() as u64).sum::<u64>()
        + danmaku.iter().map(|line| line.text.len() as u64).sum::<u64>();
    Ok(ClipData {
        start_s,
        end_s,
        subtitles,
        danmaku,
        danmaku_total,
        sheets,
        frame_count,
        image_bytes,
        bytes,
    })
}

/// The movie does not carry the cid; the caller-stored `OpenedVideo` is the
/// source of truth. This helper exists so the signature stays explicit.
pub fn sample_danmaku(
    items: &[crate::danmaku::Danmaku],
    limit: usize,
) -> Vec<crate::danmaku::Danmaku> {
    if items.len() <= limit {
        return items.to_vec();
    }
    // Evenly sample the window instead of returning only the first 160 lines.
    let step = items.len() as f64 / limit as f64;
    (0..limit)
        .filter_map(|index| items.get((index as f64 * step).floor() as usize))
        .cloned()
        .collect()
}

fn clip(text: &str, max: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn names(value: &serde_json::Value) -> Vec<String> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|tool| tool.get("function")?.get("name")?.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn chat_schema_adds_discovery_without_widening_the_watch_loop() {
        let chat = names(&chat_tool_definitions());
        let watch = names(&tool_definitions());
        for name in [
            "make_poster",
            "knowledge_add",
            "knowledge_update",
            "knowledge_delete",
            "subtitles",
            "danmaku",
            "comments",
            "search_videos",
            "search_users",
            "browse",
            "up_info",
            "up_videos",
            "related_videos",
            "search_in_video",
            "video_peaks",
            "history",
            "favorites",
            "favorites_manage",
            "favorite",
            "favorites_assign",
            "favorites_audit",
            "dynamic",
            "messages",
            "dm_sessions",
            "dm_thread",
            "dm_send",
            "player_now",
            "watch_bootstrap",
            "cue_plan",
            "cue_clear",
            "my_followings",
            "collect",
            "follow",
            "wait",
            "web_search",
        ] {
            assert!(chat.iter().any(|item| item == name), "chat schema misses {name}");
            assert!(!watch.iter().any(|item| item == name), "watch schema gained {name}");
        }
        for removed in ["rate_video", "my_bilibili", "compare_videos", "open_up"] {
            assert!(!chat.iter().any(|item| item == removed), "chat schema kept {removed}");
        }
        assert!(watch.iter().any(|item| item == "rate_video"), "watch schema lost rate_video");
        assert_eq!(chat.len(), 38);
        assert_eq!(tool_label("web_search"), "网页搜索");
        assert_eq!(tool_label("make_poster"), "生成画报");
        assert_eq!(tool_label("knowledge_add"), "新增知识");
        assert_eq!(tool_label("video_peaks"), "高能时刻");
        assert_eq!(tool_label("history"), "历史");
        assert_eq!(tool_label("favorites"), "收藏夹");
        assert_eq!(tool_label("favorites_manage"), "收藏夹管理");
        assert_eq!(tool_label("favorite"), "收藏");
        assert_eq!(tool_label("favorites_assign"), "批量收藏");
        assert_eq!(tool_label("favorites_audit"), "收藏夹审计");
        assert_eq!(tool_label("wait"), "等待");
        assert_eq!(tool_label("dynamic"), "动态");
        assert_eq!(tool_label("messages"), "消息");
        assert_eq!(tool_label("dm_sessions"), "私信会话");
        assert_eq!(tool_label("dm_thread"), "私信对话");
        assert_eq!(tool_label("dm_send"), "发送私信");
        assert_eq!(tool_label("player_now"), "播放状态");
        assert_eq!(tool_label("watch_bootstrap"), "开局礼包");
        assert_eq!(tool_label("cue_plan"), "时间轴打点");
        assert_eq!(tool_label("cue_clear"), "清除打点");
        assert_eq!(tool_label("subtitles"), "字幕");
        assert_eq!(tool_label("danmaku"), "弹幕");
        assert_eq!(tool_label("comments"), "评论");
        assert_eq!(tool_label("up_info"), "UP信息");
        assert_eq!(tool_label("up_videos"), "UP视频");
    }
}
