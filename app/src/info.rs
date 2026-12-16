//! Info pane: static metadata for the currently selected symbol, fetched
//! from `/api/metadata` (TradingView symbol pages, sqlite-cached a week
//! server-side) and rendered as label/value groups straight into the DOM —
//! the pane changes only on selection, so no redraw machinery is needed.
//!
//! Headlines used to live here; they now live in the newsroom's right
//! sidebar (`newsroom.rs::load_headlines`), reachable from the button in
//! this pane's heading.

use rustex1_kit::js;
use wasm_bindgen::prelude::*;

pub fn load(sym: &str) {
    let Some(el) = js::query("[data-info]") else { return };
    if sym.is_empty() {
        set(
            &el,
            "<p class=\"muted\">select a symbol to see its metadata</p>",
        );
        return;
    }
    set(&el, "<p class=\"muted\">loading metadata…</p>");
    let sym = sym.to_string();
    let path = format!("/api/metadata?symbol={sym}");
    rustex1_kit::api::get(&path, None, move |v| {
        let Some(el) = js::query("[data-info]") else { return };
        let err = js::get_str(&v, "error");
        let groups = js::get(&v, "groups");
        let Some(list) = groups.dyn_ref::<js_sys::Array>() else {
            set(&el, &note(&err));
            return;
        };
        if list.length() == 0 {
            set(&el, &note(&err));
            return;
        }

        // the business summary leads the pane
        let mut head = String::new();
        let desc = js::get_str(&v, "description");
        if !desc.is_empty() {
            let short: String = desc.chars().take(420).collect();
            head.push_str(&format!("<p class=\"info-d\">{}</p>", esc(&short)));
        }

        let mut groups_html = String::new();
        for i in 0..list.length() {
            let g = list.get(i);
            groups_html.push_str(&format!(
                "<div class=\"info-g\">{}</div>",
                esc(&js::get_str(&g, "title"))
            ));
            if let Some(rows) = js::get(&g, "rows").dyn_ref::<js_sys::Array>() {
                for j in 0..rows.length() {
                    if let Some(a) = rows.get(j).dyn_ref::<js_sys::Array>() {
                        let k = a.get(0).as_string().unwrap_or_default();
                        let val = a.get(1).as_string().unwrap_or_default();
                        groups_html.push_str(&format!(
                            "<div class=\"info-row\"><span class=\"info-k\">{}</span><span class=\"info-v\">{}</span></div>",
                            esc(&k),
                            esc(&val)
                        ));
                    }
                }
            }
        }

        set(&el, &format!("{head}{groups_html}"));
    });
}

fn note(err: &str) -> String {
    let msg = if err.is_empty() {
        "no metadata for this symbol".to_string()
    } else {
        err.to_string()
    };
    format!("<p class=\"muted\">{}</p>", esc(&msg))
}

fn set(el: &JsValue, html: &str) {
    js::set(el, "innerHTML", &JsValue::from_str(html));
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}