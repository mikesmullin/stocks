//! App components.
//!
//! `quoteRow` is the reusable piece: structure only, plus the two
//! interactions a watchlist row needs — click selects it for the candlestick
//! chart, × removes it. The cells the feed updates at 1 Hz are deliberately
//! **empty** in the template — m-js owns the vdom's idea of every template
//! text node and re-inserts it on redraws, so a literal placeholder inside
//! a direct-write cell would keep reappearing next to the live value. Empty
//! cells are the handshake with `sse.rs`: m-js renders the row once, the
//! SSE loop owns everything inside it.

use wasm_bindgen::prelude::*;

use rustex1_kit::{js, m, mjs, session, Node};
use rustex1_kit::mjs::Def;

use crate::store;

pub const COUNT: usize = 1;

pub fn register() {
    quote_row();
    bind_row_drag();
    js::log(&format!("[stock] registered {} components", COUNT));
}

fn quote_row() {
    let mut d = Def::new().named("quoteRow");
    d.prop_str("sym", "")
        .prop_bool("removable", true)
        .tree(
            m("div")
                .class("qrow")
                .attr("draggable", "true")
                .bind("data-q", "sym")
                .bind("data-sel", "isSel() ? '1' : '0'")
                .on("click", "pick()")
                .kids(vec![
                    m("button")
                        .class("q-favorite")
                        .attr("type", "button")
                        .attr("draggable", "false")
                        .attr("title", "toggle favorite")
                        .attr("aria-label", "toggle favorite")
                        .bind("aria-pressed", "isFavorite() ? 'true' : 'false'")
                        .on("click.stop", "toggleFavorite()")
                        .kids(vec![m("i").bind("class", "isFavorite() ? 'ph ph-fill ph-star' : 'ph ph-star'")]),
                    m("span").class("q-id").kids(vec![
                        // images are natively draggable — keep the logo
                        // from hijacking the row's drag
                        m("img").class("q-logo").attr("draggable", "false").attr("alt", "").attr("hidden", ""),
                        m("span")
                            .class("q-sym")
                            .text("sym")
                            .show("$store.watchlist.editing_sym !== sym")
                            .on("dblclick", "$store.watchlist.edit(sym)"),
                        // in-place rename editor: appears on dblclick, Enter
                        // commits, ESC cancels
                        m("input")
                            .class("q-edit")
                            .attr("type", "text")
                            .attr("autocomplete", "off")
                            .attr("spellcheck", "false")
                            .iff("$store.watchlist.editing_sym === sym")
                            .attr("x-init", "$el.focus(); $el.select()")
                            .model("$store.watchlist.edit_draft")
                            .on("keydown.enter", "$store.watchlist.edit_commit(sym)")
                            .on("keydown.escape", "$store.watchlist.edit_cancel()"),
                    ]),
                    m("span").class("q-price"),
                    m("span").class("q-chg"),
                    m("span").class("q-chgpct"),
                    m("button")
                        .iff("removable")
                        .attr("type", "button")
                        .class("btn ghost q-x")
                        .attr("title", "remove from watchlist")
                        .on("click.stop", "remove()")
                        .kids(vec![Node::icon("trash")]),
                ]),
        )
        .method("isSel", |this, _args| {
            let sym = js::get_str(&this, "sym");
            let st = mjs::store_ref("watchlist");
            JsValue::from_bool(!sym.is_empty() && js::get_str(&st, "selected") == sym)
        })
        .method("isFavorite", |this, _args| {
            let sym = js::get_str(&this, "sym");
            let favorites = js::get_str(&mjs::store_ref("watchlist"), "favorites");
            JsValue::from_bool(!sym.is_empty() && favorites.split(',').any(|s| s == sym))
        })
        .method("toggleFavorite", |this, _args| {
            store::toggle_favorite(&js::get_str(&this, "sym"));
            JsValue::UNDEFINED
        })
        .method("pick", |this, _args| {
            let sym = js::get_str(&this, "sym");
            store::select(&sym);
            JsValue::UNDEFINED
        })
        .action("remove", |this, _args| {
            let sym = js::get_str(&this, "sym");
            if !sym.is_empty() {
                store::remove_sym(&sym);
            }
        });
    mjs::component("quoteRow", &d.finish());
}

// ── drag & drop reordering ─────────────────────────────────────────────────
//
// Rows are HTML5-draggable; the listeners sit on document (like the
// newsroom's headline clicks) so they survive every DOM swap and filter
// to the live feed. Reordering only means anything unsorted — with a
// sort active the DOM order derives from it — so a dragstart while
// sorted is refused with a toast. The drop rebuilds the store's tickers
// array (the default order the list shows unsorted); m-js keys the move
// and save() persists it.

thread_local! {
    /// The symbol picked up at dragstart
    static DRAG: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    /// (target symbol, insert before it) during the drag
    static DND_TARGET: std::cell::RefCell<Option<(String, bool)>> =
        std::cell::RefCell::new(None);
    /// The listener closures, kept alive for the page's life
    static DND_HANDLERS: std::cell::RefCell<Vec<JsValue>> = std::cell::RefCell::new(Vec::new());
}

/// Wire the document-level drag & drop listeners — once per boot.
pub fn bind_row_drag() {
    let g = js::global();
    for ty in ["dragstart", "dragover", "drop", "dragend"] {
        let h = js::fn1(move |ev: JsValue| {
            dnd_event(&ev, ty);
            JsValue::UNDEFINED
        });
        let _ = js::call(&g, "addEventListener", &[JsValue::from_str(ty), h.clone()]);
        DND_HANDLERS.with(|hs| hs.borrow_mut().push(h));
    }
}

fn dnd_event(ev: &JsValue, ty: &str) {
    let target = js::call(
        &js::get(ev, "target"),
        "closest",
        &[JsValue::from_str(".qrow")],
    );
    let in_feed = !js::is_missing(&target)
        && !js::is_missing(&js::call(
            &target,
            "closest",
            &[JsValue::from_str("[data-feed]")],
        ));
    let sym_of = |row: &JsValue| -> String {
        js::call(row, "getAttribute", &[JsValue::from_str("data-q")])
            .as_string()
            .unwrap_or_default()
    };
    match ty {
        "dragstart" => {
            let source = js::get(ev, "target");
            if !js::is_missing(&js::call(&source, "closest", &[JsValue::from_str(".q-favorite")])) {
                let _ = js::call(ev, "preventDefault", &[]);
                return;
            }
            if !in_feed {
                return;
            }
            if !js::get_str(&mjs::store_ref("watchlist"), "sortCol").is_empty() {
                let _ = js::call(ev, "preventDefault", &[]);
                session::toast("clear the column sort to reorder rows", "warn");
                return;
            }
            let sym = sym_of(&target);
            DRAG.with(|d| *d.borrow_mut() = Some(sym.clone()));
            let dt = js::get(ev, "dataTransfer");
            let _ = js::call(
                &dt,
                "setData",
                &[JsValue::from_str("text/plain"), JsValue::from_str(&sym)],
            );
            add_class(&target, "qrow-drag");
        }
        "dragover" => {
            if DRAG.with(|d| d.borrow().is_none()) || !in_feed {
                return;
            }
            // mark which edge the row would insert at
            let _ = js::call(ev, "preventDefault", &[]);
            let r = js::call(&target, "getBoundingClientRect", &[]);
            let mid = js::get_num(&r, "top") + js::get_num(&r, "height") / 2.0;
            let before = js::get_num(ev, "clientY") < mid;
            clear_indicators();
            add_class(&target, if before { "drop-before" } else { "drop-after" });
            DND_TARGET.with(|t| *t.borrow_mut() = Some((sym_of(&target), before)));
        }
        "drop" => {
            let _ = js::call(ev, "preventDefault", &[]);
            let drag = DRAG.with(|d| d.borrow().clone());
            let tgt = DND_TARGET.with(|t| t.borrow().clone());
            clear_dnd();
            if let (Some(drag), Some((target, before))) = (drag, tgt) {
                if drag != target {
                    let st = mjs::store_ref("watchlist");
                    let _ = js::call(
                        &st,
                        "reorder",
                        &[
                            JsValue::from_str(&drag),
                            JsValue::from_str(&target),
                            JsValue::from_f64(if before { 1.0 } else { 0.0 }),
                        ],
                    );
                }
            }
        }
        // dragend (and anything else): ghost and markers go
        _ => clear_dnd(),
    }
}

fn add_class(el: &JsValue, cls: &str) {
    let cl = js::get(el, "classList");
    let _ = js::call(&cl, "add", &[JsValue::from_str(cls)]);
}

/// The drop-edge markers go away on every dragover, before the new one
/// lands
fn clear_indicators() {
    if let Some(rows) = js::query_all(".qrow") {
        let n = js::get_num(&rows, "length") as usize;
        for i in 0..n {
            let row = js::get(&rows, &i.to_string());
            let cl = js::get(&row, "classList");
            for cls in ["drop-before", "drop-after"] {
                let _ = js::call(&cl, "remove", &[JsValue::from_str(cls)]);
            }
        }
    }
}

/// The source-row ghost and the drop-edge markers go away together
fn clear_dnd() {
    if let Some(rows) = js::query_all(".qrow") {
        let n = js::get_num(&rows, "length") as usize;
        for i in 0..n {
            let row = js::get(&rows, &i.to_string());
            let cl = js::get(&row, "classList");
            for cls in ["qrow-drag", "drop-before", "drop-after"] {
                let _ = js::call(&cl, "remove", &[JsValue::from_str(cls)]);
            }
        }
    }
    DRAG.with(|d| *d.borrow_mut() = None);
    DND_TARGET.with(|t| *t.borrow_mut() = None);
}