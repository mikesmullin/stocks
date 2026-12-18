//! Per-symbol static metadata from tradingview.com's symbol pages
//! (port of tv-metadata.js): server-rendered HTML, no cookie, carrying
//! `application/prs.init-data+json` blocks plus the About-card label/value
//! pairs. Must be requested as HTML — JSON accept headers get a thinner
//! search-shaped payload.
//!
//! Assembled server-side into display-ready groups of [label, value] rows
//! (numbers formatted here so the client just renders strings) and cached in
//! SQLite (`metadata` table) for a week to keep load on the remote low.

use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::logos;
use crate::net;

/// Metadata barely changes: cache a week.
pub(crate) const TTL_MS: u128 = 7 * 24 * 60 * 60 * 1000;
const PAGE: &str = "https://www.tradingview.com/symbols";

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
                "SELECT payload, fetched_ms FROM metadata WHERE symbol = ?1",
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
                "INSERT INTO metadata (symbol, payload, fetched_ms) VALUES (?1, ?2, ?3)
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
        "CREATE TABLE IF NOT EXISTS metadata (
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
        Err(e) => json!({ "symbol": sym, "error": e, "groups": [] }),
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
        match read_symbol(&client, cand) {
            Ok(v) => return Ok(v),
            Err(e) => last = format!("{cand}: {e}"),
        }
    }
    Err(if last.is_empty() {
        format!("{sym}: not found")
    } else {
        last
    })
}

fn read_symbol(client: &reqwest::blocking::Client, pro: &str) -> Result<Value, String> {
    let (exchange, ticker) = pro.split_once(':').unwrap_or(("", pro));
    let mut last = String::new();
    for path in [format!("{exchange}-{ticker}"), ticker.to_string()] {
        let url = format!("{PAGE}/{}/", urlencode(&path));
        let resp = net::send(
            client
                .get(&url)
                .header("accept", "text/html,application/xhtml+xml")
                .header("accept-language", "en-US,en;q=0.9")
        )
        .map_err(|e| format!("{e}"))?;
        let page_url = resp.url().to_string();
        if !resp.status().is_success() {
            last = format!("HTTP {}", resp.status());
            continue;
        }
        let html = resp.text().map_err(|e| e.to_string())?;
        let sym = page_symbol(&html);
        if sym.is_empty() {
            last = "page carried no symbol data".to_string();
            continue;
        }
        let about = about_pairs(&html);
        return Ok(assemble(sym, about, &page_url));
    }
    Err(last)
}

/// Every `data.symbol` object in the page's init-data blocks, first wins.
fn page_symbol(html: &str) -> Map<String, Value> {
    const NEEDLE: &str = "<script type=\"application/prs.init-data+json\">";
    let mut merged = Map::new();
    let mut pos = 0;
    while let Some(start) = html[pos..].find(NEEDLE) {
        let body_start = pos + start + NEEDLE.len();
        let Some(end) = html[body_start..].find("</script>") else { break };
        let body = &html[body_start..body_start + end];
        if let Ok(parsed) = serde_json::from_str::<Value>(body) {
            if let Some(obj) = parsed.as_object() {
                for block in obj.values() {
                    if let Some(s) =
                        block.pointer("/data/symbol").and_then(|x| x.as_object())
                    {
                        for (k, v) in s {
                            if !v.is_null() && !merged.contains_key(k) {
                                merged.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
            }
        }
        pos = body_start + end;
    }
    merged
}

/// The About card's label/value pairs, resolved through the site's own
/// dictionaries ("Fixed income", "Investment grade", …).
fn about_pairs(html: &str) -> Vec<(String, String)> {
    const L: &str = "data-qa-id=\"block-info-label\">";
    const V: &str = "data-qa-id=\"block-info-value\">";
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pos = 0;
    while let Some(ls) = html[pos..].find(L) {
        let label_start = pos + ls + L.len();
        let Some(le) = html[label_start..].find("</div>") else { break };
        let label = decode(&strip_tags(&html[label_start..label_start + le]));
        let rel = label_start + le;
        let Some(vs) = html[rel..].find(V) else { break };
        let vstart = rel + vs + V.len();
        let Some(ve) = html[vstart..].find("</div></div>") else { break };
        let val = decode(&strip_tags(&html[vstart..vstart + ve]))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        pos = vstart + ve;
        let label = label.trim().to_string();
        if !label.is_empty() && !val.is_empty() && seen.insert(label.clone()) {
            out.push((label, val));
        }
    }
    out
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

fn decode(s: &str) -> String {
    let mut s = s.to_string();
    for (name, rep) in [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
    ] {
        s = s.replace(name, rep);
    }
    let mut res = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '&' {
            let mut hex = false;
            if it.peek() == Some(&'x') || it.peek() == Some(&'X') {
                it.next();
                hex = true;
            }
            let mut num = String::new();
            while let Some(d) = it.peek() {
                let ok = if hex { d.is_ascii_hexdigit() } else { d.is_ascii_digit() };
                if ok {
                    num.push(*d);
                    it.next();
                } else {
                    break;
                }
            }
            if it.peek() == Some(&';') {
                it.next();
            }
            let pushed = if !num.is_empty() {
                u32::from_str_radix(&num, if hex { 16 } else { 10 })
                    .ok()
                    .and_then(char::from_u32)
                    .map(|ch| {
                        res.push(ch);
                        true
                    })
                    .unwrap_or(false)
            } else {
                false
            };
            if !pushed {
                res.push('&');
            }
        } else if matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{202f}')
        {
            res.push(' ');
        } else {
            res.push(c);
        }
    }
    res
}

/// Flatten the rich-text AST tradingview uses for prose.
fn ast_text(node: Option<&Value>) -> String {
    let Some(node) = node else { return String::new() };
    let mut out = String::new();
    fn walk(v: &Value, out: &mut String) {
        if let Some(s) = v.as_str() {
            out.push_str(s);
            return;
        }
        if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
            out.push_str(t);
        }
        if let Some(children) = v.get("children").and_then(|x| x.as_array()) {
            for c in children {
                walk(c, out);
            }
        }
    }
    walk(node, &mut out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ── display assembly ───────────────────────────────────────────────────────

fn has_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

fn row(rows: &mut Vec<Value>, label: &str, v: Option<Value>) {
    let v = v.unwrap_or(Value::Null);
    if !has_value(&v) {
        return;
    }
    let text = match &v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return,
    };
    rows.push(json!([label, text]));
}

fn money(v: Option<Value>) -> Option<String> {
    let f = v?.as_f64()?;
    let abs = f.abs();
    let (div, suf) = if abs >= 1e12 {
        (1e12, "T")
    } else if abs >= 1e9 {
        (1e9, "B")
    } else if abs >= 1e6 {
        (1e6, "M")
    } else {
        (1.0, "")
    };
    Some(format!("${:.2}{}", f / div, suf))
}

fn num2(v: Option<Value>) -> Option<String> {
    Some(format!("{:.2}", v?.as_f64()?))
}

fn int(v: Option<Value>) -> Option<String> {
    let f = v?.as_f64()?;
    let whole = f as i64;
    let s = whole.to_string();
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, ch) in chars.iter().enumerate().rev() {
        if i > 0 && (chars.len() - i) % 3 == 0 {
            out.insert(0, ',');
        }
        out.insert(0, *ch);
    }
    Some(if whole < 0 { format!("-{out}") } else { out })
}

fn epoch_date(v: Option<Value>) -> Option<String> {
    let f = v?.as_f64()?;
    if f <= 1e9 {
        return None;
    }
    let days = (f as i64) / 86_400;
    let (y, m, d) = civil_from_days(days);
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn assemble(sym: Map<String, Value>, about: Vec<(String, String)>, page_url: &str) -> Value {
    let get = |k: &str| sym.get(k).cloned();
    let mut groups: Vec<Value> = Vec::new();

    if !about.is_empty() {
        let rows: Vec<Value> = about
            .iter()
            .take(10)
            .map(|(k, v)| json!([k, v]))
            .collect();
        groups.push(json!({ "title": "About", "rows": rows }));
    }

    let mut rows = Vec::new();
    row(&mut rows, "Asset class", get("asset_class"));
    row(&mut rows, "Focus", get("focus"));
    row(&mut rows, "Category", get("category"));
    row(&mut rows, "Expense ratio", get("expense_ratio"));
    if let Some(m) = money(get("aum")) {
        rows.push(json!(["AUM", m]));
    }
    row(&mut rows, "Index tracked", get("index_tracked"));
    if let Some(d) = epoch_date(get("launch_date")) {
        rows.push(json!(["Inception", d]));
    }
    if let Some(n) = int(get("etf_holdings_count")) {
        rows.push(json!(["Holdings", n]));
    }
    if !rows.is_empty() {
        groups.push(json!({ "title": "Fund", "rows": rows }));
    }

    let mut rows = Vec::new();
    if let Some(m) = money(get("market_cap_basic")) {
        rows.push(json!(["Market cap", m]));
    }
    if let Some(n) = num2(get("price_earnings_ttm")) {
        rows.push(json!(["P/E (ttm)", n]));
    }
    row(&mut rows, "CEO", get("ceo"));
    if let Some(n) = int(get("number_of_employees")) {
        rows.push(json!(["Employees", n]));
    }
    if let Some(d) = epoch_date(get("ipo_offer_date")) {
        rows.push(json!(["IPO date", d]));
    }
    if !rows.is_empty() {
        groups.push(json!({ "title": "Company", "rows": rows }));
    }

    let mut rows = Vec::new();
    if let Some(n) = num2(get("all_time_high")) {
        rows.push(json!(["All-time high", n]));
    }
    if let Some(n) = num2(get("all_time_low")) {
        rows.push(json!(["All-time low", n]));
    }
    if let Some(n) = num2(get("beta_1_year")) {
        rows.push(json!(["Beta (1y)", n]));
    }
    row(&mut rows, "Dividend yield", get("dividends_yield"));
    if !rows.is_empty() {
        groups.push(json!({ "title": "Market", "rows": rows }));
    }

    let mut rows = Vec::new();
    row(&mut rows, "ISIN", get("isin_displayed"));
    row(&mut rows, "CUSIP", get("cusip"));
    row(&mut rows, "FIGI", get("figi"));
    row(&mut rows, "CFI", get("cfi_code"));
    row(&mut rows, "Currency", get("currency_code"));
    if !rows.is_empty() {
        groups.push(json!({ "title": "Identity", "rows": rows }));
    }

    json!({
        "symbol": sym.get("pro_symbol").and_then(|x| x.as_str()).unwrap_or(""),
        "name": sym.get("instrument_name").or_else(|| sym.get("description")).cloned().unwrap_or(Value::Null),
        "exchange": sym.get("exchange").cloned().unwrap_or(Value::Null),
        "type": sym.get("type").cloned().unwrap_or(Value::Null),
        "description": ast_text(sym.get("ast_business_description")),
        "pageUrl": page_url,
        "groups": groups,
    })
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