//! The watchlist's primary quote source: one long-lived TradingView quote
//! websocket — anonymous, push-per-trade — carrying the pre/post-market
//! prints the HTTP scanners freeze at the regular close.
//!
//! Protocol (probed, not guessed — see the sec-filings-era tv-quotes.js at
//! the repo root when this was written): length-prefixed frames
//! `~m~<len>~m~<json>` plus `~h~<n>` heartbeats that must be echoed; the
//! order is set_auth_token → chart_create_session → quote_create_session →
//! quote_set_fields → quote_add_symbols, and quote_set_fields is
//! all-or-nothing — one invalid field name and the server silently drops
//! the whole session. `qsd` pushes carry `p:[{n:"EXCH:TICKER", v:{…changed}}]`.
//!
//! The two price fields are the whole point: `lp` is the regular session's
//! last trade (frozen after the close), `rtc` the last trade of whichever
//! session is live now — so price = rtc ?? lp, and `current_session`
//! ("pre_market" / "regular" / "post_market" / "out_of_session") says which
//! is live. Non-US or secondary listings come back delayed with `rtc: null`;
//! they keep the regular close, same as before.
//!
//! Bare tickers resolve through symbol-search to their primary US listing
//! (ANT is NASDAQ:ANT, not the CSE cross-listing or a PYTH oracle feed);
//! whatever does not resolve simply has no quote — TradingView is the only
//! market-data source.
//! A handful of tickers name both a US stock and an instrument TradingView
//! carries on a continuous feed (a metal, oil, crypto) — `logos::alias`
//! settles those, because "primary US listing first" is how `GOLD` came back
//! as the NYSE-listed Gold.com, Inc. instead of gold. The same table drives
//! the candle, metadata and news lookups, so the whole page agrees.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::net;
use crate::quotes::Quote;

const WS_URL: &str = "wss://data.tradingview.com/socket.io/websocket?from=chart%2F&type=chart";
const SEARCH: &str = "https://symbol-search.tradingview.com/symbol_search/v3/";
const US_EXCHANGES: [&str; 8] = [
    "NYSE", "NASDAQ", "AMEX", "ARCA", "BATS", "CBOE", "OTC", "PINK",
];
/// Quote fields worth asking for — every name verified accepted; one
/// invalid name makes the server drop the session silently.
const FIELDS: [&str; 27] = [
    "lp",
    "lp_time",
    "rtc",
    "rtc_time",
    "ch",
    "chp",
    "volume",
    "bid",
    "ask",
    "bid_size",
    "ask_size",
    "prev_close_price",
    "open_price",
    "high_price",
    "low_price",
    "current_session",
    "update_mode",
    "is_tradable",
    "description",
    "local_description",
    "short_name",
    "exchange",
    "type",
    "pricescale",
    "minmov",
    "currency_code",
    "timezone",
];
/// A silent socket still wakes every N seconds so a changed symbol set is
/// picked up without waiting for the next push.
const READ_TIMEOUT_S: u64 = 20;
/// Unresolved symbols retry their lookup this often (search hiccups, new
/// listings the nightly map has not picked up).
const RESOLVE_RETRY_MS: u128 = 120_000;

/// The socket feed: what the watchlist asked for, what resolved, and the
/// newest state of every symbol the socket covers.
#[derive(Default)]
pub struct Feed {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// bare symbol → the watchlist's current ask
    want: Vec<String>,
    /// bare → "EXCH:TICKER"
    resolved: HashMap<String, String>,
    /// bare → last resolve attempt
    tried: HashMap<String, u128>,
    /// "EXCH:TICKER" → merged push fields, newest state
    raw: HashMap<String, Value>,
    /// what the live socket is subscribed to
    subscribed: Vec<String>,
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

impl Feed {
    pub fn new() -> Feed {
        Feed::default()
    }

    /// The poller hands over the desired symbol set every cycle.
    pub fn set_symbols(&self, syms: &[String]) {
        let mut inner = self.inner.lock().unwrap();
        if inner.want != syms {
            inner.want = syms.to_vec();
        }
    }

    /// Quotes for the symbols the socket covers, as
    /// (bare, quote, session, regular close); uncovered symbols are absent
    /// — there is no HTTP fallback, TradingView is the only source.
    pub fn take_for(
        &self,
        syms: &[String],
    ) -> (Vec<(String, Quote, String, f64)>, Vec<String>) {
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        let mut covered = Vec::new();
        for sym in syms {
            let Some(raw) = inner.raw.get(sym) else {
                continue;
            };
            let Some(quote) = build(raw) else {
                continue;
            };
            let session = raw
                .get("current_session")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let regular_close = raw.get("lp").and_then(|v| v.as_f64()).unwrap_or(0.0);
            covered.push(sym.clone());
            out.push((sym.clone(), quote, session, regular_close));
        }
        (out, covered)
    }

    fn set_subscribed(&self, syms: &[String]) {
        self.inner.lock().unwrap().subscribed = syms.to_vec();
    }
}

/// A merged push state → the wire quote. Price is rtc ?? lp; the change
/// measures against the regular close during pre/post (so an extended-hours
/// move reads as one) and against the previous close in the regular session
/// and while out_of_session (the frozen day move).
fn build(raw: &Value) -> Option<Quote> {
    let lp = raw.get("lp")?.as_f64()?;
    if lp <= 0.0 {
        return None;
    }
    let rtc = raw.get("rtc").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let price = if rtc > 0.0 { rtc } else { lp };
    let session = raw
        .get("current_session")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let prev_close = raw
        .get("prev_close_price")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let extended = session == "pre_market" || session == "post_market";
    let reference = if extended { lp } else { prev_close };
    let change = price - reference;
    let change_pct = if reference > 0.0 {
        change / reference * 100.0
    } else {
        0.0
    };
    let name = raw
        .get("description")
        .and_then(|v| v.as_str())
        .or_else(|| raw.get("short_name").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    Some(Quote {
        price,
        prev_close,
        change,
        change_pct,
        high: raw.get("high_price").and_then(|v| v.as_f64()).unwrap_or(0.0),
        low: raw.get("low_price").and_then(|v| v.as_f64()).unwrap_or(0.0),
        volume: raw.get("volume").and_then(|v| v.as_f64()).unwrap_or(0.0),
        currency: raw
            .get("currency_code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        name,
        market_time: raw
            .get("rtc_time")
            .and_then(|v| v.as_i64())
            .or_else(|| raw.get("lp_time").and_then(|v| v.as_i64()))
            .unwrap_or(0),
    })
}

/// The socket thread: reconnect with backoff, and while connected fold
/// every `qsd` push into the shared state.
pub fn spawn(feed: Arc<Feed>) {
    std::thread::spawn(move || {
        let mut backoff = Duration::from_secs(1);
        loop {
            match run(&feed) {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(e) => eprintln!("tvws: {e}"),
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
}

fn run(feed: &Arc<Feed>) -> Result<(), String> {
    let subscribed = resolve_all(feed);
    if subscribed.is_empty() {
        std::thread::sleep(Duration::from_secs(2));
        return Ok(());
    }
    let (mut ws, _) = connect()?;
    if let tungstenite::stream::MaybeTlsStream::Rustls(s) = ws.get_ref() {
        s.get_ref()
            .set_read_timeout(Some(Duration::from_secs(READ_TIMEOUT_S)))
            .map_err(|e| e.to_string())?;
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let cs = format!("cs_{nonce:x}");
    let qs = format!("qs_{nonce:x}");
    let send = |ws: &mut Ws, m: &str, p: Value| {
        let body: String = envelope(m, &p).to_string();
        ws.send(tungstenite::Message::Text(format!(
            "~m~{}~m~{}",
            body.len(),
            body
        ).into()))
        .map_err(|e| e.to_string())
    };
    send(&mut ws, "set_auth_token", json!(["unauthorized_user_token"]))?;
    send(&mut ws, "chart_create_session", json!([cs, ""]))?;
    send(&mut ws, "quote_create_session", json!([qs.clone()]))?;
    send(
        &mut ws,
        "quote_set_fields",
        json!([qs.clone()]
            .into_iter()
            .chain(FIELDS.iter().map(|f| f.to_string()))
            .collect::<Vec<String>>()),
    )?;
    // quote_add_symbols takes the session id first, then the symbols
    send(
        &mut ws,
        "quote_add_symbols",
        json!([qs]
            .into_iter()
            .chain(subscribed.iter().cloned())
            .collect::<Vec<String>>()),
    )?;
    feed.set_subscribed(&subscribed);

    // read loop: heartbeats echo, qsd pushes fold in, silence wakes to
    // reconcile the symbol set
    loop {
        let msg = match ws.read() {
            Ok(m) => m,
            Err(e) => {
                let silent = matches!(
                    &e,
                    tungstenite::Error::Io(io)
                        if matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                );
                if silent {
                    let inner = feed.inner.lock().unwrap();
                    let wanted: Vec<String> = inner
                        .want
                        .iter()
                        .filter_map(|s| inner.resolved.get(s).cloned())
                        .collect();
                    if wanted != inner.subscribed {
                        return Ok(()); // reconnect onto the new set
                    }
                    continue;
                }
                return Err(e.to_string());
            }
        };
        let text = match &msg {
            tungstenite::Message::Text(t) => t.to_string(),
            tungstenite::Message::Binary(b) => String::from_utf8_lossy(b).to_string(),
            tungstenite::Message::Close(_) => return Ok(()),
            _ => continue,
        };
        if text.starts_with("~h~") {
            let _ = ws.send(tungstenite::Message::Text(text.into()));
            continue;
        }
        for part in unframe(&text) {
            if part.starts_with("~h~") {
                let _ = ws.send(tungstenite::Message::Text(part.into()));
                continue;
            }
            let Ok(msgv) = serde_json::from_str::<Value>(&part) else {
                continue;
            };
            if msgv.get("m").and_then(|m| m.as_str()) != Some("qsd") {
                continue;
            }
            let Some(pushes) = msgv.get("p").and_then(|p| p.as_array()) else {
                continue;
            };
            let mut inner = feed.inner.lock().unwrap();
            for push in pushes {
                let Some(name) = push.get("n").and_then(|n| n.as_str()) else {
                    continue;
                };
                let Some(fields) = push.get("v").and_then(|v| v.as_object()) else {
                    continue;
                };
                // qsd names are EXCHANGE:TICKER — fold under the bare symbol
                let bare = inner
                    .resolved
                    .iter()
                    .find(|(_, q)| q.as_str() == name)
                    .map(|(b, _)| b.clone());
                let Some(bare) = bare else { continue };
                let slot = inner.raw.entry(bare).or_insert_with(|| json!({}));
                if let Some(slot) = slot.as_object_mut() {
                    for (k, v) in fields {
                        slot.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
}

/// The {m, p} envelope the protocol wraps every command in.
fn envelope(method: &str, params: &Value) -> Value {
    json!({ "m": method, "p": params })
}

/// `~m~<len>~m~<json>` frames out of one websocket text frame.
fn unframe(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(start) = body[i..].find("~m~") {
        let a = i + start;
        let Some(rel) = body[a + 3..].find("~m~") else { break };
        let len: usize = match body[a + 3..a + 3 + rel].parse() {
            Ok(n) => n,
            Err(_) => break,
        };
        let from = a + 3 + rel + 3;
        let to = (from + len).min(body.len());
        out.push(body[from..to].to_string());
        i = to;
    }
    out
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

fn connect() -> Result<(Ws, tungstenite::http::Response<Option<Vec<u8>>>), String> {
    let req = tungstenite::http::Request::builder()
        .uri(WS_URL)
        // tungstenite 0.30 sends the request as given: the upgrade headers
        // are the caller's job
        .header("host", "data.tradingview.com")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("user-agent", net::USER_AGENT)
        .header(
            "sec-websocket-key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("origin", "https://www.tradingview.com")
        .header("referer", "https://www.tradingview.com/")
        .body(())
        .map_err(|e| e.to_string())?;
    net::connect_ws(req).map_err(|e| e.to_string())
}

/// Resolve whatever the watchlist asks for that search knows, and return the
/// qualified symbols the socket should subscribe to.
fn resolve_all(feed: &Arc<Feed>) -> Vec<String> {
    let (want, mut resolved) = {
        let inner = feed.inner.lock().unwrap();
        (inner.want.clone(), inner.resolved.clone())
    };
    for sym in &want {
        if resolved.contains_key(sym) {
            continue;
        }
        let due = feed
            .inner
            .lock()
            .unwrap()
            .tried
            .get(sym)
            .map(|t| now_ms().saturating_sub(*t) >= RESOLVE_RETRY_MS)
            .unwrap_or(true);
        if !due {
            continue;
        }
        feed.inner.lock().unwrap().tried.insert(sym.clone(), now_ms());
        match resolve(sym) {
            Ok(q) => {
                resolved.insert(sym.clone(), q);
            }
            Err(e) => eprintln!("tvws: resolve {sym}: {e}"),
        }
    }
    feed.inner.lock().unwrap().resolved = resolved.clone();
    let mut subscribed: Vec<String> = Vec::new();
    for sym in &want {
        if let Some(q) = resolved.get(sym) {
            if !subscribed.contains(q) {
                subscribed.push(q.clone());
            }
        }
    }
    subscribed
}

/// bare / dashed ticker → "EXCHANGE:TICKER", primary US listing first
fn resolve(ticker: &str) -> Result<String, String> {
    if ticker.contains(':') {
        return Ok(ticker.to_uppercase());
    }
    if let Some(id) = crate::logos::alias(ticker) {
        return Ok(id.to_string());
    }
    let mut variants = vec![ticker.to_string()];
    if ticker.contains('-') {
        if ticker
            .rsplit('-')
            .next()
            .map(|s| s.len() >= 3)
            .unwrap_or(false)
        {
            variants.push(ticker.replace('-', ""));
        }
        variants.push(ticker.replace('-', "."));
    }
    let client = net::client();
    for text in &variants {
        let url = format!(
            "{SEARCH}?text={text}&hl=1&lang=en&search_type=undefined\
             &domain=production&sort_by_country=US"
        );
        let res = net::send(
            client
                .get(&url)
                .header("origin", "https://www.tradingview.com")
                .header("referer", "https://www.tradingview.com/"),
        )
        .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            eprintln!("tvws: search {text}: HTTP {}", res.status());
            continue;
        }
        let doc: Value = res.json().map_err(|e| e.to_string())?;
        let Some(symbols) = doc.get("symbols").and_then(|s| s.as_array()) else {
            eprintln!("tvws: search {text}: no symbols in response");
            continue;
        };
        let upper = text.to_uppercase();
        let mut hits: Vec<(i64, bool, Value)> = Vec::new();
        for s in symbols {
            let sym = strip_tags(s.get("symbol").and_then(|v| v.as_str()).unwrap_or(""))
                .to_uppercase();
            if sym == upper || sym == ticker.to_uppercase() {
                let primary = s
                    .get("is_primary_listing")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let us = US_EXCHANGES
                    .contains(&s.get("exchange").and_then(|v| v.as_str()).unwrap_or(""));
                hits.push((primary, us, s.clone()));
            }
        }
        // primary listing first, then a US venue — a cross-listing or an
        // oracle feed sorting first is how you end up quoting PYTH:ANT
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        if hits.is_empty() {
            eprintln!("tvws: search {text}: no exact hit among {} results", symbols.len());
        }
        if let Some((_, _, hit)) = hits.first() {
            let exchange = hit
                .get("source_id")
                .and_then(|v| v.as_str())
                .or_else(|| hit.get("exchange").and_then(|v| v.as_str()))
                .unwrap_or("");
            let symbol = strip_tags(hit.get("symbol").and_then(|v| v.as_str()).unwrap_or(""));
            if !exchange.is_empty() && !symbol.is_empty() {
                return Ok(format!("{exchange}:{}", symbol.to_uppercase()));
            }
        }
    }
    Err(format!("{ticker}: no exact TradingView match"))
}

/// `<em>NVDA</em>` → `NVDA`: keep the text, drop the tags.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        match rest[open..].find('>') {
            Some(close) => rest = &rest[open + close + 1..],
            None => {
                out.push_str(&rest[open..]);
                break;
            }
        }
    }
    out.push_str(rest);
    out
}
