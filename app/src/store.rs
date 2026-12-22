//! The `watchlist` store — the app's structural state.
//!
//! Per the rustex1/m-js contract (RUST_M_JS.md §3): anything a hot swap must
//! survive lives in a store, arrays are rebuilt + re-`set` (in-place mutation
//! may not notify), and — the rule this app leans on hardest — **quote values
//! never enter the store**. The SSE loop writes price/change cells straight
//! to the DOM; the store only holds the ticker list, the add-form state, and
//! the connection status, so a 1 Hz feed never triggers a single m-js redraw.

use js_sys::Array;
use wasm_bindgen::prelude::*;

use rustex1_kit::{js, mjs, session};
use rustex1_kit::mjs::Def;

use crate::sse;

/// Legacy localStorage key for the watchlist — read once to migrate to the
/// server-side sqlite board, then removed.
const LS_KEY: &str = "stock.watchlist";
/// Persisted column sort (col + dir) — see load_sort/save_sort.
const SORT_KEY: &str = "stock.sort";
const FAVORITES_KEY: &str = "stock.favorites";
/// First-run seed, per the spec: one practice ticker.
const SEED: &[&str] = &["SPCX"];

pub fn register() {
    let mut d = Def::new();
    let tickers = load();
    let first = first_sym(&tickers);
    d.val("tickers", &tickers.into());
    d.bool("editing", false);
    d.str("draft", "");
    // sidebar split height (quotes vs info pane), persisted to localStorage
    d.num(
        "splitPx",
        crate::split::stored().unwrap_or(crate::split::DEFAULT_H),
    );

    d.method("splitStart", |_this, args| {
        crate::split::start(&js::arg(&args, 0));
        JsValue::UNDEFINED
    });
    // in-place symbol rename: the sym being edited ("" = none) and its draft
    d.str("editing_sym", "");
    d.str("edit_draft", "");
    // the ticker the candlestick chart is showing
    d.str("selected", &first);
    // A comma-separated set of symbols, local to this browser.
    d.str("favorites", &ls_get_key(FAVORITES_KEY).unwrap_or_default());
    // the article the newsroom is reading (set on a headline click);
    // which panel shows is the route's business (/ and /news)
    d.str("newsUrl", "");
    d.str("newsTitle", "");
    // the original publisher url behind the open article (Source button)
    d.str("newsOrigin", "");
    // connection status — written only on transitions, never per tick
    d.str("status", "connecting");
    d.str("statusTone", "busy");
    // column sort state — persisted: the last-chosen sort (col + dir,
    // or both empty when unsorted) survives reloads in localStorage
    let (sort_col, sort_dir) = load_sort();
    d.str("sortCol", &sort_col);
    d.str("sortDir", &sort_dir);
    // the live trading session label — written on transitions only, so a
    // 1 Hz tick never redraws on it; the quotes head's sun/moon follows
    d.str("session", "");

    d.method("edit", |this, args| {
        let sym = js::arg_str(&args, 0);
        if sym.is_empty() {
            return JsValue::UNDEFINED;
        }
        js::set_str(&this, "editing_sym", &sym);
        js::set_str(&this, "edit_draft", &sym);
        JsValue::UNDEFINED
    });

    d.method("edit_cancel", |this, _args| {
        js::set_str(&this, "editing_sym", "");
        JsValue::UNDEFINED
    });

    d.method("edit_commit", |this, args| {
        let sym = js::arg_str(&args, 0);
        commit_edit(&this, &sym);
        JsValue::UNDEFINED
    });

    d.method("select", |this, args| {
        let sym = js::arg_str(&args, 0);
        if !sym.is_empty() {
            js::set_str(&this, "selected", &sym);
            follow(&sym);
        }
        JsValue::UNDEFINED
    });

    // column head click: asc → desc → unsorted; clicking another column
    // resets this one and takes asc
    d.method("sort", |this, args| {
        let col = js::arg_str(&args, 0);
        let cur_col = js::get_str(&this, "sortCol");
        let cur_dir = js::get_str(&this, "sortDir");
        let (nc, nd) = if cur_col != col {
            (col.to_string(), "asc".to_string())
        } else if cur_dir == "asc" {
            (col.to_string(), "desc".to_string())
        } else {
            (String::new(), String::new())
        };
        js::set_str(&this, "sortCol", &nc);
        js::set_str(&this, "sortDir", &nd);
        save_sort(&nc, &nd);
        crate::sse::apply_sort();
        JsValue::UNDEFINED
    });

    // drag-drop reorder: move `drag` next to `target`; before=1 inserts
    // above it, 0 below. The drag handler refuses sorted drags, so this
    // only ever rewrites the default order
    d.method("reorder", |this, args| {
        let drag = js::arg_str(&args, 0);
        let target = js::arg_str(&args, 1);
        let before = js::arg_num(&args, 2, 1.0) > 0.5;
        move_row(&this, &drag, &target, before);
        JsValue::UNDEFINED
    });

    d.method("toggle", |this, _args| {
        let editing = js::get_bool(&this, "editing");
        js::set_bool(&this, "editing", !editing);
        if !editing {
            js::set_str(&this, "draft", "");
        }
        JsValue::UNDEFINED
    });

    // the info pane's "newsroom" button is gone — the topbar news tab
    // switches views now; nothing here to open

    d.method("cancel", |this, _args| {
        js::set_bool(&this, "editing", false);
        js::set_str(&this, "draft", "");
        JsValue::UNDEFINED
    });

    d.method("add", |this, _args| {
        add(&this);
        JsValue::UNDEFINED
    });

    d.action("remove", |this, args| {
        let sym = js::arg_str(&args, 0);
        if !sym.is_empty() {
            remove(&this, &sym);
        }
    });

    mjs::store("watchlist", &d.finish());
}

/// Current ticker symbols, in list order — what the SSE subscription asks for.
pub fn symbols() -> Vec<String> {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return Vec::new();
    }
    syms_of(&js::get(&this, "tickers"))
}

/// The ticker the chart is showing (empty when the list is empty).
pub fn selected() -> String {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return String::new();
    }
    js::get_str(&this, "selected")
}

/// Toggle a symbol's favorite state without changing the selected chart.
pub fn toggle_favorite(sym: &str) {
    if sym.is_empty() { return; }
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) { return; }
    let current = js::get_str(&this, "favorites");
    let mut favorites: Vec<&str> = current.split(',').filter(|s| !s.is_empty()).collect();
    if favorites.contains(&sym) {
        favorites.retain(|s| *s != sym);
    } else {
        favorites.push(sym);
    }
    let text = favorites.join(",");
    js::set_str(&this, "favorites", &text);
    ls_set_key(FAVORITES_KEY, &text);
}

/// Point the watchlist (and the chart) at `sym`.
pub fn select(sym: &str) {
    if sym.is_empty() {
        return;
    }
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return;
    }
    js::set_str(&this, "selected", sym);
    follow(sym);
}

fn syms_of(tickers: &JsValue) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            let sym = js::get_str(&list.get(i), "sym");
            if !sym.is_empty() {
                out.push(sym);
            }
        }
    }
    out
}

fn first_sym(tickers: &JsValue) -> String {
    syms_of(tickers).into_iter().next().unwrap_or_default()
}

/// Called by the quoteRow component's × button.
pub fn remove_sym(sym: &str) {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return;
    }
    remove(&this, sym);
}

fn add(this: &JsValue) {
    let draft = js::get_str(this, "draft").trim().to_uppercase();
    if !valid_sym(&draft) {
        session::toast(
            &format!("`{draft}` is not a ticker — letters, digits and . - ^ only"),
            "err",
        );
        return;
    }

    let tickers = js::get(this, "tickers");
    if contains_sym(&tickers, &draft) {
        session::toast(&format!("{draft} is already on the list"), "warn");
        // submitting never closes the form — ESC or cancel does; clear the
        // draft so the next ticker can be typed straight away
        js::set_str(this, "draft", "");
        return;
    }

    // rebuild the array — in-place push may not notify (RUST_M_JS.md §3)
    let next = js::new_array();
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            next.push(&list.get(i));
        }
    }
    let obj = js::new_object();
    js::set_str(&obj, "sym", &draft);
    next.push(&obj.into());
    let next_js: JsValue = next.into();
    js::set(this, "tickers", &next_js);

    // an empty selection follows the list: first ticker, or nothing
    let syms = syms_of(&next_js);
    let cur = js::get_str(this, "selected");
    if !syms.contains(&cur) {
        let next_sel = syms.first().cloned().unwrap_or_default();
        js::set_str(this, "selected", &next_sel);
        follow(&next_sel);
    }

    js::set_str(this, "draft", "");
    save(&next_js);
    sse::reopen();
    session::toast(&format!("added {draft} — subscribing"), "ok");
}

/// Ticker syntax shared by add() and the in-place rename.
fn valid_sym(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 12
        && s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '^' | '=' | ':'))
}

/// Apply an in-place rename: replace the entry, follow the chart if the old
/// symbol was selected, re-subscribe SSE, leave edit mode.
fn commit_edit(this: &JsValue, old: &str) {
    let draft = js::get_str(this, "edit_draft").trim().to_uppercase();
    if !valid_sym(&draft) {
        session::toast(
            &format!("`{draft}` is not a ticker — letters, digits and . - ^ only"),
            "err",
        );
        return;
    }
    let tickers = js::get(this, "tickers");
    if draft != old && contains_sym(&tickers, &draft) {
        session::toast(&format!("{draft} is already on the list"), "warn");
        return;
    }

    let next = js::new_array();
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            let el = list.get(i);
            if js::get_str(&el, "sym") == old {
                let obj = js::new_object();
                js::set_str(&obj, "sym", &draft);
                next.push(&obj.into());
            } else {
                next.push(&el);
            }
        }
    }
    let next_js: JsValue = next.into();
    js::set(this, "tickers", &next_js);
    js::set_str(this, "editing_sym", "");
    js::set_str(this, "edit_draft", "");
    save(&next_js);

    if js::get_str(this, "selected") == old {
        js::set_str(this, "selected", &draft);
        follow(&draft);
    }
    sse::reopen();
    session::toast(&format!("renamed {old} → {draft}"), "ok");
}

fn remove(this: &JsValue, sym: &str) {
    let tickers = js::get(this, "tickers");
    let next = js::new_array();
    let mut dropped = false;
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            let el = list.get(i);
            if js::get_str(&el, "sym") == sym {
                dropped = true;
                continue;
            }
            next.push(&el);
        }
    }
    if !dropped {
        return;
    }
    let next_js: JsValue = next.into();
    js::set(this, "tickers", &next_js);
    // removing the charted ticker re-points the chart at the new first row
    if js::get_str(this, "selected") == sym {
        let next_sel = syms_of(&next_js).into_iter().next().unwrap_or_default();
        js::set_str(this, "selected", &next_sel);
        follow(&next_sel);
    }
    save(&next_js);
    sse::reopen();
    session::toast(&format!("removed {sym}"), "warn");
}

/// Reorder the watchlist: `drag` moves next to `target` (above when
/// `before`). Rebuilds the array and re-sets it per the m-js contract,
/// then persists — this is the default order the list shows unsorted.
fn move_row(this: &JsValue, drag: &str, target: &str, before: bool) {
    if drag.is_empty() || drag == target {
        return;
    }
    let mut next = syms_of(&js::get(this, "tickers"));
    let Some(from) = next.iter().position(|s| s == drag) else {
        return;
    };
    next.remove(from);
    let Some(mut at) = next.iter().position(|s| s == target) else {
        return;
    };
    if !before {
        at += 1;
    }
    next.insert(at, drag.to_string());
    let arr = js::new_array();
    for s in &next {
        let o = js::new_object();
        js::set_str(&o, "sym", s);
        arr.push(&o.into());
    }
    let arr_js: JsValue = arr.into();
    js::set(this, "tickers", &arr_js);
    save(&arr_js);
}

fn contains_sym(tickers: &JsValue, sym: &str) -> bool {
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            if js::get_str(&list.get(i), "sym") == sym {
                return true;
            }
        }
    }
    false
}

// ── persistence ────────────────────────────────────────────────────────────

/// Parse a JSON array of ticker strings into a normalized deduped list.
fn parse_sym_array(v: &JsValue) -> Vec<String> {
    let mut syms: Vec<String> = Vec::new();
    if let Some(list) = v.dyn_ref::<Array>() {
        for i in 0..list.length() {
            if let Some(raw) = list.get(i).as_string() {
                let s = raw.trim().to_uppercase();
                if !s.is_empty() && !syms.contains(&s) {
                    syms.push(s);
                }
            }
        }
    }
    syms
}

/// The legacy localStorage watchlist, if it carried any tickers.
fn legacy_syms() -> Option<Vec<String>> {
    let text = ls_get()?;
    let v = js_sys::JSON::parse(&text).ok()?;
    let syms = parse_sym_array(&v);
    if syms.is_empty() { None } else { Some(syms) }
}

/// Initial in-memory list: legacy localStorage if present, else the seed.
/// This paints immediately; `sync_watchlist` replaces it with the sqlite
/// board (migrating the legacy list on a fresh database) as soon as it answers.
fn load() -> Array {
    let syms = legacy_syms().unwrap_or_else(|| {
        SEED.iter().map(|s| s.to_string()).collect::<Vec<String>>()
    });
    tickers_js(&syms)
}

fn tickers_js(syms: &[String]) -> Array {
    let out = js::new_array();
    for sym in syms {
        let obj = js::new_object();
        js::set_str(&obj, "sym", sym);
        out.push(&obj.into());
    }
    out
}

fn flat_arr(syms: &[String]) -> Array {
    let out = js::new_array();
    for sym in syms {
        out.push(&JsValue::from_str(sym));
    }
    out
}

/// Boot-time reconciliation with `/api/watchlist`: on an initialized board
/// the server list wins (and the stale legacy localStorage key is dropped);
/// on a fresh board migrate the legacy localStorage list once, or seed SPCX.
pub fn sync_watchlist() {
    rustex1_kit::api::get("/api/watchlist", None, |v| {
        if !rustex1_kit::lifecycle::am_current() {
            return;
        }
        if !js::flag(&v, "ok", false) {
            return;
        }
        let initialized = js::get_bool(&v, "initialized");
        if initialized {
            let syms = parse_sym_array(&js::get(&v, "tickers"));
            clear_legacy();
            apply_server_list(syms);
            return;
        }
        // fresh database: move the old localStorage list over once, else seed
        let syms = legacy_syms().unwrap_or_else(|| {
            SEED.iter().map(|s| s.to_string()).collect::<Vec<String>>()
        });
        let payload = js::new_object();
        js::set(&payload, "tickers", &flat_arr(&syms).into());
        js::set_bool(&payload, "migrate", true);
        let payload_js: JsValue = payload.into();
        rustex1_kit::api::post_json("/api/watchlist", &payload_js, |r| {
            if !rustex1_kit::lifecycle::am_current() {
                return;
            }
            if !js::flag(&r, "ok", false) {
                let err = js::get_str(&r, "error");
                session::toast(
                    &format!("watchlist sync failed: {err}"),
                    "err",
                );
                return;
            }
            let syms = parse_sym_array(&js::get(&r, "tickers"));
            clear_legacy();
            apply_server_list(syms);
        });
    });
}

/// Replace the store's ticker list with the server's answer, preserving the
/// current selection when it is still listed, otherwise following the first
/// row; resubscribe the SSE feed when the symbol set changed.
fn apply_server_list(syms: Vec<String>) {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return;
    }
    let old_syms = syms_of(&js::get(&this, "tickers"));
    let old_sel = js::get_str(&this, "selected");
    let arr = tickers_js(&syms);
    let arr_js: JsValue = arr.into();
    js::set(&this, "tickers", &arr_js);

    let want = url_sym();
    let new_sel = if !want.is_empty() && syms.contains(&want) {
        want
    } else if syms.contains(&old_sel) {
        old_sel
    } else {
        syms.first().cloned().unwrap_or_default()
    };
    if new_sel != js::get_str(&this, "selected") {
        js::set_str(&this, "selected", &new_sel);
        follow(&new_sel);
    }
    if old_syms != syms {
        sse::reopen();
    }
    // Normalize an invalid deep link even when the selection did not change.
    if url_sym() != new_sel {
        persist(&new_sel);
    }
}

fn save(tickers: &JsValue) {
    let mut seen: Vec<String> = Vec::new();
    if let Some(list) = tickers.dyn_ref::<Array>() {
        for i in 0..list.length() {
            let sym = js::get_str(&list.get(i), "sym").trim().to_uppercase();
            if sym.is_empty() || seen.contains(&sym) {
                continue;
            }
            // persistence boundary: normalize and never write a duplicate,
            // even if some future path mutates the array in place
            seen.push(sym);
        }
    }
    let payload = js::new_object();
    js::set(&payload, "tickers", &flat_arr(&seen).into());
    let payload_js: JsValue = payload.into();
    rustex1_kit::api::post_json("/api/watchlist", &payload_js, |v| {
        if !rustex1_kit::lifecycle::am_current() {
            return;
        }
        if !js::flag(&v, "ok", false) {
            let err = js::get_str(&v, "error");
            session::toast(&format!("watchlist save failed: {err}"), "err");
        }
    });
}

fn storage() -> Option<web_sys::Storage> {
    js::window().local_storage().ok().flatten()
}

/// Chart and info pane follow the selection together. The view (chart vs
/// newsroom) is the topbar tabs' business — clicking a symbol never
/// switches it. The URL mirrors the selection (`?s=SYM`).
pub(crate) fn follow(sym: &str) {
    crate::chart::load(sym);
    crate::info::load(sym);
    crate::newsroom::load_headlines(sym);
    crate::newsroom::load_filings(sym);
    persist(sym);
}

/// The `?s=` symbol on the document URL, uppercased ("" when absent).
pub fn url_sym() -> String {
    let loc = js::get(&js::global(), "location");
    let search = js::get_str(&loc, "search");
    for pair in search.trim_start_matches('?').split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            if key == "s" && !val.is_empty() {
                return val.to_uppercase();
            }
        }
    }
    String::new()
}

/// The `?h=` headline hash on the document URL ("" when absent) — the
/// persisted selection, so a refresh keeps the open article.
pub fn url_headline_hash() -> String {
    let loc = js::get(&js::global(), "location");
    let search = js::get_str(&loc, "search");
    for pair in search.trim_start_matches('?').split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            if key == "h" && !val.is_empty() {
                return val.to_string();
            }
        }
    }
    String::new()
}

/// The `?f=` filing hash on the document URL ("" when absent) — the
/// persisted filing selection, mutually exclusive with `?h=`.
pub fn url_filing_hash() -> String {
    let loc = js::get(&js::global(), "location");
    let search = js::get_str(&loc, "search");
    for pair in search.trim_start_matches('?').split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            if key == "f" && !val.is_empty() {
                return val.to_string();
            }
        }
    }
    String::new()
}

/// A short stable digest of an article url for the `?h=` querystring.
/// FNV-1a, low 32 bits as 8 hex chars: the headline set is small (<10),
/// so a collision never happens in practice.
pub(crate) fn headline_hash(url: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h & 0xffff_ffff) as u32)
}

/// At boot a `?s=` on the URL wins when it names a listed symbol.
pub fn url_seed() {
    let want = url_sym();
    if want.is_empty() || !symbols().contains(&want) {
        return;
    }
    let this = mjs::store_ref("watchlist");
    if !js::is_missing(&this) && js::get_str(&this, "selected") != want {
        js::set_str(&this, "selected", &want);
    }
}

/// Mirror the selection into the URL as `?s=SYM` — replaceState, so the
/// router's history is untouched and no navigation happens. A no-op when
/// the URL already carries exactly that.
pub fn persist(sym: &str) {
    let g = js::global();
    let loc = js::get(&g, "location");
    let mut want = String::new();
    if !sym.is_empty() {
        want.push_str(&format!("?s={sym}"));
    }
    // &h= (article) and &f= (filing) are mutually exclusive: whichever is
    // open owns the querystring; before either opens (boot) keep whatever
    // the URL already carries so it survives until re-opened
    let filing = crate::newsroom::filing_url();
    let article_hash = if !filing.is_empty() {
        String::new()
    } else if !news_url().is_empty() {
        headline_hash(&news_url())
    } else {
        url_headline_hash()
    };
    let filing_hash = if !filing.is_empty() {
        headline_hash(&filing)
    } else if !news_url().is_empty() {
        String::new()
    } else {
        url_filing_hash()
    };
    for (key, hash) in [("h", article_hash), ("f", filing_hash)] {
        if hash.is_empty() {
            continue;
        }
        if want.is_empty() {
            want.push('?');
        } else {
            want.push('&');
        }
        want.push_str(&format!("{key}={hash}"));
    }
    if js::get_str(&loc, "search") == want {
        return;
    }
    let url = format!("{}{want}", js::get_str(&loc, "pathname"));
    let hist = js::get(&g, "history");
    let _ = js::call(
        &hist,
        "replaceState",
        &[JsValue::NULL, JsValue::from_str(""), JsValue::from_str(&url)],
    );
}

/// Point the newsroom at an article and flip the view to it. Called from
/// the delegated headline click in `newsroom.rs`.
pub fn open_news(url: &str, title: &str, origin: &str) {
    if url.is_empty() {
        return;
    }
    let st = mjs::store_ref("watchlist");
    js::set_str(&st, "newsUrl", url);
    js::set_str(&st, "newsTitle", title);
    js::set_str(&st, "newsOrigin", origin);
    // the newsroom lives at its own permalink — the router pushes a
    // path-only URL, so re-mirror the selection behind it
    mjs::router_set("/news");
    // an article takes the pane back from any open filing before the
    // querystring is re-mirrored, so &f= drops as &h= lands
    crate::newsroom::clear_filing();
    persist(&selected());
    crate::newsroom::load(url, title);
}

/// The original publisher url behind the open article ("" when the feed
/// carried none — the Source button hides itself then).
pub fn news_origin() -> String {
    js::get_str(&mjs::store_ref("watchlist"), "newsOrigin")
}

/// The ticker the newsroom sidebar / article currently point at.
pub fn news_url() -> String {
    js::get_str(&mjs::store_ref("watchlist"), "newsUrl")
}

/// Current sidebar split height.
pub(crate) fn split_px() -> f64 {
    js::get_num(&mjs::store_ref("watchlist"), "splitPx")
}

/// The persisted column sort, as (col, dir); both empty when absent or
/// when the stored sort was cleared.
fn load_sort() -> (String, String) {
    if let Some(text) = ls_get_key(SORT_KEY) {
        if let Ok(v) = js_sys::JSON::parse(&text) {
            let col = js::get_str(&v, "col");
            let dir = js::get_str(&v, "dir");
            if !col.is_empty() && (dir == "asc" || dir == "desc") {
                return (col, dir);
            }
        }
    }
    (String::new(), String::new())
}

fn save_sort(col: &str, dir: &str) {
    let o = js::new_object();
    js::set_str(&o, "col", col);
    js::set_str(&o, "dir", dir);
    if let Ok(text) = js_sys::JSON::stringify(&o.into()) {
        if let Some(s) = text.as_string() {
            ls_set_key(SORT_KEY, &s);
        }
    }
}

pub(crate) fn ls_get_key(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

pub(crate) fn ls_set_key(key: &str, text: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(key, text);
    }
}

fn ls_get() -> Option<String> {
    storage()?.get_item(LS_KEY).ok().flatten()
}

fn clear_legacy() {
    if let Some(s) = storage() {
        let _ = s.remove_item(LS_KEY);
    }
}

// ── status (called from sse.rs) ────────────────────────────────────────────

/// The live trading session ("regular" / "pre_market" / "post_market" /
/// "out_of_session"), deduped so the sun/moon icon only redraws on an
/// actual transition.
pub fn set_session(session: &str) {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return;
    }
    if js::get_str(&this, "session") != session {
        js::set_str(&this, "session", session);
    }
}

/// Transition the connection badge. Deduped so a flapping feed cannot
/// schedule a redraw storm — only an actual change writes the store.
pub fn set_status(status: &str, tone: &str) {
    let this = mjs::store_ref("watchlist");
    if js::is_missing(&this) {
        return;
    }
    if js::get_str(&this, "status") != status {
        js::set_str(&this, "status", status);
        js::set_str(&this, "statusTone", tone);
    }
}