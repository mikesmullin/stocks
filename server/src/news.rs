//! Latest headlines per symbol from tradingview.com's news feed
//! (port of tv-news.js): `news-mediator.tradingview.com/public/view/v1/symbol`
//! — anonymous, no cookie or api key. The feed always returns its newest 25
//! items and honours no paging parameters, so we slice client-side.
//!
//! Cached in SQLite (`news` table) with a **1-minute TTL**: headlines move,
//! but a watchlist glance does not need more than a minute of staleness, and
//! the cache keeps the remote load at one request per symbol per minute at
//! most.

use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::logos;
use crate::net;

/// Headlines are fresh enough for a minute.
pub(crate) const TTL_MS: u128 = 60_000;
const NEWS: &str = "https://news-mediator.tradingview.com/public/view/v1/symbol";
/// The feed caps at 25; a watchlist glance wants a handful.
const LIMIT: usize = 8;

#[derive(Default)]
pub struct Cache {
    conn: Mutex<Option<Connection>>,
}

impl Cache {
    pub fn new() -> Cache {
        Cache::default()
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> T) -> Option<T> {
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = open().ok();
        }
        Some(f(guard.as_ref()?))
    }

    pub fn cached(&self, sym: &str, max_age_ms: u128) -> Option<Value> {
        let now = now_ms();
        self.with_db(|c| {
            c.query_row(
                "SELECT payload, fetched_ms FROM news WHERE symbol = ?1",
                params![sym],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u128)),
            )
            .ok()
        })?
        .filter(|(_, ts)| now.saturating_sub(*ts) < max_age_ms)
        .and_then(|(text, _)| serde_json::from_str(&text).ok())
    }

    pub fn put(&self, sym: &str, v: &Value) {
        let _ = self.with_db(|c| {
            c.execute(
                "INSERT INTO news (symbol, payload, fetched_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(symbol) DO UPDATE SET
                   payload = excluded.payload,
                   fetched_ms = excluded.fetched_ms",
                params![sym, v.to_string(), now_ms() as i64],
            )
        });
    }
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS news (
            symbol     TEXT PRIMARY KEY,
            payload    TEXT NOT NULL,
            fetched_ms INTEGER NOT NULL
        )",
    )?;
    Ok(conn)
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

pub fn handle(cache: &Cache, sym: &str) -> Value {
    if let Some(v) = cache.cached(sym, TTL_MS) {
        return v;
    }
    match fetch(sym) {
        Ok(v) => {
            cache.put(sym, &v);
            v
        }
        Err(e) => json!({ "symbol": sym, "error": e, "headlines": [] }),
    }
}

fn fetch(sym: &str) -> Result<Value, String> {
    let client = net::client();
    let mut hits = Vec::new();
    for variant in logos::variants(sym) {
        hits = logos::hits(&client, &variant, sym);
        if !hits.is_empty() {
            break;
        }
    }
    let cands = logos::candidates(sym, &hits);
    if cands.is_empty() {
        return Err(format!("{sym}: no exact TradingView match"));
    }
    let mut last = String::new();
    for cand in &cands {
        match read_news(&client, cand) {
            Ok(items)
                if items
                    .pointer("/headlines")
                    .and_then(|h| h.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false) =>
            {
                return Ok(items)
            }
            Ok(_) => last = format!("{cand}: feed returned no items"),
            Err(e) => last = format!("{cand}: {e}"),
        }
    }
    Err(if last.is_empty() {
        format!("{sym}: no headlines")
    } else {
        last
    })
}

fn read_news(client: &reqwest::blocking::Client, pro: &str) -> Result<Value, String> {
    let url = format!(
        "{NEWS}?client=overview&user_prostatus=non_pro&filter=lang%3Aen&filter=symbol%3A{}",
        urlencode(pro)
    );
    let resp = net::send(
        client
            .get(&url)
            .header("origin", "https://www.tradingview.com")
            .header("referer", "https://www.tradingview.com/")
            .header("accept", "application/json")
            .header("accept-language", "en-US,en;q=0.9")
    )
    .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let v: Value = resp
        .bytes()
        .map_err(|e| format!("body: {e}"))
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| format!("json: {e}")))?;
    let Some(items) = v.get("items").and_then(|x| x.as_array()) else {
        return Ok(json!({ "symbol": pro, "error": "", "headlines": [] }));
    };
    let headlines: Vec<Value> = items
        .iter()
        .take(LIMIT)
        .filter_map(|n| {
            let title = strip_tags(n.get("title")?.as_str()?).trim().to_string();
            if title.is_empty() {
                return None;
            }
            let link = n
                .get("storyPath")
                .and_then(|x| x.as_str())
                .map(|p| format!("https://www.tradingview.com{p}"))
                .or_else(|| n.get("link").and_then(|x| x.as_str()).map(String::from));
            // the original publisher url, when the feed carries one — the
            // Source button points here; `link` (TV copy) is what the agent
            // reads
            let origin = n.get("link").and_then(|x| x.as_str()).unwrap_or("").to_string();
            Some(json!({
                "title": title,
                "publishedEpoch": n.get("published").and_then(|x| x.as_i64()).unwrap_or(0),
                "source": n.pointer("/provider/name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                "link": link.unwrap_or_default(),
                "origin": origin,
            }))
        })
        .collect();
    Ok(json!({
        "symbol": pro,
        "error": "",
        "headlines": headlines,
    }))
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    for ch in s.chars() {
        if ch == '<' {
            inside = true;
            continue;
        }
        if inside {
            if ch == '>' {
                inside = false;
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}