//! stock-server — the rustex1 devserver with a quote feed bolted on.
//!
//! Everything generic (static files, HMR websocket, wasm rebuild-on-save,
//! /api/status, /api/builds, SPA fallback) comes from `vendor/rustex1/
//! devserver`. This binary only adds:
//!
//!   GET /api/quotes?symbols=AAPL,MSFT   SSE, one snapshot frame per second
//!   GET /api/quotes.json?symbols=…      the same snapshot as plain JSON
//!   GET/POST /api/watchlist             shared watchlist persisted in sqlite
//!
//! and the background poller that keeps the cache fed from the TradingView
//! socket feed.

mod ask;
mod candles;
mod filings;
mod logos;
mod metadata;
mod news;
mod net;
mod newsroom;
mod quotes;
mod tvcandles;
mod tvws;
mod watchlist;

use std::path::Path;
use std::sync::Arc;

use rustex1_devserver::{args_to_config, Config, Server};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start =
        std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let (config, rebuild) = args_to_config(&args, Config::discover(&start));

    let hub = Arc::new(quotes::Hub::new());
    // the TradingView quote socket: live US equity prices, extended hours
    // included; the HTTP poller behind it fills whatever it does not cover
    let feed = Arc::new(tvws::Feed::new());
    tvws::spawn(Arc::clone(&feed));
    // the poller rebases CHG/CHG% onto the prior day's close, so
    // the candles cache is shared with the chart's route below
    let candle_cache = Arc::new(candles::Cache::new());
    quotes::spawn_poller(Arc::clone(&hub), Arc::clone(&feed), Arc::clone(&candle_cache));

    let mut server = Server::new(config);

    // Global watchlist persisted in sqlite (one ordered list for all users).
    let watchlist = Arc::new(watchlist::Watchlist::new());
    let wl = Arc::clone(&watchlist);
    server = server.api("/api/watchlist", move |_state, req| match req.method.as_str() {
        "GET" | "HEAD" => wl.get(),
        "POST" | "PUT" => match req.json() {
            Some(body) => wl.put(&body),
            None => serde_json::json!({ "ok": false, "error": "expected a JSON body" }),
        },
        _ => serde_json::json!({ "ok": false, "error": "method not allowed" }),
    });

    // SSE stream — the watchlist's live feed.
    let sse_hub = Arc::clone(&hub);
    server = server.raw("/api/quotes", move |_state, req, out| {
        quotes::serve_sse(&sse_hub, req, out);
    });

    // Daily candlestick history for the chart (cached server-side).
    server = server.api("/api/candles", move |_state, req| {
        let sym = quotes::parse_symbols(&req.param("symbol").unwrap_or_default())
            .into_iter()
            .next()
            .unwrap_or_default();
        if sym.is_empty() {
            return serde_json::json!({
                "ok": false,
                "error": "no symbol — try /api/candles?symbol=AAPL",
            });
        }
        let range = req.param("range").unwrap_or_default();
        let interval = req.param("interval").unwrap_or_default();
        if req.param("refresh").as_deref() == Some("1") {
            candles::refresh(&candle_cache, &sym, &range, &interval)
        } else if req.param("cached").as_deref() == Some("1") {
            candles::stored_only(&candle_cache, &sym, &range, &interval)
        } else {
            candles::handle(&candle_cache, &sym, &range, &interval)
        }
    });

    // Same data as plain JSON, for curl and for debugging the feed without
    // opening the page.
    let json_hub = Arc::clone(&hub);
    server = server.api("/api/quotes.json", move |_state, req| {
        let symbols = quotes::parse_symbols(&req.param("symbols").unwrap_or_default());
        if symbols.is_empty() {
            return serde_json::json!({
                "ok": false,
                "error": "no symbols — try /api/quotes.json?symbols=AAPL,MSFT",
                "subscribed": json_hub.subscribed(),
            });
        }
        let payload = json_hub.snapshot(&symbols);
        serde_json::from_str(&payload).unwrap_or_else(|_| serde_json::json!({ "ok": false }))
    });

    // Symbol logos as SVG bytes (TradingView symbol-search, blob-cached).
    let logo_cache = Arc::new(logos::Logos::new());
    let logos = Arc::clone(&logo_cache);
    server = server.raw("/api/logo", move |_state, req, out| {
        let sym = quotes::parse_symbols(&req.param("symbol").unwrap_or_default())
            .into_iter()
            .next()
            .unwrap_or_default();
        let (ctype, cache, bytes) = logos.serve(&sym);
        let _ = out.start(200, &[("content-type", ctype), ("cache-control", cache)]);
        let _ = out.chunk(&bytes);
        let _ = out.finish();
    });

    // EDGAR documents for the filings pane's iframe. sec.gov answers
    // X-Frame-Options: SAMEORIGIN, so the bytes come through here and the
    // iframe is same-origin; scripts off, Archives host only.
    server = server.raw("/api/filing-doc", move |_state, req, out| {
        let url = req.param("u").unwrap_or_default();
        match filings::doc(&url) {
            Ok((ctype, bytes)) => {
                let _ = out.start(
                    200,
                    &[
                        ("content-type", ctype.as_str()),
                        ("content-security-policy", "script-src 'none'; object-src 'none'"),
                        ("cache-control", "private, max-age=86400"),
                    ],
                );
                let _ = out.chunk(&bytes);
            }
            Err(e) => {
                let _ = out.start(502, &[("content-type", "text/html")]);
                let _ = out.chunk(format!("<p style=\"font:14px monospace;padding:12px\">{e}</p>").as_bytes());
            }
        }
        let _ = out.finish();
    });

    // static per-symbol metadata (TradingView symbol pages, sqlite-cached)
    let meta_cache = Arc::new(metadata::Cache::new());
    let mc = Arc::clone(&meta_cache);
    server = server.api("/api/metadata", move |_state, req| {
        let sym = quotes::parse_symbols(&req.param("symbol").unwrap_or_default())
            .into_iter()
            .next()
            .unwrap_or_default();
        if sym.is_empty() {
            return serde_json::json!({ "ok": false, "error": "no symbol" });
        }
        metadata::handle(&mc, &sym)
    });

    // latest headlines per symbol (tradingview news feed, 15-min cache)
    let news_cache = Arc::new(news::Cache::new());
    let nc = Arc::clone(&news_cache);
    server = server.api("/api/news", move |_state, req| {
        let sym = quotes::parse_symbols(&req.param("symbol").unwrap_or_default())
            .into_iter()
            .next()
            .unwrap_or_default();
        if sym.is_empty() {
            return serde_json::json!({ "ok": false, "error": "no symbol" });
        }
        news::handle(&nc, &sym, req.param("refresh").as_deref() == Some("1"))
    });

    // EDGAR filing list per symbol (data.sec.gov submissions index, day cache)
    let filings_cache = Arc::new(filings::Cache::new());
    let fc = Arc::clone(&filings_cache);
    server = server.api("/api/filings", move |_state, req| {
        let sym = quotes::parse_symbols(&req.param("symbol").unwrap_or_default())
            .into_iter()
            .next()
            .unwrap_or_default();
        if sym.is_empty() {
            return serde_json::json!({ "ok": false, "error": "no symbol" });
        }
        filings::handle(&fc, &sym)
    });

    // newsroom: the agent-extracted article text for one headline url
    // (agl agent + fetch tool; sqlite-cached for a day)
    let article_cache = Arc::new(newsroom::Cache::new());
    let ac = Arc::clone(&article_cache);
    server = server.api("/api/newsroom", move |_state, req| {
        let url = req.param("url").unwrap_or_default();
        let title = req.param("title").unwrap_or_default();
        newsroom::handle(&ac, &url, &title)
    });

    // newsroom follow-ups: an agl agent whose primary tool is the
    // operator's web-researcher (MCP stdio); the reply is the agent's prose.
    // The agent is grounded in the live context (article, headlines, info,
    // quote) pulled from the same caches the board renders from.
    let ask_hub = Arc::clone(&hub);
    let ask_news = Arc::clone(&news_cache);
    let ask_meta = Arc::clone(&meta_cache);
    let ask_room = Arc::clone(&article_cache);
    let ask_filings = Arc::clone(&filings_cache);
    let ask_sessions = Arc::new(ask::Sessions::new());
    let ask_del_sessions = Arc::clone(&ask_sessions);
    let ask_log_sessions = Arc::clone(&ask_sessions);
    let ask_counts_sessions = Arc::clone(&ask_sessions);
    server = server.api("/api/ask", move |_state, req| {
        ask::handle(req, &ask_sessions, &ask_hub, &ask_news, &ask_meta, &ask_room, &ask_filings)
    });
    // the cached follow-up thread for one article, so a refresh re-renders it
    server = server.api("/api/asklog", move |_state, req| {
        let url = req.param("url").unwrap_or_default();
        ask::asklog(&ask_log_sessions, &url)
    });
    // drop one cached follow-up turn (and reset the thread's context)
    server = server.api("/api/askdel", move |_state, req| {
        let url = req.param("url").unwrap_or_default();
        let idx = req
            .param("idx")
            .unwrap_or_default()
            .parse::<usize>()
            .unwrap_or(usize::MAX);
        ask::handle_del(&ask_del_sessions, &url, idx)
    });
    // question counts per article, for the headline rail's indicator
    server = server.api("/api/askcounts", move |_state, _req| {
        ask::counts(&ask_counts_sessions)
    });

    if rebuild {
        server = server.rebuild_on_start();
    }
    server.run();
}