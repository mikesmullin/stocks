//! Unofficial Yahoo Finance quote sources.
//!
//! Two endpoints, both keyless:
//!
//! * `v7/finance/quote` — **batch**: one request returns the whole watchlist,
//!   but it needs the cookie+crumb handshake (fc.yahoo.com → getcrumb). The
//!   crumb is refreshed automatically and the request retried once on 401/403.
//! * `v8/finance/chart` — **per symbol**, no auth at all. Used as the
//!   fallback whenever the batch path fails, so a broken crumb session
//!   degrades to N unauthenticated requests instead of to no quotes.
//!
//! Neither endpoint is documented or licensed; they are the reverse-engineered
//! feeds behind finance.yahoo.com (the same ones `yfinance` drives). Personal,
//! low-volume use only — the poller backs off by simply not hammering: one
//! cycle per `STOCK_POLL_MS` (default 1s), regardless of watchlist size,
//! because the batch path is a single request.

use std::time::Duration;

use crate::net;
use serde_json::Value;

pub struct Quote {
    pub price: f64,
    pub prev_close: f64,
    pub change: f64,
    pub change_pct: f64,
    pub high: f64,
    pub low: f64,
    pub volume: f64,
    pub currency: String,
    /// Company name — the chart endpoint does not carry one, so this may be
    /// empty; the client keeps the last name it saw.
    pub name: String,
    pub market_time: i64,
}

const TIMEOUT: Duration = Duration::from_secs(8);

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(net::USER_AGENT)
        .timeout(TIMEOUT)
        .build()
        .expect("reqwest client")
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0)
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn pct_encode(s: &str) -> String {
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

/// True when the error looks like Yahoo's IP-level throttle (429 / "Too
/// Many Requests"), as opposed to a per-symbol problem. On a throttle the
/// per-symbol chart fallback would hit the same wall, so the poller skips
/// it and simply backs off.
pub fn throttled(err: &str) -> bool {
    err.contains("429") || err.contains("Throttle") || err.contains("throttl")
}

fn clip(s: &str) -> String {
    if s.chars().count() > 140 {
        let head: String = s.chars().take(140).collect();
        format!("{head}…")
    } else {
        s.to_string()
    }
}

/// A cookie+crumb session for the batch quote endpoint.
pub struct Session {
    client: reqwest::blocking::Client,
    cookie: String,
    crumb: String,
}

impl Session {
    pub fn new() -> Session {
        let mut s = Session {
            client: http(),
            cookie: String::new(),
            crumb: String::new(),
        };
        s.bootstrap();
        s
    }

    /// Yahoo sets the A1/A3 cookies on fc.yahoo.com (the 404 is expected — the
    /// point is the `Set-Cookie` headers), then hands out a crumb.
    fn bootstrap(&mut self) {
        match net::send(self.client.get("https://fc.yahoo.com")) {
            Ok(resp) => {
                let mut cookie = String::new();
                for v in resp.headers().get_all("set-cookie") {
                    if let Ok(sv) = v.to_str() {
                        let pair = sv.split(';').next().unwrap_or("").trim();
                        if !pair.is_empty() {
                            if !cookie.is_empty() {
                                cookie.push_str("; ");
                            }
                            cookie.push_str(pair);
                        }
                    }
                }
                self.cookie = cookie;
            }
            Err(_) => {}
        }
        let mut req = self
            .client
            .get("https://query2.finance.yahoo.com/v1/test/getcrumb");
        if !self.cookie.is_empty() {
            req = req.header("cookie", &self.cookie);
        }
        if let Ok(resp) = net::send(req) {
            if let Ok(text) = resp.text() {
                let t = text.trim();
                if !t.is_empty() && !t.starts_with('<') {
                    self.crumb = t.to_string();
                }
            }
        }
    }

    fn quote_url(&self, symbols: &[String]) -> String {
        format!(
            "https://query2.finance.yahoo.com/v7/finance/quote?symbols={}&crumb={}",
            symbols.join(","),
            pct_encode(&self.crumb)
        )
    }

    fn send_quote_req(&self, url: &str) -> Result<Value, String> {
        let mut req = self.client.get(url);
        if !self.cookie.is_empty() {
            req = req.header("cookie", &self.cookie);
        }
        let resp = net::send(req).map_err(|e| format!("batch: {e}"))?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().map_err(|e| format!("batch body: {e}"))?;
        if status == 401 || status == 403 {
            return Err(format!("batch: HTTP {status} (crumb/cookie)"));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("batch json: {e}"))
    }

    /// One request for the whole watchlist; retries once with a fresh crumb.
    pub fn batch(
        &mut self,
        symbols: &[String],
    ) -> Result<(Vec<(String, Quote)>, &'static str), String> {
        let url = self.quote_url(symbols);
        let v = match self.send_quote_req(&url) {
            Ok(v) => v,
            Err(first) => {
                self.bootstrap();
                let url2 = self.quote_url(symbols);
                self.send_quote_req(&url2)
                    .map_err(|second| format!("{first}; retry: {second}"))?
            }
        };
        let results = v
            .pointer("/quoteResponse/result")
            .and_then(|r| r.as_array())
            .cloned()
            .ok_or_else(|| format!("batch: no result array: {}", clip(&v.to_string())))?;

        let mut out: Vec<(String, Quote)> = Vec::new();
        for r in &results {
            let Some(sym) = r.get("symbol").and_then(|s| s.as_str()) else {
                continue;
            };
            let Some(price) = r.get("regularMarketPrice").and_then(|x| x.as_f64()) else {
                continue; // no price → treated as unknown below
            };
            let prev = r
                .get("regularMarketPreviousClose")
                .and_then(|x| x.as_f64())
                .unwrap_or(price);
            let change = r
                .get("regularMarketChange")
                .and_then(|x| x.as_f64())
                .unwrap_or(price - prev);
            let pct = r
                .get("regularMarketChangePercent")
                .and_then(|x| x.as_f64())
                .unwrap_or_else(|| {
                    if prev != 0.0 {
                        change / prev * 100.0
                    } else {
                        0.0
                    }
                });
            out.push((
                sym.to_string(),
                Quote {
                    price,
                    prev_close: prev,
                    change,
                    change_pct: pct,
                    high: num(r, "regularMarketDayHigh"),
                    low: num(r, "regularMarketDayLow"),
                    volume: num(r, "regularMarketVolume"),
                    currency: str_field(r, "currency"),
                    name: r
                        .get("shortName")
                        .and_then(|x| x.as_str())
                        .or_else(|| r.get("longName").and_then(|x| x.as_str()))
                        .unwrap_or("")
                        .to_string(),
                    market_time: r
                        .get("regularMarketTime")
                        .and_then(|x| x.as_i64())
                        .unwrap_or(0),
                },
            ));
        }
        // Symbols Yahoo did not price at all are unknown tickers, not fetch
        // failures — record them so the client can say so instead of hanging.
        for sym in symbols {
            if !out.iter().any(|(s, _)| s == sym) {
                out.push((
                    sym.clone(),
                    Quote {
                        price: 0.0,
                        prev_close: 0.0,
                        change: 0.0,
                        change_pct: 0.0,
                        high: 0.0,
                        low: 0.0,
                        volume: 0.0,
                        currency: String::new(),
                        name: String::new(),
                        market_time: 0,
                    },
                ));
            }
        }
        Ok((out, "yahoo-batch"))
    }
}

/// Per-symbol fallback via `v8/finance/chart` — no auth, fetched in parallel.
pub fn chart_all(symbols: &[String]) -> Result<(Vec<(String, Quote)>, &'static str), String> {
    let client = http();
    let bag = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for sym in symbols {
            let sym = sym.clone();
            let client = &client;
            let bag = &bag;
            s.spawn(move || {
                if let Ok(q) = chart_one(client, &sym) {
                    bag.lock().unwrap().push((sym, q));
                }
            });
        }
    });
    let mut out = bag.into_inner().unwrap();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if out.is_empty() {
        return Err("chart: every symbol fetch failed".to_string());
    }
    // Same unknown-ticker convention as the batch path.
    for sym in symbols {
        if !out.iter().any(|(s, _)| s == sym) {
            out.push((
                sym.clone(),
                Quote {
                    price: 0.0,
                    prev_close: 0.0,
                    change: 0.0,
                    change_pct: 0.0,
                    high: 0.0,
                    low: 0.0,
                    volume: 0.0,
                    currency: String::new(),
                    name: String::new(),
                    market_time: 0,
                },
            ));
        }
    }
    Ok((out, "yahoo-chart"))
}

/// One daily candle.
#[derive(Clone)]
pub struct Candle {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
}

/// Daily OHLCV history via the keyless `v8/finance/chart` endpoint —
/// `range=3mo&interval=1d` (~65 daily bars). Same endpoint family as the
/// quotes chart fallback; browser UA required, no crumb/cookie.
pub fn candles(sym: &str, bars: usize) -> Result<Vec<Candle>, String> {
    let client = http();
    let range = if bars <= 12 { "1mo" } else { "3mo" };
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{sym}?range={range}&interval=1d"
    );
    let resp = net::send(client.get(&url)).map_err(|e| format!("{sym}: {e}"))?;
    let status = resp.status().as_u16();
    let v: Value = serde_json::from_slice(&resp.bytes().map_err(|e| format!("{sym}: {e}"))?)
        .map_err(|e| format!("{sym}: json {e}"))?;
    if status != 200 || v.pointer("/chart/error").is_some() {
        return Err(format!("{sym}: chart HTTP {status}"));
    }
    let result = v
        .pointer("/chart/result/0")
        .ok_or_else(|| format!("{sym}: no result"))?;
    let times = result
        .get("timestamp")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let quote = result
        .pointer("/indicators/quote/0")
        .cloned()
        .unwrap_or(Value::Null);
    let mut out = Vec::new();
    for (i, t) in times.iter().enumerate() {
        let Some(t) = t.as_i64() else { continue };
        let field = |key: &str| {
            quote
                .get(key)
                .and_then(|a| a.get(i))
                .and_then(|x| x.as_f64())
        };
        // Yahoo emits nulls on non-trading slots; skip those bars
        let (Some(o), Some(h), Some(l), Some(c)) =
            (field("open"), field("high"), field("low"), field("close"))
        else {
            continue;
        };
        out.push(Candle {
            t,
            o,
            h,
            l,
            c,
            v: field("volume").unwrap_or(0.0),
        });
    }
    if out.is_empty() {
        return Err(format!("{sym}: no candles in response"));
    }
    Ok(out)
}

fn chart_one(client: &reqwest::blocking::Client, sym: &str) -> Result<Quote, String> {
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{sym}?range=1d&interval=1m"
    );
    let resp = net::send(client.get(&url)).map_err(|e| format!("{sym}: {e}"))?;
    let status = resp.status().as_u16();
    let v: Value = serde_json::from_slice(&resp.bytes().map_err(|e| format!("{sym}: {e}"))?)
        .map_err(|e| format!("{sym}: json {e}"))?;
    if status != 200 || v.pointer("/chart/error").is_some() {
        return Err(format!("{sym}: chart HTTP {status}"));
    }
    let meta = v
        .pointer("/chart/result/0/meta")
        .ok_or_else(|| format!("{sym}: no meta"))?;
    let price = meta
        .get("regularMarketPrice")
        .and_then(|x| x.as_f64())
        .ok_or_else(|| format!("{sym}: no price"))?;
    let prev = meta
        .get("chartPreviousClose")
        .and_then(|x| x.as_f64())
        .or_else(|| meta.get("previousClose").and_then(|x| x.as_f64()))
        .unwrap_or(price);
    let change = meta
        .get("fulldayChange")
        .and_then(|x| x.as_f64())
        .unwrap_or(price - prev);
    let pct = meta
        .get("fulldayChangePercent")
        .and_then(|x| x.as_f64())
        .unwrap_or_else(|| {
            if prev != 0.0 {
                change / prev * 100.0
            } else {
                0.0
            }
        });
    Ok(Quote {
        price,
        prev_close: prev,
        change,
        change_pct: pct,
        high: num(meta, "regularMarketDayHigh"),
        low: num(meta, "regularMarketDayLow"),
        volume: num(meta, "regularMarketVolume"),
        currency: str_field(meta, "currency"),
        name: String::new(),
        market_time: meta
            .get("regularMarketTime")
            .and_then(|x| x.as_i64())
            .unwrap_or(0),
    })
}