//! EDGAR filing lists per symbol (port of `sec-filings.js`): ticker → CIK
//! through the bulk `company_tickers_exchange.json`, then the submissions
//! index at data.sec.gov — the same JSON the SEC's own filing pages read.
//! Keyless and authoritative; two requests per symbol per cache miss.
//!
//! Cached in SQLite (`filings` table) with a **one-day TTL**: filings move
//! slowly, and EDGAR asks for a descriptive User-Agent at ≤10 req/s, so the
//! cache is the rate limit. `SEC_USER_AGENT` overrides the contact header
//! SEC's fair-access rules want.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::net;

/// Filings are slow-moving; a day of cache keeps EDGAR off our back.
const TTL_MS: u128 = 86_400_000;
const TICKER_MAP: &str = "https://www.sec.gov/files/company_tickers_exchange.json";
const BROWSE: &str = "https://www.sec.gov/cgi-bin/browse-edgar";
const SUBMISSIONS: &str = "https://data.sec.gov/submissions";
/// The newest N filings the rail lists (sec-filings.js' default limit).
const LIMIT: usize = 25;
/// The bulk ticker map is nightly; a day of process-local memory is plenty.
const MAP_TTL_MS: u128 = 86_400_000;

#[derive(Default)]
pub struct Cache {
    conn: Mutex<Option<Connection>>,
}

impl Cache {
    pub fn new() -> Cache {
        Cache::default()
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = open().ok();
        }
        guard.as_ref().and_then(f)
    }

    pub fn cached(&self, sym: &str) -> Option<Value> {
        let cutoff = now_ms().saturating_sub(TTL_MS) as i64;
        self.with_db(|c| {
            c.query_row(
                "SELECT payload, fetched_ms FROM filings WHERE symbol = ?1 AND fetched_ms >= ?2",
                params![sym, cutoff],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
        .and_then(|text| serde_json::from_str(&text).ok())
    }

    pub fn put(&self, sym: &str, v: &Value) {
        let _ = self.with_db(|c| {
            c.execute(
                "INSERT INTO filings (symbol, payload, fetched_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(symbol) DO UPDATE SET payload = ?2, fetched_ms = ?3",
                params![sym, v.to_string(), now_ms() as i64],
            )
            .ok()?;
            Some(())
        });
    }
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS filings (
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

/// SEC's fair-access rules want an identifier with a contact address —
/// and EDGAR 403s both missing ones and browser UAs. The contact comes
/// from `~/.config/stock/config.yaml` (`email:` key) — outside the repo,
/// so it is never committed; `SEC_USER_AGENT` overrides the whole UA;
/// the placeholder is the last resort. Resolved once per process and
/// noted on stderr so the log shows which source won.
fn ua() -> String {
    static UA: Mutex<Option<String>> = Mutex::new(None);
    let mut guard = UA.lock().unwrap();
    if let Some(v) = guard.as_ref() {
        return v.clone();
    }
    let v = std::env::var("SEC_USER_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            config_email()
                .map(|e| format!("stock/1.0 ({e})"))
                .unwrap_or_else(|| "stock/1.0 (contact@example.com)".into())
        });
    eprintln!("filings: user agent {v}");
    *guard = Some(v.clone());
    v
}

/// `email:` out of ~/.config/stock/config.yaml (flat `key: value` lines).
fn config_email() -> Option<String> {
    let path = format!("{}/.config/stock/config.yaml", std::env::var("HOME").ok()?);
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("email:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'').to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

pub fn handle(cache: &Cache, sym: &str) -> Value {
    if let Some(v) = cache.cached(sym) {
        return v;
    }
    match fetch(sym) {
        Ok(v) => {
            cache.put(sym, &v);
            v
        }
        Err(e) => json!({ "symbol": sym, "error": e, "filings": [] }),
    }
}

fn sec_get(client: &reqwest::blocking::Client, url: &str) -> Result<Value, String> {
    serde_json::from_str(&sec_get_text(client, url)?).map_err(|e| format!("{e}"))
}

fn sec_get_text(client: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let res = net::send(client.get(url).header("User-Agent", ua()))
        .map_err(|e| format!("{e}"))?;
    if !res.status().is_success() {
        return Err(format!("HTTP {} for {url}", res.status()));
    }
    res.text().map_err(|e| format!("{e}"))
}

/// ticker → zero-padded CIK through the bulk map (process-local for a day),
/// then SEC's company-search atom for tickers the nightly map misses —
/// QQQ and friends are not in it.
fn resolve_cik(client: &reqwest::blocking::Client, sym: &str) -> Result<String, String> {
    static MAP: Mutex<Option<(u128, HashMap<String, String>)>> = Mutex::new(None);
    let now = now_ms();
    let mut guard = MAP.lock().unwrap();
    let stale = guard
        .as_ref()
        .map(|(at, _)| now.saturating_sub(*at) >= MAP_TTL_MS)
        .unwrap_or(true);
    if stale {
        let doc = sec_get(client, TICKER_MAP)?;
        let mut m = HashMap::new();
        let fields = doc.pointer("/fields").and_then(|f| f.as_array());
        let data = doc.pointer("/data").and_then(|d| d.as_array());
        if let (Some(fields), Some(data)) = (fields, data) {
            let idx = |name: &str| {
                fields
                    .iter()
                    .position(|f| f.as_str() == Some(name))
                    .unwrap_or(usize::MAX)
            };
            let (i_cik, i_ticker) = (idx("cik"), idx("ticker"));
            for row in data {
                let Some(arr) = row.as_array() else { continue };
                let cik = arr
                    .get(i_cik)
                    .and_then(|v| v.as_i64())
                    .map(|n| format!("{n:010}"))
                    .or_else(|| {
                        arr.get(i_cik)
                            .and_then(|v| v.as_str())
                            .map(|s| format!("{:010}", s.replace(|c: char| !c.is_ascii_digit(), "")))
                    });
                let ticker = arr.get(i_ticker).and_then(|v| v.as_str());
                if let (Some(cik), Some(t)) = (cik, ticker) {
                    m.insert(t.to_uppercase(), cik);
                }
            }
        }
        *guard = Some((now, m));
    }
    let map = guard.clone().map(|(_, m)| m).unwrap_or_default();
    drop(guard);
    for variant in crate::logos::variants(sym) {
        if let Some(cik) = map.get(&variant.to_uppercase()) {
            return Ok(cik.clone());
        }
    }
    // not in the bulk map: SEC's company search (atom XML)
    let enc: String = sym
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c.to_string()
            } else {
                format!("%{:02X}", c as u32)
            }
        })
        .collect();
    let xml = sec_get_text(
        client,
        &format!("{BROWSE}?action=getcompany&ticker={enc}&owner=include&output=atom"),
    )?;
    if let Some(cik) = extract_cik(&xml) {
        return Ok(format!("{cik:010}"));
    }
    Err(format!(
        "{sym}: no CIK on EDGAR — non-US listing or a fund/ETF series ticker"
    ))
}

/// The document bytes + content-type for `url`, restricted to EDGAR's
/// Archives host. The client embeds it in a same-origin iframe: sec.gov
/// answers `X-Frame-Options: SAMEORIGIN`, and browsers refuse to frame it
/// cross-origin — so the bytes come through here and the iframe is ours.
pub fn doc(url: &str) -> Result<(String, Vec<u8>), String> {
    if !url.starts_with("https://www.sec.gov/Archives/") {
        return Err("not an EDGAR Archives url".into());
    }
    let client = net::client();
    let res = net::send(client.get(url).header("User-Agent", ua()))
        .map_err(|e| format!("{e}"))?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("HTTP {status} for {url}"));
    }
    let ctype = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let bytes = res.bytes().map_err(|e| format!("{e}"))?.to_vec();
    Ok((ctype, bytes))
}

/// <cik>123456</cik> out of the company-search atom feed
fn extract_cik(xml: &str) -> Option<u64> {
    let start = xml.find("<cik>")? + 5;
    let end = xml[start..].find("</cik>")? + start;
    xml[start..end].trim().parse().ok()
}

/// parallel-array filing block → (form, filing date, accession, primary doc)
fn block_rows(block: &Value) -> Vec<(String, String, String, String)> {
    let col = |name: &str| {
        block
            .get(name)
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let (forms, dates, accs, docs) = (col("form"), col("filingDate"), col("accessionNumber"), col("primaryDocument"));
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    (0..forms.len())
        .map(|i| {
            (
                s(&forms[i]),
                dates.get(i).map(s).unwrap_or_default(),
                accs.get(i).map(s).unwrap_or_default(),
                docs.get(i).map(s).unwrap_or_default(),
            )
        })
        .collect()
}

fn fetch(sym: &str) -> Result<Value, String> {
    let client = net::client();
    let cik = resolve_cik(&client, sym)?;
    let doc = sec_get(&client, &format!("{SUBMISSIONS}/CIK{cik}.json"))?;
    let company = doc
        .pointer("/name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    // EDGAR document paths use the CIK without leading zeros
    let cik_num = cik.trim_start_matches('0');

    let mut blocks = vec![doc.pointer("/filings/recent").cloned().unwrap_or(Value::Null)];
    for page in doc
        .pointer("/filings/files")
        .and_then(|f| f.as_array())
        .map(|a| a.clone())
        .unwrap_or_default()
    {
        if blocks.len() > 8 {
            break; // older archives past this point are years deep
        }
        if let Some(name) = page.get("name").and_then(|n| n.as_str()) {
            if let Ok(old) = sec_get(&client, &format!("{SUBMISSIONS}/{name}")) {
                blocks.push(old);
            }
        }
    }

    let mut filings: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    // newest-first: keep the first row of each form name, drop later
    // repeats — the rail shows the latest filing of every form
    let mut collect = |block: &Value| {
        for (form, date, acc, prim) in block_rows(block) {
            if filings.len() >= LIMIT || seen.iter().any(|s| *s == form) {
                continue;
            }
            seen.push(form.clone());
            let acc_nodash = acc.replace('-', "");
            let url = if prim.is_empty() {
                format!("https://www.sec.gov/Archives/edgar/data/{cik_num}/{acc_nodash}/{acc}-index.htm")
            } else {
                format!("https://www.sec.gov/Archives/edgar/data/{cik_num}/{acc_nodash}/{prim}")
            };
            filings.push(json!({ "form": form, "date": date, "url": url }));
        }
    };
    for block in &blocks {
        collect(block);
    }
    if filings.is_empty() {
        return Err(format!("{sym}: no filings on EDGAR"));
    }
    Ok(json!({ "symbol": sym, "company": company, "filings": filings }))
}