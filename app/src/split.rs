//! Resizable sidebar split: the grabber between the quotes pane and the
//! info pane drags the dividing line vertically. The split height lives in
//! the store (`splitPx`) and is applied as a CSS var on the card; the value
//! persists to localStorage so the layout survives reloads.

use std::cell::RefCell;

use rustex1_kit::{js, mjs};
use wasm_bindgen::prelude::*;

thread_local! {
    /// Keeps the pointermove/pointerup closures alive for the duration of a
    /// drag (and gives the pointerup handler refs to unregister them with).
    static DRAG: RefCell<Option<(JsValue, JsValue)>> = RefCell::new(None);
}

const LS: &str = "stock.split";
pub const MIN_H: f64 = 140.0;
pub const MAX_H: f64 = 4000.0;
pub const DEFAULT_H: f64 = 420.0;

/// Persisted split height, if any.
pub fn stored() -> Option<f64> {
    crate::store::ls_get_key(LS)?.trim().parse().ok()
}

fn persist(h: f64) {
    let _ = crate::store::ls_set_key(LS, &format!("{h:.0}"));
}

/// Current split height (store value, falling back to the default).
pub fn current() -> f64 {
    let h = js::get_num(&mjs::store_ref("watchlist"), "splitPx");
    if h > 0.0 { h } else { DEFAULT_H }
}

/// Push the split into the card's CSS var.
pub fn apply(h: f64) {
    if let Some(card) = js::query(".side-card") {
        js::set_attr(
            &card,
            "style",
            &format!("--split: {:.0}px;", h.clamp(MIN_H, MAX_H)),
        );
    }
}

/// pointerdown on the grabber: track the pointer until release.
pub fn start(ev: &JsValue) {
    let Some(el) = js::query(".splitter") else { return };
    let start_y = js::get_num(ev, "clientY");
    let start_h = current();
    if let Some(id) = js::get(ev, "pointerId").as_f64() {
        let _ = js::call(&el, "setPointerCapture", &[JsValue::from_f64(id)]);
    }

    let st = mjs::store_ref("watchlist");
    let move_c = js::fn1(move |ev: JsValue| {
        let dy = js::get_num(&ev, "clientY") - start_y;
        let h = (start_h + dy).clamp(MIN_H, MAX_H);
        js::set_num(&st, "splitPx", h);
        apply(h);
        JsValue::UNDEFINED
    });

    let el_u = el.clone();
    let up_c = js::fn1(move |_ev: JsValue| {
        DRAG.with(|d| {
            if let Some((mv, up)) = &*d.borrow() {
                let _ = js::call(
                    &el_u,
                    "removeEventListener",
                    &[JsValue::from_str("pointermove"), mv.clone()],
                );
                let _ = js::call(
                    &el_u,
                    "removeEventListener",
                    &[JsValue::from_str("pointerup"), up.clone()],
                );
            }
        });
        DRAG.with(|d| *d.borrow_mut() = None);
        persist(current());
        JsValue::UNDEFINED
    });

    DRAG.with(|d| *d.borrow_mut() = Some((move_c.clone(), up_c.clone())));
    let _ = js::call(
        &el,
        "addEventListener",
        &[JsValue::from_str("pointermove"), move_c],
    );
    let _ = js::call(
        &el,
        "addEventListener",
        &[JsValue::from_str("pointerup"), up_c],
    );
}