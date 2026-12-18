//! The quote hub: who is subscribed to what, the latest cache, and the
//! background poller that keeps the cache fresh.
//!
//! Clients connect with `GET /api/quotes?symbols=AAPL,MSFT` and receive one
//! SSE `data:` frame per second holding a snapshot of their symbols. The
//! poller pulls the **union** of all subscribed symbols from the TradingView
//! socket feed once per cycle, and every connected stream serves from the
//! same cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rustex1_devserver::{Request, Stream};
use serde_json::{json, Map, Value};

use crate::candles;

/// A wire quote: the price + day-change fields every source fills and the
/// SSE snapshot serves.
pub struct Quote {
    pub price: f64,
    pub prev_close: f64,
    pub change: f64,
    pub change_pct: f64,
    pub high: f64,
    pub low: f64,
    pub volume: f64,
    pub currency: String,
    /// Company name — a source may not carry one, so this may be empty;
    /// the client keeps the last name it saw.
    pub name: String,
    pub market_time: i64,
}

/// A cache entry older than this is flagged `stale` (upstream is failing but
/// the last known price is still better than a blank row).
const STALE_MS: u128 = 5_000;
/// SSE frame cadence.
const PUSH_MS: u64 = 1_000;
/// Hard cap on symbols per connection.
const MAX_SYMBOLS: usize = 64;

pub struct Hub {
    inner: Mutex<Inner>,
}

struct Inner {
    /// symbol → number of live SSE connections watching it
    subs: HashMap<String, usize>,
    cache: HashMap<String, Entry>,
    source: String,
    error: String,
    seq: u64,
}

struct Entry {
    quote: Quote,
    fetched_ms: u128,
    source: String,
    /// TradingView session label when the socket feed covered the symbol
    /// ("regular" / "pre_market" / "post_market" / "out_of_session")
    session: String,
    /// regular-session close (lp) when the socket feed covered the symbol
    regular_close: f64,
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

impl Hub {
    pub fn new() -> Hub {
        Hub {
            inner: Mutex::new(Inner {
                subs: HashMap::new(),
                cache: HashMap::new(),
                source: String::new(),
                error: String::new(),
                seq: 0,
            }),
        }
    }

    pub fn subscribe(&self, symbols: &[String]) {
        let mut inner = self.inner.lock().unwrap();
        for sym in symbols {
            *inner.subs.entry(sym.clone()).or_insert(0) += 1;
        }
    }

    pub fn unsubscribe(&self, symbols: &[String]) {
        let mut inner = self.inner.lock().unwrap();
        for sym in symbols {
            if let Some(n) = inner.subs.get_mut(sym) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    inner.subs.remove(sym);
                }
            }
        }
    }

    pub fn subscribed(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        let mut v: Vec<String> = inner.subs.keys().cloned().collect();
        v.sort();
        v
    }

    /// Merge socket-fed quotes, carrying the session label and the
    /// regular-session close alongside the quote.
    pub fn merge_ws(&self, quotes: Vec<(String, Quote, String, f64)>, source: &str) {
        let mut inner = self.inner.lock().unwrap();
        let ts = now_ms();
        for (sym, quote, session, regular_close) in quotes {
            inner.cache.insert(
                sym,
                Entry {
                    quote,
                    fetched_ms: ts,
                    source: source.to_string(),
                    session,
                    regular_close,
                },
            );
        }
        inner.source = source.to_string();
        inner.error.clear();
        inner.seq += 1;
    }

    /// One SSE payload: the requested symbols rendered from the cache.
    pub fn snapshot(&self, symbols: &[String]) -> String {
        let inner = self.inner.lock().unwrap();
        let now = now_ms();
        let mut quotes = Map::new();
        for sym in symbols {
            let entry = match inner.cache.get(sym) {
                Some(e) => e,
                None => {
                    // never fetched yet — first poll cycle is in flight
                    quotes.insert(sym.clone(), json!({ "state": "pending" }));
                    continue;
                }
            };
            let q = &entry.quote;
            let unknown = q.price <= 0.0;
            let stale = !unknown && now.saturating_sub(entry.fetched_ms) > STALE_MS;
            quotes.insert(
                sym.clone(),
                json!({
                    "price": q.price,
                    "prevClose": q.prev_close,
                    "change": q.change,
                    "changePct": q.change_pct,
                    "high": q.high,
                    "low": q.low,
                    "volume": q.volume,
                    "currency": q.currency,
                    "name": q.name,
                    "marketTime": q.market_time,
                    "state": if unknown { "unknown" } else if stale { "stale" } else { "ok" },
                    "source": entry.source,
                    "session": entry.session,
                    "regularClose": entry.regular_close,
                }),
            );
        }
        json!({
            "seq": inner.seq,
            "ts": (now / 1000) as i64,
            "source": inner.source,
            "error": inner.error,
            "quotes": quotes,
        })
        .to_string()
    }
}

/// Parse `?symbols=AAPL, msft,^gspc` into a clean, de-duplicated list.
pub fn parse_symbols(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let sym: String = part
            .trim()
            .chars()
            .filter(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '^' | '=' | ':')
            })
            .collect::<String>()
            .to_uppercase();
        if !sym.is_empty() && sym.chars().count() <= 12 && !out.contains(&sym) {
            out.push(sym);
        }
        if out.len() >= MAX_SYMBOLS {
            break;
        }
    }
    out
}

/// The SSE endpoint body: register interest, stream snapshots until the
/// client goes away.
pub fn serve_sse(hub: &Arc<Hub>, req: &Request, out: &mut Stream<'_>) {
    let symbols = parse_symbols(&req.param("symbols").unwrap_or_default());
    if symbols.is_empty() {
        let _ = out.json(
            400,
            &json!({ "ok": false, "error": "no symbols — try ?symbols=AAPL,MSFT" }),
        );
        return;
    }

    hub.subscribe(&symbols);
    let headers = [
        ("content-type", "text/event-stream; charset=utf-8"),
        ("cache-control", "no-cache, no-transform"),
    ];
    if out.start(200, &headers).is_err() {
        hub.unsubscribe(&symbols);
        return;
    }
    // tell EventSource to wait 1s between reconnect attempts
    let _ = out.chunk(b"retry: 1000\n\n");

    loop {
        if out.disconnected() {
            break;
        }
        let payload = hub.snapshot(&symbols);
        let mut frame = String::with_capacity(payload.len() + 16);
        frame.push_str("data: ");
        frame.push_str(&payload);
        frame.push_str("\n\n");
        if out.chunk(frame.as_bytes()).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(PUSH_MS));
    }

    hub.unsubscribe(&symbols);
    let _ = out.finish();
}

/// The prior day's close — the reference CHG/CHG% are measured against —
/// or None when nothing is cached or fetchable.
fn prior_close(cache: &candles::Cache, sym: &str) -> Option<f64> {
    let v = candles::handle(cache, sym, "3mo", "1d");
    let bars = v.get("candles").and_then(|c| c.as_array())?;
    // today's UTC midnight — the same day key merge_bars keys on: the
    // source stamps a session at the 9:30 ET open (13:30/14:30 UTC), inside
    // its own UTC day, so a bar at or after it is today's
    let today = (now_ms() / 1000) as i64 / 86_400 * 86_400;
    prior_close_from(bars, today)
}

/// The prior day's close from a daily series: the newest bar with a real
/// close is the prior close itself when it is an older session (no bar for
/// today yet — pre-market, or the source lags); when it is today's
/// session, the newest close before it carries the prior close.
fn prior_close_from(bars: &[Value], today: i64) -> Option<f64> {
    let close = |b: &Value| {
        b.get("c")
            .and_then(|c| c.as_f64())
            .filter(|c| *c > 0.0)
    };
    let (i, last) = bars
        .iter()
        .enumerate()
        .rev()
        .find(|(_, b)| close(b).is_some())?;
    let is_today = last
        .get("t")
        .and_then(|t| t.as_i64())
        .is_some_and(|t| t >= today);
    if is_today {
        bars[..i].iter().rev().find_map(|b| close(b))
    } else {
        close(last)
    }
}

/// CHG/CHG% become our own measurement: the prior day's close versus the
/// current (after-hours included) price.
fn rebase(q: &mut Quote, prior: f64) {
    q.change = q.price - prior;
    q.change_pct = if prior > 0.0 {
        q.change / prior * 100.0
    } else {
        0.0
    }
}

/// The background poller: every cycle, pull the socket feed's latest state
/// for the subscribed symbols and fold it into the cache. TradingView is
/// the only market-data source — symbols the socket does not cover simply
/// have no quote (they read `pending`, then age like any gap).
pub fn spawn_poller(hub: Arc<Hub>, feed: Arc<crate::tvws::Feed>, candle_cache: Arc<candles::Cache>) {
    std::thread::spawn(move || {
        let base_ms: u64 = poll_base_ms(std::env::var("STOCK_POLL_MS").ok());
        loop {
            let started = std::time::Instant::now();
            let symbols = hub.subscribed();
            if !symbols.is_empty() {
                feed.set_symbols(&symbols);
                let (mut ws_quotes, _covered) = feed.take_for(&symbols);
                if !ws_quotes.is_empty() {
                    for (sym, q, _, _) in ws_quotes.iter_mut() {
                        if let Some(prior) = prior_close(&candle_cache, sym) {
                            rebase(q, prior);
                        }
                    }
                    hub.merge_ws(ws_quotes, "tv-ws");
                }
            }
            let elapsed = started.elapsed().as_millis() as u64;
            if elapsed < base_ms {
                std::thread::sleep(Duration::from_millis(base_ms - elapsed));
            }
        }
    });
}
/// The poll loop's base interval: 1 s default, never below 1 s — the SSE
/// streams push the cache at 1 Hz anyway, so a faster pull of the socket
/// feed's state would only spin (and no pull goes out when the set is
/// empty).
fn poll_base_ms(raw: Option<String>) -> u64 {
    raw.and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 1_000)
        .unwrap_or(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_floor_is_one_second() {
        assert_eq!(poll_base_ms(None), 1_000);
        assert_eq!(poll_base_ms(Some("200".into())), 1_000);
        assert_eq!(poll_base_ms(Some("999".into())), 1_000);
        assert_eq!(poll_base_ms(Some("abc".into())), 1_000);
        assert_eq!(poll_base_ms(Some("1000".into())), 1_000);
        assert_eq!(poll_base_ms(Some("2000".into())), 2_000);
    }

    fn bar(t: i64, c: f64) -> Value {
        json!({ "t": t, "o": c, "h": c, "l": c, "c": c, "v": 1.0 })
    }

    /// During today's session the newest bar is today's — the prior close
    /// is the bar before it.
    #[test]
    fn prior_close_is_the_bar_before_today() {
        let day = 1_797_811_200; // a UTC midnight
        let bars = vec![bar(day - 86_400, 100.0), bar(day, 105.0)];
        assert_eq!(prior_close_from(&bars, day), Some(100.0));
    }

    /// …including when today's bar is stamped at the 9:30 ET open rather
    /// than midnight (the tradingview convention).
    #[test]
    fn prior_close_handles_open_stamped_bars() {
        let day = 1_797_811_200;
        let bars = vec![bar(day - 86_400, 100.0), bar(day + 52_200, 105.0)];
        assert_eq!(prior_close_from(&bars, day), Some(100.0));
    }

    /// No bar for today yet (pre-market, or the source lags) — the newest
    /// close is the prior close itself.
    #[test]
    fn prior_close_is_the_newest_bar_when_today_has_none() {
        let day = 1_797_811_200;
        let bars = vec![bar(day - 2 * 86_400, 95.0), bar(day - 86_400, 100.0)];
        assert_eq!(prior_close_from(&bars, day), Some(100.0));
    }

    /// A bar without a real close is skipped: the prior close is the
    /// newest close before today's bar.
    #[test]
    fn prior_close_skips_bars_without_a_close() {
        let day = 1_797_811_200;
        let bars = vec![
            bar(day - 2 * 86_400, 95.0),
            bar(day - 86_400, 0.0),
            bar(day, 105.0),
        ];
        assert_eq!(prior_close_from(&bars, day), Some(95.0));
    }

    /// Nothing usable — no prior close to measure against.
    #[test]
    fn prior_close_is_none_without_a_real_close() {
        let day = 1_797_811_200;
        let bars = vec![bar(day, 0.0)];
        assert_eq!(prior_close_from(&bars, day), None);
        assert_eq!(prior_close_from(&[], day), None);
    }
}
