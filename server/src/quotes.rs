//! The quote hub: who is subscribed to what, the latest cache, and the
//! background poller that keeps the cache fresh.
//!
//! Clients connect with `GET /api/quotes?symbols=AAPL,MSFT` and receive one
//! SSE `data:` frame per second holding a snapshot of their symbols. The
//! poller fetches the **union** of all subscribed symbols once per cycle —
//! one batch request no matter how many tabs are open — and every connected
//! stream serves from the same cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rustex1_devserver::{Request, Stream};
use serde_json::{json, Map};

use crate::candles;
use crate::nasdaq;
use crate::yahoo::{self, Quote};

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

    pub fn merge(&self, quotes: Vec<(String, Quote)>, source: &str) {
        let mut inner = self.inner.lock().unwrap();
        let ts = now_ms();
        for (sym, quote) in quotes {
            inner.cache.insert(
                sym,
                Entry {
                    quote,
                    fetched_ms: ts,
                    source: source.to_string(),
                    session: String::new(),
                    regular_close: 0.0,
                },
            );
        }
        inner.source = source.to_string();
        inner.error.clear();
        inner.seq += 1;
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

    pub fn set_error(&self, msg: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.error = msg.to_string();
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

/// The last daily candle's open with a real price — the chart's own
/// "last day" — or None when nothing is cached or fetchable.
fn day_open(cache: &candles::Cache, sym: &str) -> Option<f64> {
    let v = candles::handle(cache, sym);
    let bars = v.get("candles").and_then(|c| c.as_array())?;
    bars.iter().rev().find_map(|b| {
        b.get("o").and_then(|o| o.as_f64())
            .filter(|o| *o > 0.0)
    })
}

/// CHG/CHG% become our own measurement: the last daily candle's open
/// versus the current (after-hours included) price.
fn rebase(q: &mut Quote, open: f64) {
    q.change = q.price - open;
    q.change_pct = if open > 0.0 {
        q.change / open * 100.0
    } else {
        0.0
    }
}

/// The background poller: every cycle, fetch the union of subscribed symbols
/// (batch first, chart fallback) and fold the result into the cache.
pub fn spawn_poller(hub: Arc<Hub>, feed: Arc<crate::tvws::Feed>, candle_cache: Arc<candles::Cache>) {
    std::thread::spawn(move || {
        let base_ms: u64 = poll_base_ms(std::env::var("STOCK_POLL_MS").ok());
        // Upstream throttles free endpoints (429 / `chart.error`) once they
        // are hammered, so a failing cycle doubles the interval — capped at
        // 30 s — and a succeeding cycle resets it. The SSE streams keep
        // pushing the cache at 1 Hz either way; quotes age into `stale`
        // while the backoff rides out the throttle.
        let mut cur_ms = base_ms;
        let mut session = yahoo::Session::new();
        loop {
            let started = std::time::Instant::now();
            let symbols = hub.subscribed();
            if !symbols.is_empty() {
                // the socket feed first: US equities live, extended hours
                // included; HTTP fills whatever it does not cover
                feed.set_symbols(&symbols);
                let (mut ws_quotes, covered) = feed.take_for(&symbols);
                if !ws_quotes.is_empty() {
                    for (sym, q, _, _) in ws_quotes.iter_mut() {
                        if let Some(open) = day_open(&candle_cache, sym) {
                            rebase(q, open);
                        }
                    }
                    hub.merge_ws(ws_quotes, "tv-ws");
                }
                let rest: Vec<String> = symbols
                    .iter()
                    .filter(|s| !covered.contains(s))
                    .cloned()
                    .collect();
                if rest.is_empty() {
                    cur_ms = base_ms;
                } else {
                    match session.batch(&rest) {
                        Ok((mut quotes, source)) => {
                            for (sym, q) in quotes.iter_mut() {
                                if let Some(open) = day_open(&candle_cache, sym) {
                                    rebase(q, open);
                                }
                            }
                            hub.merge(quotes, source);
                            cur_ms = base_ms;
                        }
                        Err(batch_err) => {
                            // a throttle means the per-symbol chart hits the
                            // same wall — skip it and go to another host
                            let mut done = false;
                            if !yahoo::throttled(&batch_err) {
                                if let Ok((mut quotes, source)) = yahoo::chart_all(&rest) {
                                    for (sym, q) in quotes.iter_mut() {
                                        if let Some(open) = day_open(&candle_cache, sym) {
                                            rebase(q, open);
                                        }
                                    }
                                    hub.merge(quotes, source);
                                    done = true;
                                }
                            }
                            if done {
                                cur_ms = base_ms;
                            } else {
                                // nasdaq is a different host: the feed
                                // survives a Yahoo throttle instead of going
                                // stale
                                match nasdaq::quotes(&rest) {
                                    Ok((mut quotes, source)) => {
                                        for (sym, q) in quotes.iter_mut() {
                                            if let Some(open) = day_open(&candle_cache, sym) {
                                                rebase(q, open);
                                            }
                                        }
                                        hub.merge(quotes, source);
                                        cur_ms = base_ms;
                                    }
                                    Err(nasdaq_err) => {
                                        hub.set_error(&format!("{batch_err} | {nasdaq_err}"));
                                        cur_ms = (cur_ms * 2).min(30_000);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let elapsed = started.elapsed().as_millis() as u64;
            if elapsed < cur_ms {
                std::thread::sleep(Duration::from_millis(cur_ms - elapsed));
            }
        }
    });
}
/// The poll loop's base interval: 1 s default, never below 1 s — the loop
/// must not outrun the shared upstream budget (net::pace) whatever
/// STOCK_POLL_MS asks for, so at most one fetch round per second goes out
/// while subscribers exist (and none goes out when the set is empty).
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
}
