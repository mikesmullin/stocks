use rustex1_kit::{self as kit, App, Runtime};
use wasm_bindgen::prelude::*;

mod chart;
mod components;
mod info;
mod split;
mod flash;
mod fmt;
mod logo;
mod newsroom;
mod pages;
mod perf_badge;
mod sse;
mod store;

struct Stock;

impl App for Stock {
    fn register_stores(&self, _rt: &mut Runtime) {
        store::register();
    }

    fn register_components(&self, _rt: &mut Runtime) {
        components::register();
        perf_badge::register();
    }

    fn register_routes(&self, _rt: &mut Runtime) {
        pages::register();
    }

    fn boot_toast(&self) -> Option<(String, String)> {
        Some((
            "stock watchlist — quotes stream in over SSE at /api/quotes".to_string(),
            "info".to_string(),
        ))
    }

    fn started(&self, _rt: &mut Runtime) {
        sse::spawn();
        // a ?s= on the URL wins at boot when it names a listed symbol
        store::url_seed();
        chart::load(&store::selected());
        info::load(&store::selected());
        split::apply(store::split_px());
        newsroom::bind_headlines();
        newsroom::bind_filings();
        newsroom::bind_ask();
        newsroom::bind_highlight();
        newsroom::load_headlines(&store::selected());
        newsroom::load_filings(&store::selected());
        newsroom::watch_visible();
        // a persisted sort applies to the rows as soon as they render,
        // without waiting for the first tick
        sse::apply_sort();
        // the badge's own `init` method normally arms the tick; this is a
        // belt-and-braces arm in case the kit ever skips component init
        perf_badge::ensure_tick();
        // Keep a deep-linked symbol until the server watchlist can validate it.
        if store::url_sym().is_empty() {
            store::persist(&store::selected());
        }
        // reconcile the in-memory list with the server-side sqlite board
        // (and migrate any legacy localStorage list once)
        store::sync_watchlist();
    }
}

#[wasm_bindgen]
pub fn boot(m: JsValue, router: JsValue, hooks: JsValue, opts: JsValue) -> Result<(), JsValue> {
    kit::boot(m, router, hooks, opts, &Stock)
}

#[wasm_bindgen(js_name = buildInfo)]
pub fn build_info() -> String {
    kit::build_info()
}

#[wasm_bindgen(js_name = debugState)]
pub fn debug_state() -> String {
    kit::debug_state()
}

#[wasm_bindgen(js_name = dumpTemplate)]
pub fn dump_template(name: &str) -> String {
    kit::template_of(name)
}

#[wasm_bindgen(js_name = lintReport)]
pub fn lint_report() -> String {
    kit::lint_report()
}