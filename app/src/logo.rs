//! Symbol logos in the DOM.
//!
//! The server caches the SVG bytes per symbol (`/api/logo?symbol=X`, immutable
//! for a year on hits, blank svg on misses), so the client's whole job is to
//! point an `<img>` at that endpoint exactly once per element and un-hide it.
//! Idempotence comes from the DOM itself: an img that already carries the
//! right `symbol=` in its src is left alone, which survives m-js redraws
//! (they never touch attributes the template doesn't declare).

use rustex1_kit::js;
use wasm_bindgen::prelude::*;

/// Row logo cell: left of the ticker in the watchlist.
pub fn ensure_row(sym: &str) {
    if sym.is_empty() {
        return;
    }
    let Some(img) = js::query(&format!("[data-q=\"{sym}\"] .q-logo")) else {
        return;
    };
    set_src_once(&img, sym);
}

/// Chart title logo: in place of the old phosphor icon.
pub fn ensure_title(sym: &str) {
    if sym.is_empty() {
        return;
    }
    let Some(img) = js::query(".title-logo") else {
        return;
    };
    set_src_once(&img, sym);
}

fn set_src_once(img: &JsValue, sym: &str) {
    let want = format!("symbol={sym}");
    if js::get_str(img, "src").contains(&want) {
        return; // already pointed at this symbol
    }
    js::set_str(img, "src", &format!("/api/logo?{want}"));
    let _ = js::call(img, "removeAttribute", &[JsValue::from_str("hidden")]);
}