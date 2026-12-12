//! The local JSON knowledge base behind the 养鱼 › 知识库 tab.
//!
//! The file is deliberately plain JSON (`knowledge.json` in O11A1_HOME):
//!
//! ```json
//! {
//!   "version": 1,
//!   "updated_at": 1790000000,
//!   "items": {
//!     "key": { "value": "...", "updated_at": 1790000000 }
//!   }
//! }
//! ```
//!
//! Each item is identified by its key. Values are arbitrary JSON so the page
//! can format nested objects/arrays instead of showing raw JSON.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const FILE_NAME: &str = "knowledge.json";
const MAX_KEY_CHARS: usize = 120;
const MAX_VALUE_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct KnowledgeItem {
    pub key: String,
    pub value: Value,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct KnowledgeEntry {
    #[serde(default)]
    value: Value,
    #[serde(default)]
    updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct KnowledgeFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    items: BTreeMap<String, KnowledgeEntry>,
}

fn default_version() -> u32 {
    1
}

impl Default for KnowledgeFile {
    fn default() -> Self {
        Self {
            version: default_version(),
            updated_at: 0,
            items: BTreeMap::new(),
        }
    }
}

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn path() -> PathBuf {
    crate::paths::root().join(FILE_NAME)
}

pub fn list() -> Result<Vec<KnowledgeItem>> {
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let file = load()?;
    Ok(file
        .items
        .into_iter()
        .map(|(key, entry)| KnowledgeItem {
            key,
            value: entry.value,
            updated_at: entry.updated_at,
        })
        .collect())
}

pub fn add(key: &str, value: Value) -> Result<KnowledgeItem> {
    let key = clean_key(key)?;
    validate_value(&value)?;
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let mut file = load()?;
    if file.items.contains_key(&key) {
        bail!("知识 key 已存在：{key}");
    }
    let now = now_secs();
    file.items.insert(
        key.clone(),
        KnowledgeEntry {
            value: value.clone(),
            updated_at: now,
        },
    );
    file.updated_at = now;
    save(&file)?;
    Ok(KnowledgeItem {
        key,
        value,
        updated_at: now,
    })
}

pub fn upsert(key: &str, value: Value) -> Result<KnowledgeItem> {
    let key = clean_key(key)?;
    validate_value(&value)?;
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let mut file = load()?;
    let now = now_secs();
    file.items.insert(
        key.clone(),
        KnowledgeEntry {
            value: value.clone(),
            updated_at: now,
        },
    );
    file.updated_at = now;
    save(&file)?;
    Ok(KnowledgeItem {
        key,
        value,
        updated_at: now,
    })
}

pub fn update(key: &str, value: Value) -> Result<KnowledgeItem> {
    let key = clean_key(key)?;
    validate_value(&value)?;
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let mut file = load()?;
    if !file.items.contains_key(&key) {
        bail!("知识 key 不存在：{key}");
    }
    let now = now_secs();
    file.items.insert(
        key.clone(),
        KnowledgeEntry {
            value: value.clone(),
            updated_at: now,
        },
    );
    file.updated_at = now;
    save(&file)?;
    Ok(KnowledgeItem {
        key,
        value,
        updated_at: now,
    })
}

/// Drop every key that starts with `prefix`. Poster knowledge is keyed by
/// `画报知识 · <poster-id> · <index>`; replacing an evaluation must remove the
/// old fact set before inserting the new one.
pub fn remove_prefix(prefix: &str) -> Result<usize> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Ok(0);
    }
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let mut file = load()?;
    let before = file.items.len();
    file.items.retain(|key, _| !key.starts_with(prefix));
    let removed = before.saturating_sub(file.items.len());
    if removed > 0 {
        file.updated_at = now_secs();
        save(&file)?;
    }
    Ok(removed)
}

pub fn delete(key: &str) -> Result<()> {
    let key = clean_key(key)?;
    let _guard = lock().lock().map_err(|_| anyhow::anyhow!("知识库锁失败"))?;
    let mut file = load()?;
    if file.items.remove(&key).is_none() {
        bail!("知识 key 不存在：{key}");
    }
    file.updated_at = now_secs();
    save(&file)?;
    Ok(())
}

fn load() -> Result<KnowledgeFile> {
    let path = path();
    if !path.exists() {
        return Ok(KnowledgeFile::default());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取知识库失败：{}", path.display()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.trim().is_empty() {
        return Ok(KnowledgeFile::default());
    }
    serde_json::from_str(text)
        .with_context(|| format!("知识库 JSON 格式错误：{}", path.display()))
}

fn save(file: &KnowledgeFile) -> Result<()> {
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("创建知识库目录失败：{}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(file)?;
    std::fs::write(&path, text).with_context(|| format!("写入知识库失败：{}", path.display()))
}

fn clean_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.is_empty() {
        bail!("知识 key 不能为空");
    }
    if key.chars().count() > MAX_KEY_CHARS {
        bail!("知识 key 太长（最多 {MAX_KEY_CHARS} 个字符）");
    }
    Ok(key.to_string())
}

fn validate_value(value: &Value) -> Result<()> {
    let size = serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if size > MAX_VALUE_BYTES {
        bail!("知识内容太大（最多 {} KB）", MAX_VALUE_BYTES / 1024);
    }
    Ok(())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}
