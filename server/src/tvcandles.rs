//! Candlestick history straight from tradingview.com (see tv-candles.js).
//!
//! There is no REST endpoint for history: the chart page streams bars over
//! an unauthenticated websocket, `wss://data.tradingview.com/socket.io/
//! websocket`. The wire format is length-prefixed frames
//! (`~m~<len>~m~<json>`) with `~h~<n>` heartbeats that must be echoed back
//! verbatim. One chart session per symbol:
//!
//!   set_auth_token    ["unauthorized_user_token"]   (anonymous is fine)
//!   chart_create_session ["cs_<rand>", ""]
//!   resolve_symbol    [cs, "sds_sym_1", "={adjustment,symbol}"]
//!   create_series     [cs, "sds_1", "s1", "sds_sym_1", "1D", bars, ""]
//!
//! and `timescale_update` frames carry the bars in `p[1].<sds>.s[].v`
//! (`[t,o,h,l,c,v]`), finished by `series_completed`. A bare ticker first
//! goes through symbol-search (logos.rs) for its `EXCHANGE:TICKER` id.
//!
//! TradingView is the primary candle source because it is the one feed that
//! neither of the other two throttles: nasdaq and yahoo have each 429'd this
//! box at various points, and tv sits behind the same symbol-search the logos
//! already use successfully.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tungstenite::Message;

use crate::logos;
use crate::net;
use crate::yahoo::Candle;

const WS_URL: &str =
    "wss://data.tradingview.com/socket.io/websocket?from=chart%2F&type=chart";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// ~65 trading days ≈ 3 months of daily bars.

/// Daily candles for `sym` via TradingView; first candidate id that works.
pub fn candles(sym: &str, bars: usize) -> Result<(Vec<Candle>, &'static str), String> {
    let client = logos::client();
    let mut hits = Vec::new();
    for variant in logos::variants(sym) {
        hits = logos::hits(&client, &variant, sym);
        if !hits.is_empty() {
            break;
        }
    }
    let candidates = logos::candidates(sym, &hits);
    if candidates.is_empty() {
        return Err(format!("{sym}: no exact TradingView match"));
    }
    let mut last_err = String::new();
    for cand in &candidates {
        match session(cand, "1D", bars) {
            Ok(cs) => return Ok((cs, "tradingview")),
            Err(e) => {
                eprintln!("[candles] tradingview {cand}: {e}");
                last_err = format!("{cand}: {e}");
            }
        }
    }
    Err(if last_err.is_empty() {
        format!("{sym}: tradingview returned no bars")
    } else {
        last_err
    })
}

fn frame(m: &str, p: Value) -> Message {
    let body = json!({ "m": m, "p": p }).to_string();
    Message::Text(format!("~m~{}~m~{}", body.len(), body).into())
}

/// Split a websocket message body into individual frame payloads.
fn unframe(body: &str) -> Vec<String> {
    let b = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && b[i..].starts_with(b"~m~") {
        let Some(rel) = b[i + 3..].windows(3).position(|w| w == b"~m~") else { break };
        let len_at = i + 3 + rel;
        let Ok(len_str) = std::str::from_utf8(&b[i + 3..len_at]) else { break };
        let Ok(len) = len_str.parse::<usize>() else { break };
        let start = len_at + 3;
        let end = (start + len).min(b.len());
        out.push(String::from_utf8_lossy(&b[start..end]).into_owned());
        i = end;
    }
    out
}

/// Every `[t,o,h,l,c,v]` hanging off `p[1]`, in any of the two shapes the
/// protocol uses (`{s:[{v:[..]}]}` per series chunk, or `{v:[..]}`).
fn bars_in(msg: &Value) -> Vec<[f64; 6]> {
    let Some(p1) = msg.pointer("/p/1").and_then(|x| x.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for v in p1.values() {
        let Some(v) = v.as_object() else { continue };
        if let Some(arr) = v.get("s").and_then(|x| x.as_array()) {
            for b in arr {
                if let Some(bar) = b.get("v").and_then(|x| x.as_array()) {
                    push6(bar, &mut out);
                }
            }
        }
        if let Some(bar) = v.get("v").and_then(|x| x.as_array()) {
            push6(bar, &mut out);
        }
    }
    out
}

fn push6(bar: &[Value], out: &mut Vec<[f64; 6]>) {
    if bar.len() < 5 {
        return;
    }
    let mut n = [0.0f64; 6];
    for (i, slot) in n.iter_mut().enumerate() {
        match bar.get(i).and_then(|x| x.as_f64()) {
            Some(f) => *slot = f,
            // the volume leg is optional; the other five are not
            None if i < 5 => return,
            None => {}
        }
    }
    if n[..5].iter().all(|x| x.is_finite()) {
        out.push(n);
    }
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// One chart session → daily bars, oldest first.
fn session(cand: &str, resolution: &str, bars: usize) -> Result<Vec<Candle>, String> {
    let req = tungstenite::http::Request::builder()
        .uri(WS_URL)
        // tungstenite 0.30 sends the request as given: the upgrade headers
        // (Host/Connection/Upgrade/version/key) are the caller's job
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
    // connect() generates the websocket upgrade headers; the read timeout goes
    // on afterwards through the rustls stream's inner TcpStream
    let (mut ws, _resp) = net::connect_ws(req).map_err(|e| e.to_string())?;
    if let tungstenite::stream::MaybeTlsStream::Rustls(s) = ws.get_mut() {
        s.get_ref()
            .set_read_timeout(Some(TIMEOUT))
            .map_err(|e| e.to_string())?;
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let cs = format!("cs_{nonce:x}");

    let send = |ws: &mut Ws, m: &str, p: Value| -> Result<(), String> {
        ws.send(frame(m, p)).map_err(|e| e.to_string())
    };
    send(&mut ws, "set_auth_token", json!(["unauthorized_user_token"]))?;
    send(&mut ws, "chart_create_session", json!([cs, ""]))?;
    send(
        &mut ws,
        "resolve_symbol",
        json!([cs, "sds_sym_1", format!("={}", json!({ "adjustment": "splits", "symbol": cand }))]),
    )?;
    send(
        &mut ws,
        "create_series",
        json!([cs, "sds_1", "s1", "sds_sym_1", resolution, bars, ""]),
    )?;

    let mut seen: HashMap<i64, Candle> = HashMap::new();
    loop {
        let msg = match ws.read() {
            Ok(m) => m,
            // read timeout: settle with whatever arrived (the script's timer
            // does the same); a bare timeout with no bars is an error
            Err(tungstenite::Error::Io(ref io))
                if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                break;
            }
            Err(e) => return finish(&seen, Err(format!("ws: {e}"))),
        };
        let Some(body) = text_of(&msg) else { continue };
        if body.starts_with("~h~") {
            let _ = ws.send(Message::Text(body.into()));
            continue;
        }
        for part in unframe(&body) {
            if part.starts_with("~h~") {
                let _ = ws.send(Message::Text(part.into()));
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&part) else { continue };
            for [t, o, h, l, c, vol] in bars_in(&v) {
                seen.entry(t as i64).or_insert(Candle {
                    t: t as i64,
                    o,
                    h,
                    l,
                    c,
                    v: vol,
                });
            }
            match v.get("m").and_then(|x| x.as_str()) {
                Some("series_completed") => {
                    return finish(
                        &seen,
                        if seen.is_empty() {
                            Err("no bars returned".into())
                        } else {
                            Ok(())
                        },
                    )
                }
                Some("symbol_error") | Some("series_error") => {
                    return finish(&seen, Err(v.pointer("/p/2").and_then(|x| x.as_str()).unwrap_or("series error").to_string()));
                }
                Some("critical_error") => return finish(&seen, Err("critical error".into())),
                _ => {}
            }
        }
    }
    finish(
        &seen,
        if seen.is_empty() {
            Err("no bars returned".into())
        } else {
            Ok(())
        },
    )
}

fn finish(
    seen: &HashMap<i64, Candle>,
    res: Result<(), String>,
) -> Result<Vec<Candle>, String> {
    res?;
    let mut v: Vec<Candle> = seen.values().cloned().collect();
    v.sort_by_key(|c| c.t);
    Ok(v)
}

fn text_of(msg: &Message) -> Option<String> {
    match msg {
        Message::Text(t) => Some(t.as_str().to_string()),
        Message::Binary(b) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}