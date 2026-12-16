//! Candlestick history behind `GET /api/candles?symbol=SYM`.
//!
//! Source chain, first success wins:
//!
//!   1. **tradingview** — chart websocket (see tvcandles.rs); the one feed
//!      neither of the others throttles
//!   2. **nasdaq** — keyless daily OHLC from api.nasdaq.com's own frontend
//!      endpoints (its own host, so a Yahoo throttle doesn't take the chart
//!      down with it)
//!   3. **yahoo** — v8 chart, no auth
//!   4. **sqlite cache** — symbol → payload + fetch timestamp, trustworthy
//!      for a week; inside the week a missing recent session is filled by a
//!      **delta** fetch (a small recent window merged over the cached bars),
//!      so the full history is fetched at most once per week per symbol
//!   5. **demo** — labelled synthetic candles, opt-in only
//!      (STOCK_DEMO_FALLBACK=1); by default a cold database with every
//!      source down shows an empty chart plus the error line
//!
//! The cache is a SQLite database (`tmp/stock.db`, gitignored): one row per
//! symbol holding the full payload plus the fetch timestamp, so the TTL check
//! and the cross-restart persistence are both just queries. Per-source
//! cooldowns (30 s) keep a throttled upstream from being re-hit every click.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::{nasdaq, tvcandles, yahoo};

/// Full-history window: ~65 trading days ≈ 3 months of daily bars.
const FULL_BARS: usize = 70;
/// Delta window for cache refreshes: a few recent sessions, enough to bridge
/// weekends and holidays on top of the newest cached bar.
const DELTA_BARS: usize = 10;
/// The sqlite cache is trustworthy for a week; past that a full refetch runs.
const TTL_MS: u128 = 7 * 24 * 60 * 60 * 1000;
/// Per-source cooldown after a failure: while cooling, a source is skipped
/// instead of being re-hit (the quote poller backs off on its own likewise).
const FAIL_COOLDOWN_MS: u64 = 30_000;
/// SQLite cache location (relative to the server's working directory).
pub(crate) const DB_PATH: &str = "tmp/stock.db";

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS candles (
    symbol     TEXT PRIMARY KEY,
    fetched_ms INTEGER NOT NULL,
    payload    TEXT NOT NULL
)";

#[derive(Default)]
pub struct Cache {
    /// lazily opened; None once if the database cannot be opened (the cache
    /// then degrades to "no persistence", upstream still works)
    db: Mutex<Option<Connection>>,
    tv_fail: AtomicU64,
    nasdaq_fail: AtomicU64,
    yahoo_fail: AtomicU64,
}

impl Cache {
    pub fn new() -> Cache {
        Cache::default()
    }

    /// Run `f` against an opened connection, opening it (and creating the
    /// schema) on first use. None only when the database is unusable.
    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> T) -> Option<T> {
        let mut guard = self.db.lock().unwrap();
        if guard.is_none() {
            *guard = open_db().inspect_err(|e| {
                eprintln!("candles: sqlite unavailable, cache disabled: {e}")
            })
            .ok();
        }
        f(guard.as_ref()?).into()
    }

    /// The cached payload if it is younger than `max_age_ms`.
    pub fn cached(&self, sym: &str, max_age_ms: u128) -> Option<Value> {
        self.with_db(|c| {
            c.query_row(
                "SELECT payload, fetched_ms FROM candles WHERE symbol = ?1",
                params![sym],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u128,
                    ))
                },
            )
            .ok()
        })
        .flatten()
        .filter(|(_, ts)| now_ms().saturating_sub(*ts) < max_age_ms)
        .map(|(text, _)| serde_json::from_str(&text).ok())
        .flatten()
    }

    /// The cached payload however old (the failure path serves it flagged).
    pub fn stored(&self, sym: &str) -> Option<Value> {
        self.cached(sym, u128::MAX)
    }

    pub fn put(&self, sym: &str, v: &Value) {
        let _ = self.with_db(|c| {
            c.execute(
                "INSERT INTO candles (symbol, fetched_ms, payload) VALUES (?1, ?2, ?3)
                 ON CONFLICT(symbol) DO UPDATE SET
                   fetched_ms = excluded.fetched_ms,
                   payload    = excluded.payload",
                params![sym, now_ms() as i64, v.to_string()],
            )
        });
    }
}

fn open_db() -> Result<Connection, String> {
    if let Some(parent) = Path::new(DB_PATH).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let conn = Connection::open(DB_PATH).map_err(|e| e.to_string())?;
    conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

fn cooled(fail_at: u64, now: u128) -> bool {
    (now as u64).saturating_sub(fail_at) < FAIL_COOLDOWN_MS
}

pub fn handle(cache: &Cache, sym: &str) -> Value {
    if let Some(v) = cache.cached(sym, TTL_MS) {
        // Cache is inside the week: refresh only the missing recent sessions,
        // fetching only the delta window — never the full history again.
        return maybe_delta(cache, sym, &v).unwrap_or(v);
    }
    let now = now_ms();
    let mut errs: Vec<String> = Vec::new();

    // 1 · tradingview (primary — the one feed neither of the others
    // throttles: nasdaq and yahoo have each 429'd this box at points)
    if cooled(cache.tv_fail.load(Ordering::Relaxed), now) {
        errs.push("tradingview: cooling down".to_string());
    } else {
        match tvcandles::candles(sym, FULL_BARS) {
            Ok((candles, source)) => {
                let v = payload(sym, &candles, source);
                cache.put(sym, &v);
                return v;
            }
            Err(e) => {
                cache.tv_fail.store(now as u64, Ordering::Relaxed);
                errs.push(format!("tradingview: {e}"));
            }
        }
    }

    // 2 · nasdaq (fallback)
    if cooled(cache.nasdaq_fail.load(Ordering::Relaxed), now) {
        errs.push("nasdaq: cooling down".to_string());
    } else {
        match nasdaq::candles(sym, FULL_BARS) {
            Ok((candles, source)) => {
                let v = payload(sym, &candles, source);
                cache.put(sym, &v);
                return v;
            }
            Err(e) => {
                cache.nasdaq_fail.store(now as u64, Ordering::Relaxed);
                errs.push(format!("nasdaq: {e}"));
            }
        }
    }

    // 2 · yahoo chart (fallback)
    if cooled(cache.yahoo_fail.load(Ordering::Relaxed), now) {
        errs.push("yahoo: cooling down".to_string());
    } else {
        match yahoo::candles(sym, FULL_BARS) {
            Ok(candles) => {
                let v = payload(sym, &candles, "yahoo-chart");
                cache.put(sym, &v);
                return v;
            }
            Err(e) => {
                cache.yahoo_fail.store(now as u64, Ordering::Relaxed);
                errs.push(format!("yahoo: {e}"));
            }
        }
    }

    // 3 · the sqlite cache, however old
    if let Some(mut v) = cache.stored(sym) {
        v["error"] = json!(format!("{} — serving cached candles", errs.join(" | ")));
        return v;
    }

    // 4 · labelled synthetic candles, opt-in only (STOCK_DEMO_FALLBACK=1):
    //     a cold database with every source down shows an empty chart plus
    //     the error line rather than pretending to have data. Never cached —
    //     the next request retries upstream.
    let last_err = errs.join(" | ");
    if std::env::var("STOCK_DEMO_FALLBACK")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        return demo_payload(sym, &last_err);
    }
    json!({
        "symbol": sym,
        "range": "3mo",
        "interval": "1d",
        "source": "",
        "demo": false,
        "error": last_err,
        "candles": [],
    })
}

/// Parse the cached payload back into candles.
fn parse_bars(v: &Value) -> Option<Vec<yahoo::Candle>> {
    let arr = v.get("candles")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for c in arr {
        out.push(yahoo::Candle {
            t: c.get("t")?.as_i64()?,
            o: c.get("o")?.as_f64()?,
            h: c.get("h")?.as_f64()?,
            l: c.get("l")?.as_f64()?,
            c: c.get("c")?.as_f64()?,
            v: c.get("v").and_then(|x| x.as_f64()).unwrap_or(0.0),
        });
    }
    Some(out)
}

/// If the cached series does not cover the newest session, fetch a small
/// recent window from the chain and merge it over the cached bars. None when
/// the cache is already current, or the delta fetch failed — the cache is
/// served as-is either way.
fn maybe_delta(cache: &Cache, sym: &str, v: &Value) -> Option<Value> {
    let bars = parse_bars(v)?;
    let last_t = bars.last()?.t;
    let today = (now_ms() / 1000) as i64 / 86_400 * 86_400;
    if last_t >= today {
        return None;
    }
    let now = now_ms();
    let delta = delta_fetch(cache, sym, now)?;
    let merged = merge_bars(&bars, &delta);
    let source = v.get("source").and_then(|s| s.as_str()).unwrap_or("");
    let out = payload(sym, &merged, source);
    cache.put(sym, &out);
    Some(out)
}

/// The recent window from the first source that is not cooling down.
fn delta_fetch(cache: &Cache, sym: &str, now: u128) -> Option<Vec<yahoo::Candle>> {
    if !cooled(cache.tv_fail.load(Ordering::Relaxed), now) {
        match tvcandles::candles(sym, DELTA_BARS) {
            Ok((c, _)) => return Some(c),
            Err(e) => {
                cache.tv_fail.store(now as u64, Ordering::Relaxed);
                eprintln!("[candles] delta tradingview {sym}: {e}");
            }
        }
    }
    if !cooled(cache.nasdaq_fail.load(Ordering::Relaxed), now) {
        match nasdaq::candles(sym, DELTA_BARS) {
            Ok((c, _)) => return Some(c),
            Err(e) => {
                cache.nasdaq_fail.store(now as u64, Ordering::Relaxed);
                eprintln!("[candles] delta nasdaq {sym}: {e}");
            }
        }
    }
    if !cooled(cache.yahoo_fail.load(Ordering::Relaxed), now) {
        match yahoo::candles(sym, DELTA_BARS) {
            Ok(c) => return Some(c),
            Err(e) => {
                cache.yahoo_fail.store(now as u64, Ordering::Relaxed);
                eprintln!("[candles] delta yahoo {sym}: {e}");
            }
        }
    }
    None
}

/// Delta over history: bars are keyed by trading day (UTC midnight), not by
/// exact timestamp, because the sources stamp the same session differently —
/// nasdaq at UTC midnight, tradingview/yahoo at the 9:30 ET open (13:30 UTC
/// in EDT, 14:30 UTC in EST). Keying by day lets the delta revise a cached
/// bar instead of duplicating it, and the merged bar keeps the day's midnight
/// timestamp so the stored series stays consistent. A revision keeps the
/// widest wicks — MAX of the highs, MIN of the lows — so a partial (e.g.
/// intraday) snapshot never chops a wick the cached bar already drew; only
/// the open/close/volume ride with the newest bar.
fn merge_bars(base: &[yahoo::Candle], delta: &[yahoo::Candle]) -> Vec<yahoo::Candle> {
    let mut map: std::collections::BTreeMap<i64, yahoo::Candle> =
        std::collections::BTreeMap::new();
    for c in base.iter().chain(delta.iter()) {
        let day = c.t.div_euclid(86_400) * 86_400;
        let mut bar: yahoo::Candle = c.clone();
        bar.t = day;
        if let Some(prev) = map.get(&day) {
            bar.h = prev.h.max(bar.h);
            bar.l = match (prev.l > 0.0, bar.l > 0.0) {
                (true, true) => prev.l.min(bar.l),
                (true, false) => prev.l,
                _ => bar.l,
            };
        }
        map.insert(day, bar);
    }
    let mut out: Vec<yahoo::Candle> = map.into_values().collect();
    if out.len() > 400 {
        out.drain(..out.len() - 400);
    }
    out
}

fn payload(sym: &str, candles: &[yahoo::Candle], source: &str) -> Value {
    json!({
        "symbol": sym,
        "range": "3mo",
        "interval": "1d",
        "source": source,
        "demo": false,
        "error": "",
        "candles": candles
            .iter()
            .map(|c| json!({
                "t": c.t, "o": c.o, "h": c.h, "l": c.l, "c": c.c, "v": c.v,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Deterministic per-symbol synthetic daily candles: a seeded random walk
/// over the last ~65 weekdays. Labelled `demo: true` everywhere it surfaces;
/// never written to the cache.
fn demo_payload(sym: &str, err: &str) -> Value {
    let candles = demo_candles(sym);
    json!({
        "symbol": sym,
        "range": "3mo",
        "interval": "1d",
        "source": "demo",
        "demo": true,
        "error": format!("{err} — showing labelled demo candles"),
        "candles": candles
            .iter()
            .map(|c| json!({
                "t": c.t, "o": c.o, "h": c.h, "l": c.l, "c": c.c, "v": c.v,
            }))
            .collect::<Vec<_>>(),
    })
}

fn demo_candles(sym: &str) -> Vec<yahoo::Candle> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    sym.hash(&mut h);
    let mut state = h.finish() | 1;
    let mut rnd = move || {
        // xorshift64*, normalized to [0,1) via the top bits
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let m = state.wrapping_mul(0x2545F4914F6CDD1D);
        (m >> 11) as f64 / (1u64 << 53) as f64
    };

    // walk back from today over weekdays (1970-01-01 was a Thursday)
    let mut days: Vec<i64> = Vec::new();
    let mut day = (now_ms() / 1000) as i64 / 86_400;
    while days.len() < 65 {
        let dow = day.rem_euclid(7);
        if dow != 6 && dow != 0 {
            days.push(day * 86_400);
        }
        day -= 1;
    }
    days.reverse();

    let mut price = 20.0 + rnd() * 280.0;
    let mut out = Vec::with_capacity(days.len());
    for t in days {
        let open = price;
        let close = (open * (1.0 + (rnd() - 0.48) * 0.04)).max(0.5);
        let hi = open.max(close) * (1.0 + rnd() * 0.02);
        let lo = open.min(close) * (1.0 - rnd() * 0.02);
        out.push(yahoo::Candle {
            t,
            o: open,
            h: hi,
            l: lo,
            c: close,
            v: 1_000_000.0 + rnd() * 40_000_000.0,
        });
        price = close;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(t: i64, o: f64, h: f64, l: f64, c: f64) -> yahoo::Candle {
        yahoo::Candle {
            t,
            o,
            h,
            l,
            c,
            v: 1.0,
        }
    }

    /// A narrower intraday delta revising the cached day bar must keep the
    /// cached bar's wicks (MAX high, MIN low) — the ANT latest-day top wick.
    #[test]
    fn delta_revision_keeps_widest_wicks() {
        let day = 1_797_811_200; // a UTC midnight
        let base = vec![bar(day, 117.55, 124.0, 114.55, 121.64)];
        // same session stamped at the 9:30 ET open, narrower wicks
        let delta = vec![bar(day + 52_200, 117.55, 118.23, 117.33, 117.36)];
        let out = merge_bars(&base, &delta);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].t, day);
        assert!((out[0].h - 124.0).abs() < 1e-9);
        assert!((out[0].l - 114.55).abs() < 1e-9);
        // close rides with the newest bar
        assert!((out[0].c - 117.36).abs() < 1e-9);
    }

    /// …while a delta that traded further out still extends the wicks.
    #[test]
    fn delta_can_extend_wicks() {
        let day = 1_797_811_200;
        let base = vec![bar(day, 100.0, 101.0, 99.0, 100.5)];
        let delta = vec![bar(day + 52_200, 100.0, 103.0, 98.0, 102.0)];
        let out = merge_bars(&base, &delta);
        assert_eq!(out.len(), 1);
        assert!((out[0].h - 103.0).abs() < 1e-9);
        assert!((out[0].l - 98.0).abs() < 1e-9);
    }
}