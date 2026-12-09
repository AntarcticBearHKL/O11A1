//! Home-feed exposure/click counters.
//!
//! One row per BV id in `feed_stats.db`:
//! * `impressions` — the card entered the home feed's visible range;
//! * `plays` — the card was opened, regardless of how long it played.
//!
//! The renderer owns the "count once per session" rule; this module only
//! increments and reads the persisted totals.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct FeedStat {
    pub bvid: String,
    pub impressions: i64,
    pub plays: i64,
    pub first_at: i64,
    pub last_impression_at: i64,
    pub last_play_at: i64,
}

static DB: OnceLock<Result<Mutex<Connection>, String>> = OnceLock::new();

fn path() -> PathBuf {
    crate::paths::root().join("feed_stats.db")
}

fn open() -> Result<Connection> {
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let connection = Connection::open(&path)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    connection.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS feed_stats (
             bvid TEXT PRIMARY KEY,
             impressions INTEGER NOT NULL DEFAULT 0,
             plays INTEGER NOT NULL DEFAULT 0,
             first_at INTEGER NOT NULL DEFAULT 0,
             last_impression_at INTEGER NOT NULL DEFAULT 0,
             last_play_at INTEGER NOT NULL DEFAULT 0
         );",
    )?;
    Ok(connection)
}

fn db() -> Result<&'static Mutex<Connection>> {
    match DB.get_or_init(|| {
        open()
            .map(Mutex::new)
            .map_err(|error| format!("{error:#}"))
    }) {
        Ok(connection) => Ok(connection),
        Err(error) => Err(anyhow!("feed stats database unavailable: {error}")),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn row(connection: &Connection, bvid: &str) -> Result<FeedStat> {
    let stat = connection
        .query_row(
            "SELECT bvid, impressions, plays, first_at, last_impression_at, last_play_at
             FROM feed_stats WHERE bvid = ?1",
            params![bvid],
            |row| {
                Ok(FeedStat {
                    bvid: row.get(0)?,
                    impressions: row.get(1)?,
                    plays: row.get(2)?,
                    first_at: row.get(3)?,
                    last_impression_at: row.get(4)?,
                    last_play_at: row.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(stat.unwrap_or_else(|| FeedStat {
        bvid: bvid.to_string(),
        ..Default::default()
    }))
}

fn clean_bvid(bvid: &str) -> String {
    bvid.trim().to_string()
}

/// Record that a home card entered the visible range.
pub fn record_impression(bvid: &str) -> Result<FeedStat> {
    let bvid = clean_bvid(bvid);
    if bvid.is_empty() {
        return Err(anyhow!("bvid is required"));
    }
    let now = unix_now();
    let connection = db()?;
    let connection = connection
        .lock()
        .map_err(|_| anyhow!("feed stats lock poisoned"))?;
    connection.execute(
        "INSERT INTO feed_stats
             (bvid, impressions, plays, first_at, last_impression_at, last_play_at)
         VALUES (?1, 1, 0, ?2, ?2, 0)
         ON CONFLICT(bvid) DO UPDATE SET
             impressions = impressions + 1,
             last_impression_at = ?2",
        params![bvid, now],
    )?;
    row(&connection, &bvid)
}

/// Record that a home card was opened. Opening counts as one play no matter
/// how long the player stays open.
pub fn record_play(bvid: &str) -> Result<FeedStat> {
    let bvid = clean_bvid(bvid);
    if bvid.is_empty() {
        return Err(anyhow!("bvid is required"));
    }
    let now = unix_now();
    let connection = db()?;
    let connection = connection
        .lock()
        .map_err(|_| anyhow!("feed stats lock poisoned"))?;
    connection.execute(
        "INSERT INTO feed_stats
             (bvid, impressions, plays, first_at, last_impression_at, last_play_at)
         VALUES (?1, 0, 1, ?2, 0, ?2)
         ON CONFLICT(bvid) DO UPDATE SET
             plays = plays + 1,
             last_play_at = ?2",
        params![bvid, now],
    )?;
    row(&connection, &bvid)
}

/// Read the counters for the requested BV ids. Unknown ids come back as zero
/// rows so the caller can render them without a second request.
pub fn stats(bvids: &[String]) -> Result<Vec<FeedStat>> {
    let connection = db()?;
    let connection = connection
        .lock()
        .map_err(|_| anyhow!("feed stats lock poisoned"))?;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for bvid in bvids {
        let bvid = clean_bvid(bvid);
        if bvid.is_empty() || !seen.insert(bvid.clone()) {
            continue;
        }
        out.push(row(&connection, &bvid)?);
    }
    Ok(out)
}
