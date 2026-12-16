//! Unofficial NASDAQ quote sources — the JSON endpoints api.nasdaq.com's own
//! frontend calls. No key, no signup, real-time US equities.
//!
//! Two rules learned the hard way (2026 post-mortems + this build):
//!
//! * browser-like headers are mandatory (`User-Agent`, `Accept`,
//!   `Accept-Language`, `Referer: https://www.nasdaq.com/`) — bare HTTP
//!   clients get 403 from the Akamai front;
//! * a 403/429 means "this source is throttled", not "this symbol is bad" —
//!   callers back off per source instead of per symbol.
//!
//! `quotes()` fans out one `/api/quote/{sym}/info` request per symbol in
//! parallel; `candles()` pulls `/api/quote/{sym}/historical` (~65 daily bars).

use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::net;
use crate::yahoo::{Candle, Quote};

const TIMEOUT: Duration = Duration::from_secs(8);

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(net::USER_AGENT)
        .timeout(TIMEOUT)
        .default_headers({
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            h.insert(
                reqwest::header::ACCEPT_LANGUAGE,
                reqwest::header::HeaderValue::from_static("en-US,en;q=0.9"),
            );
            h.insert(
                reqwest::header::REFERER,
                reqwest::header::HeaderValue::from_static("https://www.nasdaq.com/"),
            );
            h
        })
        .build()
        .expect("reqwest client")
}

/// "$340.2801" → 340.2801 · "-0.34%" → -0.34 · "11,503,745.46" → 11503745.46
fn num(v: Option<&Value>) -> f64 {
    let Some(s) = v.and_then(|x| x.as_str()) else {
        return 0.0;
    };
    let cleaned: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        .collect();
    cleaned.parse().unwrap_or(0.0)
}

fn str_field(v: &Value, path: &[&str]) -> String {
    v.pointer_path(path)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

trait PointerPath {
    fn pointer_path(&self, path: &[&str]) -> Option<&Value>;
}
impl PointerPath for Value {
    fn pointer_path(&self, path: &[&str]) -> Option<&Value> {
        let mut cur = self;
        for p in path {
            cur = cur.get(*p)?;
        }
        Some(cur)
    }
}

/// One request per symbol, in parallel. Any symbol that fails is simply
/// absent; if none succeed the whole call is a source-level failure.
pub fn quotes(symbols: &[String]) -> Result<(Vec<(String, Quote)>, &'static str), String> {
    let client = http();
    let bag = Mutex::new(Vec::new());
    let errs = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for sym in symbols {
            let sym = sym.clone();
            let client = &client;
            let bag = &bag;
            let errs = &errs;
            s.spawn(move || match fetch_info(client, &sym) {
                Ok(q) => {
                    bag.lock().unwrap().push((sym, q));
                }
                Err(e) => errs.lock().unwrap().push(e),
            });
        }
    });
    let mut out = bag.into_inner().unwrap();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if out.is_empty() {
        let errs = errs.into_inner().unwrap();
        return Err(if errs.is_empty() {
            "nasdaq: no symbols".to_string()
        } else {
            errs.join(" | ")
        });
    }
    Ok((out, "nasdaq"))
}

fn fetch_info(client: &reqwest::blocking::Client, sym: &str) -> Result<Quote, String> {
    let url = format!("https://api.nasdaq.com/api/quote/{sym}/info?assetclass=stocks");
    let resp = net::send(client.get(&url)).map_err(|e| format!("{sym}: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("{sym}: nasdaq HTTP {status}"));
    }
    let v: Value = resp
        .bytes()
        .map_err(|e| format!("{sym}: body {e}"))
        .and_then(|b| {
            serde_json::from_slice::<Value>(&b).map_err(|e| format!("{sym}: json {e}"))
        })?;
    let price = num(v.pointer_path(&["data", "primaryData", "lastSalePrice"]));
    if price <= 0.0 {
        return Err(format!("{sym}: no price"));
    }
    let change = num(v.pointer_path(&["data", "primaryData", "netChange"]));
    let pct = num(v.pointer_path(&["data", "primaryData", "percentageChange"]));
    // day range: "338.22 - 350.95" (keyStats spells it either way in the wild)
    let r = str_field(&v, &["data", "keyStats", "dayRange", "value"]);
    let r = if r.is_empty() {
        str_field(&v, &["data", "keyStats", "dayrange", "value"])
    } else {
        r
    };
    let mut parts = r.split('-').map(|p| p.trim());
    let a: f64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0.0);
    let b: f64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0.0);
    let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
    Ok(Quote {
        price,
        prev_close: price - change,
        change,
        change_pct: pct,
        high: hi,
        low: lo,
        volume: num(v.pointer_path(&["data", "primaryData", "volume"])),
        currency: "USD".to_string(),
        name: str_field(&v, &["data", "companyName"]),
        market_time: 0,
    })
}

/// Daily OHLC history (~65 bars), oldest first.
pub fn candles(sym: &str, bars: usize) -> Result<(Vec<Candle>, &'static str), String> {
    let client = http();
    // small recent window serves cache delta refreshes; the long window is
    // the cold fetch
    let (back, limit) = if bars <= 12 { (14, 10) } else { (65, 70) };
    let url = format!(
        "https://api.nasdaq.com/api/quote/{sym}/historical?assetclass=stocks&fromdate={}&todate={}&limit={}",
        ymd(-back),
        ymd(0),
        limit
    );
    let resp = net::send(client.get(&url)).map_err(|e| format!("{sym}: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("{sym}: nasdaq HTTP {status}"));
    }
    let v: Value = resp
        .bytes()
        .map_err(|e| format!("{sym}: body {e}"))
        .and_then(|b| {
            serde_json::from_slice::<Value>(&b).map_err(|e| format!("{sym}: json {e}"))
        })?;
    let rows = v
        .pointer_path(&["data", "tradesTable", "rows"])
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<Candle> = Vec::new();
    for r in rows.iter().rev() {
        // date "12/10/2026" → unix seconds (UTC midnight)
        let Some(d) = r.get("date").and_then(|x| x.as_str()) else {
            continue;
        };
        let mut it = d.split('/');
        let parsed = (
            it.next().and_then(|s| s.parse::<i64>().ok()),
            it.next().and_then(|s| s.parse::<i64>().ok()),
            it.next().and_then(|s| s.parse::<i64>().ok()),
        );
        let (Some(mo), Some(da), Some(yr)) = parsed else {
            continue;
        };
        let t = days_from_civil(yr, mo as u32, da as u32) * 86_400;
        let o = num(r.get("open"));
        let h = num(r.get("high"));
        let l = num(r.get("low"));
        let c = num(r.get("close"));
        if o <= 0.0 || c <= 0.0 {
            continue;
        }
        out.push(Candle {
            t,
            o,
            h,
            l,
            c,
            v: num(r.get("volume")),
        });
    }
    if out.is_empty() {
        return Err(format!(
            "{sym}: nasdaq returned no rows ({} row(s) in body)",
            rows.len()
        ));
    }
    Ok((out, "nasdaq"))
}

/// (year, month, day) of `now + offset_days`, formatted YYYY-MM-DD.
fn ymd(offset_days: i64) -> String {
    let now = std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as i64
        / 1000;
    let days = now / 86_400 + offset_days;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's `days_from_civil` — (year, month, day) → days since
/// 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m as i64 - 3 } else { m as i64 + 9 }) + 2) / 5
        + d as i64
        - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days` — days since 1970-01-01 → (y, m, d).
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