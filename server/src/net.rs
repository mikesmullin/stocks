//! Outbound HTTP to remote servers (and the TradingView websocket handshake).
//!
//! Every request we send carries the User-Agent of the operator's Zen
//! browser, hardcoded per product decision. Captured 2026-12-11 by pointing
//! Zen at a local listener and reading the header it emitted:
//!
//!     Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0
//!
//! Do not scatter ad-hoc UA strings elsewhere: every module's client builder
//! references `USER_AGENT`, and the websocket handshake adds it as a header.
//!
//! The same centralisation paces the traffic: the whole server shares one
//! upstream budget of one request per second, so N tabs cost one request
//! per second, not N. Every upstream HTTP send and websocket handshake in
//! the process goes through `send` / `connect_ws` below (or calls `pace`
//! first); the gate sleeps only when the previous upstream request was less
//! than a second ago. Scope: internet-facing HTTP(S) and WS handshakes.
//! Local SQLite, server→client SSE, and frames on an already-open websocket
//! (heartbeats, subscription messages) are not requests and are unpaced.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0";

/// Minimum spacing between two upstream requests (the shared budget).
const MIN_GAP: Duration = Duration::from_secs(1);

/// When the last upstream request went out (None before the first one).
static LAST_UPSTREAM: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

/// Block until an upstream request may go out under the shared budget.
/// Leaf lock: takes nothing else while held, so calling it from any
/// blocking thread is deadlock-free. The mutex is held across the sleep,
/// so concurrent callers queue and their starts land ≥1 s apart by
/// construction — which also means a lone caller can never wait a full
/// second. Loud only when a caller was held back well past that (a real
/// pile-up); routine sub-second waits stay silent.
pub fn pace() {
    let arrived = Instant::now();
    let slot = LAST_UPSTREAM.get_or_init(|| Mutex::new(None));
    let mut last = slot.lock().unwrap();
    if let Some(prev) = *last {
        let elapsed = prev.elapsed();
        if elapsed < MIN_GAP {
            std::thread::sleep(MIN_GAP - elapsed);
        }
    }
    *last = Some(Instant::now());
    drop(last);
    let held_back = arrived.elapsed();
    if held_back > MIN_GAP + Duration::from_millis(500) {
        eprintln!(
            "upstream: paced +{}ms (shared ≤1 req/s budget)",
            held_back.as_millis()
        );
    }
}

/// The one client every remote request goes through, UA included.
pub fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("reqwest client")
}

/// Paced send: every upstream HTTP request in the process goes through
/// here, so the shared budget holds no matter which thread asks.
/// Do not call `.send()` directly on upstream builders.
pub fn send(
    req: reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::Response, reqwest::Error> {
    pace();
    req.send()
}

/// Paced websocket handshake: the HTTP Upgrade is an upstream request too.
pub fn connect_ws(
    req: tungstenite::http::Request<()>,
) -> Result<
    (
        tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
        tungstenite::http::Response<Option<Vec<u8>>>,
    ),
    tungstenite::Error,
> {
    pace();
    tungstenite::connect(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_spaces_requests_by_one_second() {
        pace();
        let t = Instant::now();
        pace();
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "second pace() returned after {:?}, budget not enforced",
            t.elapsed()
        );
    }
}