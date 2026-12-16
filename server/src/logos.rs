//! Symbol logos, served as the SVG bytes themselves.
//!
//! Resolution (see tv-logos.js): TradingView's public symbol-search yields a
//! `logo.logoid` slug, whose artwork lives at
//! `https://s3-symbol-logo.tradingview.com/<logoid>.svg`. The search host
//! 403s without an Origin of *.tradingview.com — a browser cannot forge that
//! header — so the server resolves and **caches the fetched bytes in SQLite**
//! (`logos` table: symbol → blob). A hit is immutable for a year; a symbol
//! that does not resolve gets a blank 16×16 svg (cached briefly) so the
//! client's `<img>` stays invisible instead of showing a broken icon.
//!
//! The client therefore just points `<img src="/api/logo?symbol=X">` at us
//! and never talks to TradingView itself.

use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use crate::net;
use rusqlite::{params, Connection};

/// A resolved logo never changes in practice: immutable for a year.
const TTL_OK_MS: u128 = 365 * 24 * 60 * 60 * 1000;
/// A miss is re-checked after this (cheap, avoids hammering search per page load).
const TTL_MISS_MS: u128 = 5 * 60 * 1000;

const SVG: &str = "image/svg+xml";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const SHORT: &str = "public, max-age=300";

const BLANK: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"></svg>";

const SEARCH: &str = "https://symbol-search.tradingview.com/symbol_search/v3/";
const CDN: &str = "https://s3-symbol-logo.tradingview.com";

const US_EXCHANGES: &[&str] = &[
    "NYSE", "NASDAQ", "AMEX", "ARCA", "BATS", "OTC", "PINK", "NYSE ARCA", "CBOE", "CBOT", "CME",
    "COMEX", "NYMEX", "OPRA",
];

/// Bare tickers that also name a US-listed stock, but where the feed the app
/// wants is the continuous one. Symbol-search ranks US venues first, so
/// `GOLD` comes back as NYSE:GOLD (Gold.com, Inc.) rather than the metal and
/// `SILVER` as whichever cross-listing sorts first. Every TradingView
/// consumer (quotes, candles, metadata, news) goes through this table so the
/// chart, the info pane and the quote all describe the same instrument.
/// A qualified ask (`NYSE:GOLD`) bypasses it, so the listed stock stays
/// reachable by name.
pub const ALIASES: &[(&str, &str)] = &[
    ("GOLD", "TVC:GOLD"),
    ("SILVER", "TVC:SILVER"),
    ("XAUUSD", "OANDA:XAUUSD"),
    ("XAGUSD", "OANDA:XAGUSD"),
    ("XPTUSD", "OANDA:XPTUSD"),
    ("XPDUSD", "OANDA:XPDUSD"),
    ("USOIL", "TVC:USOIL"),
    ("UKOIL", "TVC:UKOIL"),
    ("BTCUSD", "CRYPTO:BTCUSD"),
    ("ETHUSD", "CRYPTO:ETHUSD"),
];

/// The TradingView id a bare ticker stands for, when search would answer
/// with the wrong instrument. `None` means the normal search applies.
pub fn alias(sym: &str) -> Option<&'static str> {
    let up = sym.to_uppercase();
    ALIASES
        .iter()
        .find(|(bare, _)| *bare == up)
        .map(|(_, id)| *id)
}

#[derive(Default)]
pub struct Logos {
    conn: Mutex<Option<Connection>>,
}

impl Logos {
    pub fn new() -> Logos {
        Logos::default()
    }

    /// (content-type, cache-control, bytes) for one symbol.
    pub fn serve(&self, sym: &str) -> (&'static str, &'static str, Vec<u8>) {
        if let Some((blob, ts)) = self.row(sym) {
            let age = now_ms().saturating_sub(ts as u128);
            if !blob.is_empty() {
                if age < TTL_OK_MS {
                    return (SVG, IMMUTABLE, blob);
                }
            } else if age < TTL_MISS_MS {
                return (SVG, SHORT, blob);
            }
        }
        match resolve(sym) {
            Ok(bytes) => {
                self.put(sym, &bytes);
                (SVG, IMMUTABLE, bytes)
            }
            Err(_) => {
                self.put(sym, BLANK);
                (SVG, SHORT, BLANK.to_vec())
            }
        }
    }

    fn row(&self, sym: &str) -> Option<(Vec<u8>, i64)> {
        self.with(|c| {
            c.query_row(
                "SELECT blob, fetched_ms FROM logos WHERE symbol = ?1",
                params![sym],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok()
        })
        .flatten()
    }

    fn put(&self, sym: &str, blob: &[u8]) {
        let _ = self.with(|c| {
            c.execute(
                "INSERT INTO logos (symbol, blob, fetched_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(symbol) DO UPDATE SET
                   blob = excluded.blob,
                   fetched_ms = excluded.fetched_ms",
                params![sym, blob, now_ms() as i64],
            )
        });
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> T) -> Option<T> {
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = open().ok();
        }
        Some(f(guard.as_ref()?))
    }
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    // v1 cached cdn urls; v2 caches the svg bytes — the schema changed, and
    // this is a dev cache, so drop rather than migrate
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='logos'",
        [],
        |r| r.get::<_, i64>(0),
    )?;
    if exists > 0 {
        let has_blob: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('logos') WHERE name='blob'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        if has_blob == 0 {
            conn.execute_batch("DROP TABLE logos")?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS logos (
            symbol     TEXT PRIMARY KEY,
            blob       BLOB NOT NULL,
            fetched_ms INTEGER NOT NULL
        )",
    )?;
    Ok(conn)
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

/// "BRK-B" → ["BRK-B", "BRK.B"]; currency-style "-USD" suffixes also try the
/// concatenated form ("BTC-USD" → "BTCUSD"), mirroring tv-logos.js.
pub fn variants(ticker: &str) -> Vec<String> {
    let mut v = vec![ticker.to_string()];
    if ticker.contains('-') {
        let suffix: String = ticker
            .rsplit('-')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_uppercase())
            .collect();
        if (3..=4).contains(&suffix.len()) {
            v.push(ticker.replace('-', ""));
        }
        v.push(ticker.replace('-', "."));
    }
    v
}

fn strip_tags(s: &str) -> String {
    s.replace("<em>", "").replace("</em>", "")
}

pub fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(net::USER_AGENT)
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .expect("reqwest client")
}

/// One exact-symbol search hit (wire shape per tv-logos.js).
pub struct Hit {
    pub exchange: String,
    pub source_id: String,
    pub prefix: String,
    pub symbol: String,
    pub logoid: String,
}

/// One search request; exact-symbol hits only, US listings ranked first.
pub fn hits(
    client: &reqwest::blocking::Client,
    text: &str,
    ticker: &str,
) -> Vec<Hit> {
    let url = format!(
        "{SEARCH}?text={}&hl=1&lang=en&search_type=undefined&domain=production&sort_by_country=US",
        urlencode(text)
    );
    let Ok(resp) = net::send(
        client
            .get(&url)
            .header("origin", "https://www.tradingview.com")
            .header("referer", "https://www.tradingview.com/")
            .header("accept", "application/json")
    )
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(v) =
        serde_json::from_slice::<serde_json::Value>(&resp.bytes().unwrap_or_default())
    else {
        return Vec::new();
    };
    let mut found: Vec<(bool, Hit)> = Vec::new();
    for s in v.get("symbols").and_then(|x| x.as_array()).into_iter().flatten() {
        let sym =
            strip_tags(s.get("symbol").and_then(|x| x.as_str()).unwrap_or("")).to_uppercase();
        let exact = sym == text.to_uppercase()
            || sym == ticker.to_uppercase()
            || sym == ticker.replace('-', "").to_uppercase();
        if !exact || sym.is_empty() {
            continue;
        }
        let exchange = s.get("exchange").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let logoid = s
            .pointer("/logo/logoid")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| s.get("logoid").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        found.push((
            US_EXCHANGES.contains(&exchange.as_str()),
            Hit {
                exchange,
                source_id: s.get("source_id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                prefix: s.get("prefix").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                symbol: sym,
                logoid,
            },
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, h)| h).collect()
}

/// "EXCHANGE:TICKER" candidates for TradingView's resolve_symbol: the
/// price-source id is not always the exchange shown to the user (forex:
/// exchange ICE vs source_id FX_IDC), so try all three spellings.
pub fn candidate_ids(hits: &[Hit]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for h in hits {
        for full in spellings(h) {
            if !ids.contains(&full) {
                ids.push(full);
            }
        }
        if ids.len() >= 3 {
            break;
        }
    }
    ids
}

/// The same for one bare symbol: the alias wins, then search order. This is
/// what quotes, candles, metadata and news resolve through.
pub fn candidates(sym: &str, hits: &[Hit]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = alias(sym) {
        ids.push(id.to_string());
    }
    for id in candidate_ids(hits) {
        if !ids.contains(&id) && ids.len() < 3 {
            ids.push(id);
        }
    }
    ids
}

/// The three `EXCHANGE:TICKER` spellings one search hit can resolve under.
fn spellings(h: &Hit) -> Vec<String> {
    let mut out = Vec::new();
    for id in [&h.source_id, &h.prefix, &h.exchange] {
        if id.is_empty() {
            continue;
        }
        let full = format!("{id}:{}", h.symbol);
        if !out.contains(&full) {
            out.push(full);
        }
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// search → logoid → fetch the svg artwork; the bytes that get cached.
fn resolve(sym: &str) -> Result<Vec<u8>, String> {
    let client = client();
    for variant in variants(sym) {
        let found = hits(&client, &variant, sym);
        // an aliased ticker (GOLD → TVC:GOLD) wants the feed's artwork, not
        // the same-named stock's
        let hit = alias(sym)
            .and_then(|id| {
                found
                    .iter()
                    .find(|h| spellings(h).iter().any(|full| full == id))
            })
            .or_else(|| found.first());
        let Some(logoid) = hit.map(|h| h.logoid.clone()) else {
            continue;
        };
        if logoid.is_empty() {
            continue;
        }
        let url = format!("{CDN}/{logoid}.svg");
        let resp = net::send(client.get(&url)).map_err(|e| format!("{sym}: {e}"))?;
        if !resp.status().is_success() {
            continue;
        }
        let bytes = resp.bytes().map_err(|e| format!("{sym}: {e}"))?;
        if bytes.first() == Some(&b'<') {
            return Ok(bytes.to_vec());
        }
    }
    Err(format!("{sym}: no exact TradingView match"))
}