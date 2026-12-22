//! The live feed: one `EventSource` per boot, painting quotes straight into
//! the DOM.
//!
//! This module is the M-JS.md "fast component" pattern applied to a quote
//! board. m-js owns the tree (rows appear/disappear as the ticker list
//! changes); this module owns the *values*:
//!
//! - quote payloads never touch a store — no 1 Hz redraws, ever;
//! - each tick writes only text nodes and `data-*` attributes on cached
//!   element handles (`.q-price`, `.q-change`, …), never structure;
//! - row handles are cached per symbol and re-queried when a redraw
//!   detaches them (`isConnected` check);
//! - every callback checks `lifecycle::am_current()`, so a superseded
//!   instance (after an HMR swap) stops painting instead of fighting the
//!   new one;
//! - the open stream is parked on `window.__STOCK_ES__` so the *next* boot
//!   can close it — old instances cannot leak connections.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use wasm_bindgen::prelude::*;

use rustex1_kit::{js, lifecycle, mjs};

use crate::{fmt, store};

thread_local! {
    /// Per-symbol cell handles, re-validated against the live DOM each tick.
    static ROWS: RefCell<HashMap<String, RowHandles>> = RefCell::new(HashMap::new());
    /// Per-symbol tick-flash state. Kept in its own map (mutated in place via
    /// `entry().or_default()`) because the row-handle cache hands out clones.
    static FLASHES: RefCell<HashMap<String, crate::flash::PriceFlash>> =
        RefCell::new(HashMap::new());
    /// Last upstream error string painted, so the error line only rewrites
    /// when it actually changes.
    static LAST_ERR: RefCell<String> = RefCell::new(String::new());
    /// The event closures, kept alive for the life of the stream — a dropped
    /// JsValue would drop the wasm closure behind it.
    static HANDLERS: RefCell<Vec<JsValue>> = RefCell::new(Vec::new());
    /// Date#getTimezoneOffset(), cached (NaN = not yet computed).
    static TZ: Cell<f64> = Cell::new(f64::NAN);
    /// Latest quote values per symbol — (price, change, changePct). The
    /// column sort needs them and quote values never enter the store, so
    /// they live here, next to the row-handle cache.
    static VALS: RefCell<HashMap<String, (f64, f64, f64)>> = RefCell::new(HashMap::new());

    /// The MutationObserver re-asserting the sort on row re-renders, kept
    /// alive so the wasm closure behind it survives.
    static ROWS_OBS: RefCell<Vec<JsValue>> = RefCell::new(Vec::new());
    static ROWS_WATCHED: Cell<bool> = Cell::new(false);
}

#[derive(Clone)]
struct RowHandles {
    row: JsValue,
    price: Option<JsValue>,
    chg: Option<JsValue>,
    pctp: Option<JsValue>,
    /// the symbol element — carries the company name as a native tooltip
    sym_el: Option<JsValue>,
}

/// Called from `App::started` — close whatever the previous boot opened,
/// then subscribe to the current ticker list.
pub fn spawn() {
    close_existing();
    open();
}

/// Called after the ticker list changes (add/remove): drop the cached row
/// handles and reconnect with the new symbol set.
pub fn reopen() {
    ROWS.with(|r| r.borrow_mut().clear());
    FLASHES.with(|f| f.borrow_mut().clear());
    LAST_ERR.with(|e| e.borrow_mut().clear());
    close_existing();
    open();
}

fn close_existing() {
    let g = js::global();
    let old = js::get(&g, "__STOCK_ES__");
    if !js::is_missing(&old) {
        js::call(&old, "close", &[]);
        js::set(&g, "__STOCK_ES__", &JsValue::UNDEFINED);
    }
}

fn open() {
    let syms = store::symbols();
    if syms.is_empty() {
        store::set_status("empty", "idle");
        return;
    }
    store::set_status("connecting", "busy");

    let url = format!("/api/quotes?symbols={}", syms.join(","));
    let es = match web_sys::EventSource::new(&url) {
        Ok(es) => es,
        Err(e) => {
            js::error(&format!("[stock] EventSource: {}", js::describe(&e)));
            store::set_status("error", "err");
            return;
        }
    };
    let es_js: JsValue = es.clone().into();

    let onopen = js::fn1(|_ev| {
        if lifecycle::am_current() {
            store::set_status("live", "ok");
        }
        JsValue::UNDEFINED
    });
    let onerror = js::fn1(|_ev| {
        // EventSource reconnects on its own (the server sends `retry: 1000`);
        // this only reflects the state on the badge.
        if lifecycle::am_current() {
            store::set_status("reconnecting", "warn");
        }
        JsValue::UNDEFINED
    });
    let onmessage = js::fn1(|ev| {
        if !lifecycle::am_current() {
            return JsValue::UNDEFINED;
        }
        if let Some(data) = js::get(&ev, "data").as_string() {
            paint(&data);
        }
        JsValue::UNDEFINED
    });

    HANDLERS.with(|h| {
        let mut h = h.borrow_mut();
        h.push(onopen.clone());
        h.push(onerror.clone());
        h.push(onmessage.clone());
        let n = h.len();
        js::set(&es_js, "onopen", &h[n - 3]);
        js::set(&es_js, "onerror", &h[n - 2]);
        js::set(&es_js, "onmessage", &h[n - 1]);
    });

    // the next boot closes whatever this instance opened
    js::set(&js::global(), "__STOCK_ES__", &es_js);
}

/// The latest price the feed carried for `sym`, if any — the chart uses
/// this to fold the live quote into its last candle the moment it paints,
/// instead of waiting for the next SSE frame.
pub fn latest_price(sym: &str) -> Option<f64> {
    VALS.with(|v| v.borrow().get(sym).map(|t| t.0))
}

/// One SSE payload → a handful of direct DOM writes. No store writes.
fn paint(data: &str) {
    let Ok(v) = js_sys::JSON::parse(data) else {
        return;
    };

    // header meta — three cached-node writes per tick
    if let Some(el) = js::query("[data-clock]") {
        let ts = js::get_num(&v, "ts") as i64;
        js::set_text(&el, &fmt::clock(ts, tz_offset_min()));
    }
    if let Some(el) = js::query("[data-source]") {
        let src = js::get_str(&v, "source");
        if !src.is_empty() {
            js::set_text(&el, &src);
        }
    }
    if let Some(el) = js::query("[data-feederr]") {
        let err = js::get_str(&v, "error");
        let changed = LAST_ERR.with(|le| {
            let mut le = le.borrow_mut();
            if *le == err {
                false
            } else {
                *le = err.to_string();
                true
            }
        });
        if changed {
            js::set_text(&el, &err);
            if err.is_empty() {
                let _ = js::call(&el, "removeAttribute", &[JsValue::from_str("hidden")]);
            } else {
                js::set_attr(&el, "hidden", "");
            }
        }
    }

    // rows — scoped to the live feed so storybook demo rows stay untouched
    let quotes = js::get(&v, "quotes");
    let Some(rows) = js::query_all("[data-feed] [data-q]") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    // Each row carries its own session: on a weekend board a frozen equity
    // sits next to a live crypto print, and a single label taken from the
    // first row calls both of them "out_of_session". The quotes head keeps
    // one session — the charted symbol's when there is one.
    let sel = store::selected();
    let mut head_session = String::new();
    let mut sel_session = String::new();
    let now_ts = js::get_num(&v, "ts") as i64;
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        let sym = js::call(&row, "getAttribute", &[JsValue::from_str("data-q")])
            .as_string()
            .unwrap_or_default();
        if sym.is_empty() {
            continue;
        }
        let q = js::get(&quotes, &sym);
        if js::is_missing(&q) {
            continue; // pending — first poll cycle in flight; keep placeholders
        }
        let q_session = js::get_str(&q, "session");
        if head_session.is_empty() {
            head_session = q_session.clone();
        }
        if !q_session.is_empty() && sym == sel {
            sel_session = q_session.clone();
        }

        VALS.with(|v| {
            v.borrow_mut().insert(
                sym.clone(),
                (
                    js::get_num(&q, "price"),
                    js::get_num(&q, "change"),
                    js::get_num(&q, "changePct"),
                ),
            );
        });

        let state = js::get_str(&q, "state");
        let h = handles_for(&sym, &row);
        // per-row session → the closed-market de-emphasis in styles.css
        js::set_attr(&h.row, "data-session", &q_session);

        let dir = match state.as_str() {
            "unknown" => "unknown",
            _ => {
                let c = js::get_num(&q, "change");
                if c > 0.004_999 {
                    "up"
                } else if c < -0.004_999 {
                    "down"
                } else {
                    "flat"
                }
            }
        };
        js::set_attr(&h.row, "data-dir", dir);
        js::set_attr(&h.row, "data-state", &state);

        let price = js::get_num(&q, "price");
        // the chart's last candle + price marker follow the live tick — but
        // only for the charted symbol, and only with a real price (gating
        // the "unknown" state would fold a bogus value into the candle)
        if state != "unknown" && price > 0.0 {
            crate::chart::tick_last(&sym, price);
        }
        let price_el = h.price.clone();
        if let Some(el) = &price_el {
            let text = if state == "unknown" || price <= 0.0 {
                "—".to_string()
            } else {
                fmt::price(price)
            };
            FLASHES.with(|f| {
                f.borrow_mut()
                    .entry(sym.clone())
                    .or_default()
                    .paint(el, &text, price);
            });
        }
        if let Some(el) = &h.chg {
            let text = if state == "unknown" {
                "—".to_string()
            } else {
                fmt::signed(js::get_num(&q, "change"))
            };
            js::set_text(el, &text);
        }
        if let Some(el) = &h.pctp {
            let text = if state == "unknown" {
                "—".to_string()
            } else {
                fmt::pct(js::get_num(&q, "changePct"))
            };
            js::set_text(el, &text);
        }
        // company name → native tooltip on the symbol, and the chart title
        // when this symbol is the charted one. Rewritten every tick (not
        // deduped) so a replaced row element self-heals; empty means the
        // source carries none (chart fallback), keep what is there
        if let Some(el) = &h.sym_el {
            let name = js::get_str(&q, "name");
            let name = name.trim();
            if !name.is_empty() {
                js::set_attr(el, "title", name);
                crate::chart::remember_name(&sym, name);
            }
        }
        // context tooltip: which session is live, with the regular close
        // and the previous close so the price reads in context — plus, for a
        // shut market, when the last print actually landed
        if !q_session.is_empty() {
            let rc = js::get_num(&q, "regularClose");
            let pc = js::get_num(&q, "prevClose");
            let mt = js::get_num(&q, "marketTime") as i64;
            let age = if q_session == "out_of_session" && mt > 0 && now_ts > mt {
                format!(" · last print {}", fmt::ago(now_ts - mt))
            } else {
                String::new()
            };
            js::set_attr(
                &h.row,
                "title",
                &format!("{q_session} · close {rc:.2} · prev close {pc:.2}{age}"),
            );
        }
        // logo: point the row's img cell at /api/logo once per symbol
        crate::logo::ensure_row(&sym);
    }

    // the session label drives the sun/moon in the quotes head — written
    // on transitions only, and only when the feed carried one
    let session = if !sel_session.is_empty() {
        sel_session
    } else {
        head_session
    };
    if !session.is_empty() {
        store::set_session(&session);
    }

    // a live sort re-orders the rows every tick; unsorted is a no-op
    apply_sort();
}

/// Re-order the quote rows for the active sort (`sortCol`/`sortDir` in
/// the store) by moving the existing row nodes — no store write, no m-js
/// redraw. Called when a column head is clicked and at the end of every
/// tick, so a live sort keeps up with the feed. Unsorted leaves the DOM
/// exactly as m-js left it.
/// Watch the feed for row re-renders and re-apply the sort in the same
/// frame — once per boot. A store write (the sort state, say) re-runs the
/// side card's template, which snaps the rows back to store order;
/// without this the sorted view would flicker until the next tick.
pub fn watch_rows() {
    if ROWS_WATCHED.with(|w| w.get()) {
        return;
    }
    let Some(feed) = js::query("[data-feed]") else {
        return;
    };
    let cb = js::fn0(move || {
        apply_sort();
        JsValue::UNDEFINED
    });
    let args = js::new_array();
    args.push(&cb);
    let ctor = js::get(&js::global(), "MutationObserver");
    let Some(f) = ctor.dyn_ref::<js_sys::Function>() else {
        return;
    };
    if let Ok(obs) = js_sys::Reflect::construct(f, &args) {
        let opts = js::new_object();
        js::set_bool(&opts, "childList", true);
        let _ = js::call(&obs, "observe", &[feed, opts.into()]);
        ROWS_OBS.with(|o| o.borrow_mut().push(obs));
        ROWS_WATCHED.with(|w| w.set(true));
    }
}

pub fn apply_sort() {
    let st = mjs::store_ref("watchlist");
    if js::is_missing(&st) {
        return;
    }
    let col = js::get_str(&st, "sortCol");
    let desc = js::get_str(&st, "sortDir") == "desc";
    let Some(rows) = js::query_all("[data-feed] .qrow") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    let mut order: Vec<(String, JsValue, f64)> = Vec::with_capacity(n);
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        let sym = js::call(&row, "getAttribute", &[JsValue::from_str("data-q")])
            .as_string()
            .unwrap_or_default();
        let key = if col.is_empty() || col == "sym" {
            f64::NAN
        } else {
            VALS.with(|v| {
                v.borrow()
                    .get(&sym)
                    .map(|t| match col.as_str() {
                        "price" => t.0,
                        "chg" => t.1,
                        _ => t.2,
                    })
                    .unwrap_or(0.0)
            })
        };
        order.push((sym, row, key));
    }
    // the order the rows should sit in: sorted, or — unsorted — the
    // store's ticker order. Only rows that exist are ranked: the store can
    // briefly hold a ticker whose row isn't rendered yet (or a row can
    // outlive its ticker), and since `watch_rows` re-enters here after every
    // move, a target the DOM cannot reach would loop forever. A stable sort
    // of the rows themselves settles after one pass. The current order is
    // captured first, for the skip comparison below.
    let current: Vec<String> = order.iter().map(|(s, _, _)| s.clone()).collect();
    if col.is_empty() {
        let syms = store::symbols();
        order.sort_by_key(|(s, _, _)| syms.iter().position(|t| t == s).unwrap_or(usize::MAX));
    } else {
        order.sort_by(|a, b| {
            let c = if col == "sym" {
                a.0.cmp(&b.0)
            } else {
                a.2.total_cmp(&b.2)
            };
            if desc {
                c.reverse()
            } else {
                c
            }
        });
    }
    // skip the moves when the rows already sit in target order
    if current.iter().eq(order.iter().map(|(s, _, _)| s)) {
        return;
    }
    let Some(parent) = js::query("[data-feed]") else {
        return;
    };
    for (_, row, _) in &order {
        // appendChild moves the node — rows keep their handles, flashes
        // and m-js identity, only their place in the box changes
        let _ = js::call(&parent, "appendChild", &[row.clone()]);
    }
}

fn handles_for(sym: &str, row: &JsValue) -> RowHandles {
    ROWS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(h) = cache.get(sym) {
            // a redraw may have replaced the row; trust the live DOM
            if js::get_bool(&h.row, "isConnected") {
                return h.clone();
            }
        }
        let h = RowHandles {
            row: row.clone(),
            price: js::query_within(row, ".q-price"),
            chg: js::query_within(row, ".q-chg"),
            pctp: js::query_within(row, ".q-chgpct"),
            sym_el: js::query_within(row, ".q-sym"),
        };
        cache.insert(sym.to_string(), h.clone());
        h
    })
}

fn tz_offset_min() -> f64 {
    TZ.with(|c| {
        let v = c.get();
        if v.is_nan() {
            let off = js_sys::Date::get_timezone_offset(&js_sys::Date::new_0());
            c.set(off);
            off
        } else {
            v
        }
    })
}