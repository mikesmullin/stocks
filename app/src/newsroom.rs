//! The newsroom: article view + headline sidebar.
//!
//! Two feeds land here:
//!
//! - `load_headlines(sym)` — the selected symbol's headlines (`/api/news`),
//!   rendered as the right sidebar inside the news card. Rows carry
//!   `data-url`/`data-title`; one document-level click listener turns a
//!   click on them into `store::open_news` (plain clicks only — middle /
//!   ctrl / shift keep the browser's new-tab behaviour, and the `href`
//!   stays as the no-JS fallback).
//! - `load(url, title)` — the article itself: the server runs an agl agent
//!   that reads the page and returns only its text; the client splits it
//!   into paragraphs (blank lines) and writes them into `[data-news]` as
//!   one innerHTML. Paragraphs word-wrap at the card's 650px measure —
//!   single newlines inside a paragraph become spaces, never `<br>`.

use rustex1_kit::{js, mjs};
use wasm_bindgen::prelude::*;

thread_local! {
    /// The url the last `load()` asked for; a superseded response is dropped.
    static WANTED: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    /// The symbol the sidebar was last filled for; same drop-on-stale rule.
    static WANTED_SYM: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    /// Reject older headline responses, including requests for the same symbol.
    static HEADLINE_REQUEST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// url → byline ("Benzinga · 10h"), captured when the rail renders so
    /// the article head can carry it under the headline.
    static BYLINES: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// The lazy first-headline default fires at most once per page.
    static AUTO_OPENED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The filing URL currently embedded in the article pane ("" = none);
    /// headline and filing rows highlight against it.
    static FILING_URL: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    /// One-shot: the persisted ?f= has been resolved against the rail.
    static FILING_RESOLVED: std::cell::Cell<bool> = std::cell::Cell::new(false);
    /// The current thread's raw (question, answer) pairs, for the copy button.
    static ASK_TURNS: std::cell::RefCell<Vec<(String, String)>> = std::cell::RefCell::new(Vec::new());
    /// The symbol the filings rail was last filled for; same stale-drop rule.
    static FIL_SYM: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    /// The delegated filing click handler, kept alive for the page's life.
    static FIL_HANDLERS: std::cell::RefCell<Vec<JsValue>> =
        std::cell::RefCell::new(Vec::new());
    /// url → cached follow-up question count, for the rail's indicator.
    static ASK_COUNTS: std::cell::RefCell<std::collections::HashMap<String, usize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Attach the delegated headline click once. The listener lives on
/// `document`, so it survives every sidebar repaint and route swap.
pub fn bind_headlines() {
    let handler = js::fn1(move |ev: JsValue| {
        if js::get_num(&ev, "button") != 0.0
            || js::get_bool(&ev, "ctrlKey")
            || js::get_bool(&ev, "metaKey")
            || js::get_bool(&ev, "shiftKey")
        {
            return JsValue::UNDEFINED;
        }
        let target = js::get(&ev, "target");
        if !js::get(&target, "closest").is_function() {
            return JsValue::UNDEFINED;
        }
        let row = js::call(&target, "closest", &[JsValue::from_str(".news-row")]);
        if js::is_missing(&row) {
            return JsValue::UNDEFINED;
        }
        let attr = |name: &str| -> String {
            js::call(&row, "getAttribute", &[JsValue::from_str(name)])
                .as_string()
                .unwrap_or_default()
        };
        let url = attr("data-url");
        if url.is_empty() {
            return JsValue::UNDEFINED;
        }
        let title = attr("data-title");
        let origin = attr("data-origin");
        let _ = js::call(&ev, "preventDefault", &[]);
        crate::store::open_news(&url, &title, &origin);
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &js::document(),
        "addEventListener",
        &[JsValue::from_str("click"), handler],
    );
}

/// Fill the news card's headline sidebar for `sym`.
pub fn load_headlines(sym: &str) {
    request_headlines(sym, false);
}

pub fn refresh_headlines() {
    request_headlines(&crate::store::selected(), true);
}

fn request_headlines(sym: &str, refresh: bool) {
    let request = HEADLINE_REQUEST.with(|n| { let next = n.get().wrapping_add(1); n.set(next); next });
    let Some(box_) = js::query("[data-news-side]") else {
        return;
    };
    if sym.is_empty() {
        WANTED_SYM.with(|w| w.borrow_mut().clear());
        set_side(&box_, "<p class=\"muted news-empty\">select a symbol</p>");
        return;
    }
    WANTED_SYM.with(|w| *w.borrow_mut() = sym.to_string());
    set_side(&box_, "<p class=\"muted news-empty\">loading headlines…</p>");
    let owned = sym.to_string();
    let path = format!("/api/news?symbol={sym}{}", if refresh { "&refresh=1" } else { "" });
    rustex1_kit::api::get(&path, None, move |v| {
        if HEADLINE_REQUEST.with(|n| n.get() != request) || WANTED_SYM.with(|w| *w.borrow() != owned) {
            return;
        }
        let hv = js::get(&v, "headlines");
        let Some(list) = hv.dyn_ref::<js_sys::Array>() else {
            set_side(&box_, &empty_note(&js::get_str(&v, "error")));
            return;
        };
        let err = js::get_str(&v, "error");
        if list.length() == 0 {
            set_side(&box_, &empty_note(&err));
            return;
        }
        let mut out = String::new();
        for i in 0..list.length() {
            let h = list.get(i);
            let title = js::get_str(&h, "title");
            let src = js::get_str(&h, "source");
            let epoch = js::get_num(&h, "publishedEpoch") as i64;
            let link = js::get_str(&h, "link");
            let origin = js::get_str(&h, "origin");
            let when = ago(epoch);
            let meta = if src.is_empty() { when } else { format!("{src} · {when}") };
            if link.is_empty() {
                // nothing to open — title only
                out.push_str(&format!(
                    "<div class=\"news-row\"><span class=\"news-t\">{}</span></div>",
                    esc(&title)
                ));
            } else {
                // the byline rides to the article head via BYLINES
                BYLINES.with(|b| {
                    b.borrow_mut().insert(link.clone(), meta.clone());
                });
                out.push_str(&format!(
                    "<a class=\"news-row\" href=\"{link}\" target=\"_blank\" rel=\"noopener\" data-url=\"{link}\" data-title=\"{title}\" data-origin=\"{origin}\"><span class=\"news-t\">{}</span></a>",
                    esc(&title),
                    link = esc(&link),
                    title = esc(&title),
                    origin = esc(&origin),
                ));
            }
        }
        set_side(&box_, &out);
        mark_active();
        maybe_autoopen();
        fetch_ask_counts();
    });
}

/// Pull the per-article question counts and mark the rail rows that have
/// a cached follow-up thread, so the reader can see where their questions
/// live without clicking through every headline.
fn fetch_ask_counts() {
    rustex1_kit::api::get("/api/askcounts", None, |v| {
        let cv = js::get(&v, "counts");
        let Some(arr) = cv.dyn_ref::<js_sys::Array>() else {
            return;
        };
        ASK_COUNTS.with(|c| c.borrow_mut().clear());
        for i in 0..arr.length() {
            let e = arr.get(i);
            let url = js::get_str(&e, "url");
            let n = js::get_num(&e, "n") as usize;
            if !url.is_empty() && n > 0 {
                ASK_COUNTS.with(|c| c.borrow_mut().insert(url, n));
            }
        }
        mark_ask_counts();
    });
}

/// Paint the indicator on each rail row from ASK_COUNTS: a chat icon +
/// the question count, appended to the headline text. Rows with no cached
/// thread get none.
fn mark_ask_counts() {
    let counts = ASK_COUNTS.with(|c| c.borrow().clone());
    // headline rows badge their title; filing rows badge the row itself
    for sel in [".news-row[data-url]", ".filing-row[data-url]"] {
        let Some(rows) = js::query_all(sel) else {
            continue;
        };
        let n = js::get_num(&rows, "length") as usize;
        for i in 0..n {
            let row = js::get(&rows, &i.to_string());
            let url = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
                .as_string()
                .unwrap_or_default();
            let cnt = counts.get(&url).copied().unwrap_or(0);
            let target = if sel.starts_with(".news-row") {
                js::query_within(&row, ".news-t")
            } else {
                Some(row.clone())
            };
            let Some(t) = target else {
                continue;
            };
            // drop any stale indicator, then re-add when there are questions
            if let Some(old) = js::query_within(&row, ".news-ask") {
                let _ = js::call(&old, "remove", &[]);
            }
            if cnt > 0 {
                let _ = js::call(
                    &t,
                    "insertAdjacentHTML",
                    &[
                        JsValue::from_str("beforeend"),
                        JsValue::from_str(&format!(
                            "<span class=\"news-ask\"><i class=\"ph ph-chat-dots\"></i>{cnt}</span>"
                        )),
                    ],
                );
            }
        }
    }
}

/// The url the follow-up thread is attributed to: the embedded filing's
/// document when one is open, else the open article's headline url.
fn subject_url() -> String {
    let filing = FILING_URL.with(|f| f.borrow().clone());
    if !filing.is_empty() {
        filing
    } else {
        crate::store::news_url()
    }
}

/// Clear and re-render the cached follow-up thread for `url` below the
/// pane; a stale response (the subject moved on) is dropped.
fn load_ask_log(url: &str) {
    if let Some(log) = js::query("[data-ask-log]") {
        js::set(&log, "innerHTML", &JsValue::from_str(""));
    }
    ASK_TURNS.with(|t| t.borrow_mut().clear());
    if url.is_empty() {
        return;
    }
    let enc = js::describe(&js::call_global(
        "encodeURIComponent",
        &[JsValue::from_str(url)],
    ));
    let owned_url = url.to_string();
    rustex1_kit::api::get(&format!("/api/asklog?url={enc}"), None, move |v| {
        if subject_url() != owned_url {
            return;
        }
        let Some(log) = js::query("[data-ask-log]") else {
            return;
        };
        let turns = js::get(&v, "turns");
        let Some(arr) = turns.dyn_ref::<js_sys::Array>() else {
            return;
        };
        let mut html = String::new();
        for i in 0..arr.length() {
            let t = arr.get(i);
            let q = js::get_str(&t, "q");
            let a = js::get_str(&t, "a");
            let epoch = js::get_num(&t, "t") as i64;
            let when = if epoch > 0 {
                format!("<div class=\"ask-q-time\">{}</div>", ago(epoch))
            } else {
                String::new()
            };
            ASK_TURNS.with(|t| t.borrow_mut().push((q.clone(), a.clone())));
            html.push_str(&ask_q_html(i as usize, &q));
            html.push_str(&when);
            html.push_str(&format!(
                "<div class=\"ask-a\" data-idx=\"{i}\">{}</div>",
                md_paragraphs(&a)
            ));
        }
        html.push_str(&ask_copy_html());
        js::set(&log, "innerHTML", &JsValue::from_str(&html));
        reapply_highlights();
    });
}

/// Lazy default: the first time the newsroom becomes visible with no
/// article up yet, open its first headline instead of showing a hint.
/// Called when the rail renders (deep-link boots land here) and from the
/// visibility observer (tab clicks and history pops land there).
fn maybe_autoopen() {
    if AUTO_OPENED.with(|f| f.get()) {
        return;
    }
    if !crate::store::news_url().is_empty() {
        return;
    }
    let Some(card) = js::query(".news-card") else {
        return;
    };
    if js::get_str(&card, "className").contains("hide") {
        return;
    }
    let Some(rows) = js::query_all(".news-side .news-row[data-url]") else {
        return;
    };
    // a persisted ?f= owns the pane: the rail opens the filing, not an article
    if !crate::store::url_filing_hash().is_empty() {
        return;
    }
    if js::get_num(&rows, "length") == 0.0 {
        return;
    }
    AUTO_OPENED.with(|f| f.set(true));
    // a persisted ?h= hash wins over the first headline: resolve it to its
    // row (the headline set is short, so the match is cheap); fall back to
    // the first headline when the hash names nothing on the rail
    let want = crate::store::url_headline_hash();
    let n = js::get_num(&rows, "length") as usize;
    let mut target = js::get(&rows, "0");
    if !want.is_empty() {
        for i in 0..n {
            let row = js::get(&rows, &i.to_string());
            let u = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
                .as_string()
                .unwrap_or_default();
            if crate::store::headline_hash(&u) == want {
                target = row;
                break;
            }
        }
    }
    let attr = |name: &str| -> String {
        js::call(&target, "getAttribute", &[JsValue::from_str(name)])
            .as_string()
            .unwrap_or_default()
    };
    let url = attr("data-url");
    if url.is_empty() {
        return;
    }
    let title = attr("data-title");
    let origin = attr("data-origin");
    crate::store::open_news(&url, &title, &origin);
}

/// Watch the news card for the moment it stops being `hide`d — that is
/// "the newsroom was made visible" — and lazy-open the first headline.
pub fn watch_visible() {
    let Some(card) = js::query(".news-card") else {
        return;
    };
    let cb = js::fn1(move |_mutations: JsValue| {
        maybe_autoopen();
        maybe_filings();
        JsValue::UNDEFINED
    });
    // MutationObserver is a class: Reflect::construct, not a plain call
    let Ok(ctor) = js::get(&js::global(), "MutationObserver")
        .dyn_into::<js_sys::Function>()
    else {
        return;
    };
    let args = js::new_array();
    args.push(&cb);
    let Ok(mo) = js_sys::Reflect::construct(&ctor, &args) else {
        return;
    };
    let opts = js::new_object();
    js::set(&opts, "attributes", &JsValue::TRUE);
    let filter = js::new_array();
    filter.push(&JsValue::from_str("class"));
    js::set(&opts, "attributeFilter", &filter.into());
    let _ = js::call(&mo, "observe", &[card, opts.into()]);
}

/// Highlight the sidebar row whose url is the article currently open.
fn mark_active() {
    // while a filing owns the pane, no headline row counts as open
    let want = if FILING_URL.with(|f| f.borrow().is_empty()) {
        crate::store::news_url()
    } else {
        String::new()
    };
    let Some(rows) = js::query_all(".news-row[data-url]") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        let url = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
            .as_string()
            .unwrap_or_default();
        if url == want && !want.is_empty() {
            js::set_attr(&row, "data-sel", "1");
        } else {
            js::set_attr(&row, "data-sel", "0");
        }
    }
}

fn empty_note(err: &str) -> String {
    let msg = if err.is_empty() {
        "no headlines".to_string()
    } else {
        err.to_string()
    };
    format!("<p class=\"muted news-empty\">{}</p>", esc(&msg))
}

fn set_side(el: &JsValue, html: &str) {
    js::set(el, "innerHTML", &JsValue::from_str(html));
}

/// The loading loop shown while the agent reads the page: a self-contained
/// svg (its own keyframes, `rs-` prefixed), inlined so it inherits the
/// theme's `--text` / `--accent` / `--panel`.
const ROBOT_SHERLOCK: &str = include_str!("robot_sherlock.svg");

/// Fetch and render the article for `url`.
pub fn load(url: &str, title: &str) {
    if url.is_empty() {
        return;
    }
    WANTED.with(|w| *w.borrow_mut() = url.to_string());
    // an article takes the pane back from any open filing
    FILING_URL.with(|f| *f.borrow_mut() = String::new());
    mark_filings_active();
    set_html(&format!(
        "<div class=\"news-loading\" role=\"status\" aria-label=\"fetching article\">{ROBOT_SHERLOCK}</div>"
    ));
    mark_active();

    let enc = |s: &str| {
        js::describe(&js::call_global(
            "encodeURIComponent",
            &[JsValue::from_str(s)],
        ))
    };
    // re-render the cached follow-up thread for this article, if any
    load_ask_log(url);
    let mut path = format!("/api/newsroom?url={}", enc(url));
    if !title.is_empty() {
        path.push_str(&format!("&title={}", enc(title)));
    }

    let owned = url.to_string();
    rustex1_kit::api::get(&path, None, move |v| {
        if WANTED.with(|w| *w.borrow() != owned) {
            return;
        }
        let text = js::get_str(&v, "text");
        if text.is_empty() {
            let err = js::get_str(&v, "error");
            let msg = if err.is_empty() {
                "no article text came back".to_string()
            } else {
                err
            };
            set_note(&format!("could not extract the article — {}", esc(&msg)));
            return;
        }
        // the agent's refusal for pages with no article prose
        if text.starts_with("NO ARTICLE") {
            set_note(&esc(&text));
            return;
        }
        let url = js::get_str(&v, "url");
        let title = js::get_str(&v, "title");
        let summary = js::get_str(&v, "summary");
        let byline = BYLINES.with(|b| b.borrow().get(&owned).cloned()).unwrap_or_default();
        let mut head = String::new();
        if !title.is_empty() {
            head.push_str(&format!("<h2 class=\"news-title\">{}</h2>", esc(&title)));
        }
        if !byline.is_empty() {
            head.push_str(&format!("<p class=\"news-byline\">{}</p>", esc(&byline)));
        }
        if !head.is_empty() {
            head = format!("<div class=\"news-head\">{head}</div>");
        }
        let sum = if summary.trim().is_empty() {
            String::new()
        } else {
            summary_html(&summary)
        };
        let republican = js::get_str(&v, "republican");
        let democrat = js::get_str(&v, "democrat");
        let takes = takes_html(&republican, &democrat);
        let positive = js::get_str(&v, "positive_factors");
        let negative = js::get_str(&v, "negative_factors");
        let factors = factors_html(&positive, &negative);
        // the summary + takes sit in the left column, the factors in the
        // right one — a single column when there are no factors
        let grid = if factors.is_empty() {
            format!("{sum}{takes}")
        } else {
            format!(
                "<div class=\"news-factors\"><div class=\"news-factors-left\">{sum}{takes}</div>{factors}</div>"
            )
        };
        // the Source button points at the original publisher url; the feed
        // carries none for some items, and then there is no button
        set_html(&format!(
            "{head}{grid}{}{}",
            render(&text),
            source_link(&crate::store::news_origin())
        ));
        reapply_highlights();
    });
}

// ── follow-up questions ────────────────────────────────────────────────────
//
// The input under the article sends the question to `/api/ask`, where an
// agl agent answers it — its primary tool being the operator's
// web-researcher. Answers stack in the log above the input; the completed
// turns ride along with the next question as context.

/// Attach the delegated Enter handler once. The listener lives on
/// `document`, so it survives every repaint and route swap.
pub fn bind_ask() {
    let handler = js::fn1(move |ev: JsValue| {
        if js::get_str(&ev, "key") != "Enter" {
            return JsValue::UNDEFINED;
        }
        let target = js::get(&ev, "target");
        if !js::get(&target, "closest").is_function() {
            return JsValue::UNDEFINED;
        }
        let input = js::call(&target, "closest", &[JsValue::from_str("[data-ask-input]")]);
        if js::is_missing(&input) {
            return JsValue::UNDEFINED;
        }
        let _ = js::call(&ev, "preventDefault", &[]);
        ask();
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &js::document(),
        "addEventListener",
        &[JsValue::from_str("keydown"), handler],
    );
    let del = js::fn1(move |ev: JsValue| {
        let target = js::get(&ev, "target");
        let btn = js::call(&target, "closest", &[JsValue::from_str(".ask-del")]);
        if js::is_missing(&btn) {
            return JsValue::UNDEFINED;
        }
        let q = js::call(&btn, "closest", &[JsValue::from_str(".ask-q")]);
        if js::is_missing(&q) {
            return JsValue::UNDEFINED;
        }
        let idx = js::call(&q, "getAttribute", &[JsValue::from_str("data-idx")])
            .as_string()
            .unwrap_or_default();
        let Some(log) = js::query("[data-ask-log]") else {
            return JsValue::UNDEFINED;
        };
        // the bubble, its asked-at, and the matching answer
        let time = js::get(&q, "nextElementSibling");
        let _ = js::call(&q, "remove", &[]);
        if !js::is_missing(&time) && js::get_str(&time, "className").contains("ask-q-time") {
            let _ = js::call(&time, "remove", &[]);
        }
        if let Some(a) = js::query_within(&log, &format!(".ask-a[data-idx=\"{idx}\"]")) {
            let _ = js::call(&a, "remove", &[]);
        }
        if let Ok(i) = idx.parse::<usize>() {
            ASK_TURNS.with(|t| {
                let mut v = t.borrow_mut();
                if i < v.len() {
                    v.remove(i);
                }
            });
        }
        // drop it from the cache and reset the thread's context window
        let url = subject_url();
        let enc = js::describe(&js::call_global(
            "encodeURIComponent",
            &[JsValue::from_str(&url)],
        ));
        rustex1_kit::api::get(&format!("/api/askdel?url={enc}&idx={idx}"), None, |_| {});
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &js::document(),
        "addEventListener",
        &[JsValue::from_str("click"), del],
    );
    let cp = js::fn1(move |ev: JsValue| {
        let target = js::get(&ev, "target");
        let btn = js::call(&target, "closest", &[JsValue::from_str(".ask-copy")]);
        if js::is_missing(&btn) {
            return JsValue::UNDEFINED;
        }
        // the whole thread as the researcher's transcript markdown, with
        // any highlights quoted above their paragraph
        let stock = js::get(&js::global(), "__stockHi");
        let text = if js::is_missing(&stock) {
            String::new()
        } else {
            js::call(&stock, "transcript", &[])
                .as_string()
                .unwrap_or_default()
        };
        let clip = js::get(&js::get(&js::global(), "navigator"), "clipboard");
        if !js::is_missing(&clip) && js::get(&clip, "writeText").is_function() {
            let _ = js::call(&clip, "writeText", &[JsValue::from_str(&text)]);
            // confirm: a green check with a brief pop, then back to the glyph
            if let Some(i) = js::query_within(&btn, "i") {
                js::set_attr(&i, "class", "ph ph-check");
            }
            js::set_attr(&btn, "class", "ask-copy copied");
            let revert = js::fn0(move || {
                if let Some(i) = js::query_within(&btn, "i") {
                    js::set_attr(&i, "class", "ph ph-copy");
                }
                js::set_attr(&btn, "class", "ask-copy");
                JsValue::UNDEFINED
            });
            let _ = js::call_global("setTimeout", &[revert, JsValue::from_f64(1500.0)]);
        }
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &js::document(),
        "addEventListener",
        &[JsValue::from_str("click"), cp],
    );
}

// ── highlighter ──────────────────────────────────────────────────────────────
//
// Selecting text in an article or an answer wraps it in <span class="hi">;
// clicking a highlight removes it. The snippets persist per symbol.

/// The DOM surgery lives in a little injected script; wasm only wires the
/// events and the per-symbol storage.
const HI_JS: &str = r#"
window.__stockHi = {
  wrap() {
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) return '';
    const range = sel.getRangeAt(0);
    let node = range.commonAncestorContainer;
    let scope = null;
    while (node && node !== document) {
      const cl = node.classList;
      if (cl && (cl.contains('news-body') || cl.contains('ask-a'))) { scope = node; break; }
      node = node.parentNode;
    }
    if (!scope) return '';
    const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT);
    const targets = [];
    while (walker.nextNode()) {
      const t = walker.currentNode;
      if (range.intersectsNode(t)) targets.push(t);
    }
    let text = '';
    const made = [];
    for (const t of targets) {
      let start = 0, end = t.length;
      if (range.startContainer === t) start = range.startOffset;
      if (range.endContainer === t) end = range.endOffset;
      if (start >= end) continue;
      const span = document.createElement('span');
      span.className = 'hi';
      made.push(span);
      const after = t.splitText(end);
      const mid = t.splitText(start);
      t.parentNode.insertBefore(span, after);
      span.appendChild(mid);
      text += mid.nodeValue;
    }
    for (const sp of made) sp.dataset.hi = text;
    sel.removeAllRanges();
    return text;
  },
  unwrap(el) {
    const parent = el.parentNode;
    if (!parent) return;
    while (el.firstChild) parent.insertBefore(el.firstChild, el);
    parent.removeChild(el);
    parent.normalize();
  },
  reapply(snippets) {
    for (const s of snippets) {
      if (!s) continue;
      for (const scope of document.querySelectorAll('.news-body, .ask-a')) {
        // wrap one occurrence per pass, re-walking until none remain, so a
        // snippet spanning several text nodes still lands
        let guard = 0;
        while (guard++ < 50) {
          const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT);
          const nodes = [];
          while (walker.nextNode()) {
            const t = walker.currentNode;
            if (t.parentElement && t.parentElement.classList.contains('hi')) continue;
            nodes.push(t);
          }
          let full = '';
          const spans = nodes.map(t => { const st = full.length; full += t.nodeValue; return [st, full.length]; });
          const idx = full.indexOf(s);
          if (idx === -1) break;
          const end = idx + s.length;
          for (let i = 0; i < nodes.length; i++) {
            const st = spans[i][0], en = spans[i][1];
            const a = Math.max(idx, st), b = Math.min(end, en);
            if (a >= b) continue;
            const t = nodes[i];
            const span = document.createElement('span');
            span.className = 'hi';
            span.dataset.hi = s;
            const after = t.splitText(b - st);
            const mid = t.splitText(a - st);
            t.parentNode.insertBefore(span, after);
            span.appendChild(mid);
          }
        }
      }
    }
  },
  answerText(a) {
    const parts = [];
    for (const block of a.children) {
      if (block.tagName === 'TABLE') {
        parts.push(this.tableText(block));
        continue;
      }
      if (block.tagName === 'UL' || block.tagName === 'OL') {
        parts.push(this.listText(block));
        continue;
      }
      const uniq = [...new Set([...block.querySelectorAll('.hi')].map(s => s.textContent))];
      const text = block.textContent.trim();
      if (!text) continue;
      const prefix = uniq.length ? uniq.map(h => `> ${h}`).join('\n') + '\n\n' : '';
      parts.push(prefix + text);
    }
    return parts.join('\n\n');
  },
  tableText(t) {
    const rows = [...t.querySelectorAll('tr')].map(tr =>
      [...tr.children].map(c => c.textContent.trim().replace(/\|/g, '\\|'))
    );
    if (!rows.length) return '';
    const line = (r) => '| ' + r.join(' | ') + ' |';
    return [
      line(rows[0]),
      '| ' + rows[0].map(() => '---').join(' | ') + ' |',
      ...rows.slice(1).map(line),
    ].join('\n');
  },
  listText(l) {
    const items = [...l.children]
      .filter(c => c.tagName === 'LI')
      .map(li => li.textContent.trim().replace(/\s*\n\s*/g, ' '));
    return items
      .map((t, i) => (l.tagName === 'OL' ? `${i + 1}. ` : '- ') + t)
      .join('\n');
  },
  transcript() {
    const blocks = [];
    for (const q of document.querySelectorAll('.ask-q')) {
      const qt = q.textContent.trim();
      let a = q.nextElementSibling;
      while (a && !a.classList.contains('ask-a')) a = a.nextElementSibling;
      blocks.push(`> User: ${qt.replace(/\s*\n\s*/g, ' ')}\n\n${a ? this.answerText(a) : ''}`);
    }
    return blocks.join('\n\n---\n\n');
  }
};
"#;

fn hi_key(sym: &str) -> String {
    format!("stock.hi.{sym}")
}

/// The saved highlight snippets for `sym`.
fn hi_list(sym: &str) -> Vec<String> {
    let Some(text) = crate::store::ls_get_key(&hi_key(sym)) else {
        return Vec::new();
    };
    let json = js::get(&js::global(), "JSON");
    let v = js::call(&json, "parse", &[JsValue::from_str(&text)]);
    let Some(arr) = v.dyn_ref::<js_sys::Array>() else {
        return Vec::new();
    };
    (0..arr.length()).filter_map(|i| arr.get(i).as_string()).collect()
}

fn hi_save(sym: &str, list: &[String]) {
    let mut s = String::from("[");
    for (i, x) in list.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "\"{}\"",
            x.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    s.push(']');
    crate::store::ls_set_key(&hi_key(sym), &s);
}

/// Wire the highlighter: inject the script, then the delegated mouseup
/// (wrap + save) and click (unwrap + forget) listeners.
pub fn bind_highlight() {
    let doc = js::document();
    let script = js::call(&doc, "createElement", &[JsValue::from_str("script")]);
    js::set_str(&script, "textContent", HI_JS);
    let heads = js::call(&doc, "getElementsByTagName", &[JsValue::from_str("head")]);
    let head = js::get(&heads, "0");
    let _ = js::call(&head, "appendChild", &[script]);

    let up = js::fn1(move |_ev: JsValue| {
        let hi = js::get(&js::global(), "__stockHi");
        if js::is_missing(&hi) {
            return JsValue::UNDEFINED;
        }
        let text = js::call(&hi, "wrap", &[]).as_string().unwrap_or_default();
        if text.trim().is_empty() {
            return JsValue::UNDEFINED;
        }
        let sym = crate::store::selected();
        if sym.is_empty() {
            return JsValue::UNDEFINED;
        }
        let mut list = hi_list(&sym);
        if !list.contains(&text) {
            list.push(text);
            hi_save(&sym, &list);
        }
        JsValue::UNDEFINED
    });
    let _ = js::call(&doc, "addEventListener", &[JsValue::from_str("mouseup"), up]);

    let click = js::fn1(move |ev: JsValue| {
        let target = js::get(&ev, "target");
        let el = js::call(&target, "closest", &[JsValue::from_str(".hi")]);
        if js::is_missing(&el) {
            return JsValue::UNDEFINED;
        }
        let hi = js::call(&el, "getAttribute", &[JsValue::from_str("data-hi")])
            .as_string()
            .unwrap_or_default();
        let hi = if hi.is_empty() {
            js::get_str(&el, "textContent")
        } else {
            hi
        };
        let stock = js::get(&js::global(), "__stockHi");
        if !js::is_missing(&stock) {
            js::call(&stock, "unwrap", &[el]);
        }
        // a cross-node highlight is several spans; drop them all
        if let Some(all) = js::query_all(".hi") {
            let n = js::get_num(&all, "length") as usize;
            for i in 0..n {
                let s = js::get(&all, &i.to_string());
                let sh = js::call(&s, "getAttribute", &[JsValue::from_str("data-hi")])
                    .as_string()
                    .unwrap_or_default();
                if sh == hi {
                    if !js::is_missing(&stock) {
                        js::call(&stock, "unwrap", &[s]);
                    }
                }
            }
        }
        let sym = crate::store::selected();
        if !sym.is_empty() && !hi.is_empty() {
            let mut list = hi_list(&sym);
            // a tagged span names the whole snippet; an untagged one only
            // part of it, so drop any snippet containing it
            list.retain(|s| s != &hi && !s.contains(&hi));
            hi_save(&sym, &list);
        }
        JsValue::UNDEFINED
    });
    let _ = js::call(&doc, "addEventListener", &[JsValue::from_str("click"), click]);
}

/// Re-wrap the saved snippets into freshly-rendered article/answer HTML.
pub fn reapply_highlights() {
    let sym = crate::store::selected();
    if sym.is_empty() {
        return;
    }
    let list = hi_list(&sym);
    if list.is_empty() {
        return;
    }
    let hi = js::get(&js::global(), "__stockHi");
    if js::is_missing(&hi) {
        return;
    }
    let refs: Vec<&str> = list.iter().map(|s| s.as_str()).collect();
    let arr = js::array_of(&refs);
    js::call(&hi, "reapply", &[arr.into()]);
}

/// One follow-up: the question joins the log, the prior turns ride along
/// as context, and the agent's answer lands above the input when it comes
/// back.
fn ask() {
    let Some(input) = js::query("[data-ask-input]") else {
        return;
    };
    let question = js::get_str(&input, "value");
    let question = question.trim().to_string();
    if question.is_empty() {
        return;
    }
    js::set(&input, "value", &JsValue::from_str(""));
    append_turn("q", &question, now_epoch());
    append_turn("pending", "", 0);
    let payload = js::new_object();
    js::set(&payload, "question", &JsValue::from_str(&question));
    // the agent is grounded in what the reader is looking at: the symbol
    // and the open article's url (the server pulls the rest from its caches);
    // the session keys the retained-history agent the question appends to
    js::set(&payload, "symbol", &JsValue::from_str(&crate::store::selected()));
    js::set(&payload, "article_url", &JsValue::from_str(&subject_url()));
    rustex1_kit::api::post_json("/api/ask", &payload, move |v| {
        remove_pending();
        let answer = js::get_str(&v, "answer");
        if !answer.is_empty() {
            append_turn("a", &answer, 0);
            // the rail's indicator for this article gains a question
            let url = subject_url();
            ASK_COUNTS.with(|c| *c.borrow_mut().entry(url).or_insert(0) += 1);
            mark_ask_counts();
        } else {
            let err = js::get_str(&v, "error");
            let msg = if err.is_empty() {
                "no answer came back".to_string()
            } else {
                err
            };
            append_turn("err", &msg, 0);
        }
    });
}

/// The copy-whole-conversation button — the thread's last element.
fn ask_copy_html() -> String {
    "<div class=\"ask-copy-row\"><button class=\"ask-copy\" type=\"button\" title=\"copy the whole conversation\"><i class=\"ph ph-copy\"></i></button></div>"
        .to_string()
}

/// One question bubble: the hover-revealed trash affordance plus the text,
/// tagged with its turn index so a delete can name the pair.
fn ask_q_html(idx: usize, q: &str) -> String {
    format!(
        "<div class=\"ask-q\" data-idx=\"{idx}\"><button class=\"ask-del\" type=\"button\" title=\"remove this question and its answer\"><i class=\"ph ph-trash\"></i></button>{}</div>",
        esc(q)
    )
}

/// One turn in the ask log: `q` the user's question (with its asked-at
/// relative time, right-aligned under it), `a` the agent's markdown
/// answer, `pending` the researching indicator, anything else an error
/// note. `epoch` is the question's asked-at (seconds); 0 hides the time.
fn append_turn(kind: &str, text: &str, epoch: i64) {
    let Some(log) = js::query("[data-ask-log]") else {
        return;
    };
    let html = match kind {
        "q" => {
            let when = if epoch > 0 {
                format!("<div class=\"ask-q-time\">{}</div>", ago(epoch))
            } else {
                String::new()
            };
            let idx = js::query_all(".ask-log .ask-q")
                .map(|r| js::get_num(&r, "length") as usize)
                .unwrap_or(0);
            ASK_TURNS.with(|t| t.borrow_mut().push((text.to_string(), String::new())));
            format!("{}{when}", ask_q_html(idx, text))
        }
        "a" => {
            let idx = js::query_all(".ask-log .ask-a")
                .map(|r| js::get_num(&r, "length") as usize)
                .unwrap_or(0);
            ASK_TURNS.with(|t| {
                if let Some(last) = t.borrow_mut().last_mut() {
                    last.1 = text.to_string();
                }
            });
            format!(
                "<div class=\"ask-a\" data-idx=\"{idx}\">{}</div>",
                md_paragraphs(text)
            )
        }
        "pending" => "<div class=\"ask-pending\"><i class=\"ph ph-circle-notch ph-spin\"></i>researching…</div>".to_string(),
        _ => format!("<div class=\"ask-err\">{}</div>", esc(text)),
    };
    // new turns land above the copy button, which stays last
    let anchor = js::query_within(&log, ".ask-copy-row");
    let _ = match anchor {
        Some(a) => js::call(
            &a,
            "insertAdjacentHTML",
            &[JsValue::from_str("beforebegin"), JsValue::from_str(&html)],
        ),
        None => js::call(
            &log,
            "insertAdjacentHTML",
            &[JsValue::from_str("beforeend"), JsValue::from_str(&html)],
        ),
    };
    reapply_highlights();
    // keep the newest turn in view — the scroll container is the shared
    // .news-scroll (article + thread), not the log itself
    if let Some(sc) = js::query(".news-scroll") {
        let sh = js::get_num(&sc, "scrollHeight");
        js::set(&sc, "scrollTop", &JsValue::from_f64(sh));
    }
}

fn remove_pending() {
    if let Some(el) = js::query(".ask-pending") {
        let _ = js::call(&el, "remove", &[]);
    }
}

/// Current wall-clock seconds, for a live turn's asked-at.
fn now_epoch() -> i64 {
    (js_sys::Date::new_0().get_time() / 1000.0) as i64
}

/// The article text as markdown blocks: headings, `- `/`* ` bullets, `1. `
/// ordered lists and paragraphs; newlines inside a paragraph become spaces
/// so the 650px measure word-wraps them. Inline markdown (**bold**, *em*,
/// `code`, [links](url)) resolves; a bare `[1]` citation stays literal.
fn render(text: &str) -> String {
    let out = md_blocks(text, false);
    if out.is_empty() {
        return "<p class=\"muted\">(the article came back empty)</p>".to_string();
    }
    out
}

/// A note in the article column — the html is pre-escaped by the caller
/// (the loading note carries a spinner glyph).
/// The agent's markdown summary as HTML: blank-line paragraphs with
/// inline `code`, **bold**, *italic* and [links](url). Everything the
/// model said is escaped before it reaches the DOM.
fn summary_html(md: &str) -> String {
    let out = md_paragraphs(md);
    if out.is_empty() {
        return String::new();
    }
    format!("<div class=\"news-summary\">{out}</div>")
}

/// Markdown → `<p>` blocks: blank lines separate paragraphs, single
/// newlines inside a paragraph become `<br>`, inline markdown resolves.
/// Consecutive `- `/`* ` lines group into a `<ul>` (research answers lean
/// on bullets; the article summary never has any).
/// Markdown → block HTML. `br` picks how single newlines inside a paragraph
/// join: `<br>` (summary/answers) or a space (article body, which word-wraps
/// at the measure). `#`..`######` headings, `- `/`* ` bullets and `1. `
/// ordered lists become their block elements; other lines are paragraphs
/// with inline markdown resolved.
fn md_blocks(md: &str, br: bool) -> String {
    let is_bullet = |l: &str| l.starts_with("- ") || l.starts_with("* ");
    let is_ol = |l: &str| {
        let d = l.chars().take_while(|c| c.is_ascii_digit()).count();
        d > 0 && l[d..].starts_with(". ")
    };
    // a pipe-table separator row: pipes, dashes, colons and spaces only
    let is_sep = |l: &str| {
        l.starts_with('|')
            && l.contains('-')
            && l.chars().all(|c| c == '|' || c == '-' || c == ':' || c == ' ')
    };
    let split_row = |l: &str| -> Vec<String> {
        l.trim()
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect()
    };
    let hashes = |l: &str| l.chars().take_while(|c| *c == '#').count();
    let is_heading = |l: &str| {
        let h = hashes(l);
        (1..=6).contains(&h) && l[h..].starts_with(' ')
    };
    let join = |lines: &[&str]| {
        lines
            .iter()
            .map(|l| md_inline(l))
            .collect::<Vec<_>>()
            .join(if br { "<br>" } else { " " })
    };
    let mut out = String::new();
    let mut fns: Vec<(String, String)> = Vec::new();
    for para in md.split("\n\n") {
        let lines: Vec<&str> = para
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let mut i = 0;
        let mut para_lines: Vec<&str> = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            if l.starts_with("[^") && l.contains("]: ") {
                // [^n]: source — a footnote definition, collected for the end
                let idx = l.find("]: ").unwrap_or(0);
                fns.push((l[2..idx].to_string(), l[idx + 3..].trim().to_string()));
                i += 1;
            } else if is_heading(l) {
                if !para_lines.is_empty() {
                    out.push_str(&format!("<p>{}</p>", join(&para_lines)));
                    para_lines.clear();
                }
                let h = hashes(l);
                out.push_str(&format!("<h{h}>{}</h{h}>", md_inline(l[h + 1..].trim())));
                i += 1;
            } else if is_bullet(l) {
                if !para_lines.is_empty() {
                    out.push_str(&format!("<p>{}</p>", join(&para_lines)));
                    para_lines.clear();
                }
                let mut items = String::new();
                while i < lines.len() && is_bullet(lines[i]) {
                    items.push_str(&format!("<li>{}</li>", md_inline(&lines[i][2..])));
                    i += 1;
                }
                out.push_str(&format!("<ul>{items}</ul>"));
            } else if is_ol(l) {
                if !para_lines.is_empty() {
                    out.push_str(&format!("<p>{}</p>", join(&para_lines)));
                    para_lines.clear();
                }
                let mut items = String::new();
                while i < lines.len() && is_ol(lines[i]) {
                    let d = lines[i].chars().take_while(|c| c.is_ascii_digit()).count();
                    items.push_str(&format!("<li>{}</li>", md_inline(&lines[i][d + 2..])));
                    i += 1;
                }
                out.push_str(&format!("<ol>{items}</ol>"));
            } else if l.starts_with('|') && i + 1 < lines.len() && is_sep(lines[i + 1]) {
                if !para_lines.is_empty() {
                    out.push_str(&format!("<p>{}</p>", join(&para_lines)));
                    para_lines.clear();
                }
                let header = split_row(l);
                let aligns: Vec<&str> = split_row(lines[i + 1])
                    .iter()
                    .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
                        (true, true) => "center",
                        (false, true) => "right",
                        _ => "left",
                    })
                    .collect();
                i += 2;
                let mut head = String::new();
                for (j, c) in header.iter().enumerate() {
                    let a = aligns.get(j).copied().unwrap_or("left");
                    head.push_str(&format!("<th style=\"text-align:{a}\">{}</th>", md_inline(c)));
                }
                let mut body = String::new();
                while i < lines.len() && lines[i].starts_with('|') {
                    body.push_str("<tr>");
                    for (j, c) in split_row(lines[i]).iter().enumerate() {
                        let a = aligns.get(j).copied().unwrap_or("left");
                        body.push_str(&format!("<td style=\"text-align:{a}\">{}</td>", md_inline(c)));
                    }
                    body.push_str("</tr>");
                    i += 1;
                }
                out.push_str(&format!(
                    "<table class=\"md-table\"><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>"
                ));
            } else {
                para_lines.push(l);
                i += 1;
            }
        }
        if !para_lines.is_empty() {
            out.push_str(&format!("<p>{}</p>", join(&para_lines)));
        }
    }
    if !fns.is_empty() {
        let mut items = String::new();
        for (id, text) in &fns {
            items.push_str(&format!("<li id=\"fn-{}\">{}</li>", esc(id), md_inline(text)));
        }
        out.push_str(&format!("<ol class=\"news-fns\">{items}</ol>"));
    }
    out
}

fn md_paragraphs(md: &str) -> String {
    md_blocks(md, true)
}

/// Inline markdown: the earliest opening delimiter wins, so *em* and
/// **strong** resolve in document order whichever comes first.
fn md_inline(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while !rest.is_empty() {
        let code = rest.find('`');
        let bold = rest.find("**");
        // a lone * (not part of a **) starts an emphasis span
        let italic = rest.find('*').filter(|i| rest.as_bytes().get(i + 1) != Some(&b'*'));
        // a bare `[` (a [1] citation) is not a link unless a `](` follows
        let link = rest.find('[').filter(|&i| rest[i..].contains("]("));
        // [^n] is a footnote reference, not a link
        let fnote = rest.find("[^");
        // a bare http(s):// url autolinks (GitHub style)
        let bare = [rest.find("http://"), rest.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let Some((i, kind)) = [
            code.map(|i| (i, 0u8)),
            bold.map(|i| (i, 1)),
            italic.map(|i| (i, 2)),
            link.map(|i| (i, 3)),
            fnote.map(|i| (i, 4)),
            bare.map(|i| (i, 5)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(i, _)| *i)
        else {
            out.push_str(&esc(rest));
            break;
        };
        out.push_str(&esc(&rest[..i]));
        let Some((html, end)) = span(rest, i, kind) else {
            // unterminated delimiter: leave it as literal text
            out.push_str(&esc(&rest[i..]));
            break;
        };
        out.push_str(&html);
        rest = &rest[end..];
    }
    out
}

/// The agent's two one-sentence political takes, under the summary. No
/// prefixes — the colour alone tells them apart.
fn takes_html(republican: &str, democrat: &str) -> String {
    let mut out = String::new();
    for (cls, text) in [("rep", republican), ("dem", democrat)] {
        let t = text.trim();
        if t.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "<p class=\"news-take news-take-{cls}\">{}</p>",
            esc(t)
        ));
    }
    if out.is_empty() {
        return String::new();
    }
    format!("<div class=\"news-takes\">{out}</div>")
}

/// The agent's tailwind/headwind lists, split on commas, as the right
/// column of the summary grid. Empty string when there are none.
fn factors_html(positive: &str, negative: &str) -> String {
    let mut out = String::new();
    for (cls, label, raw) in [("pos", "positives", positive), ("neg", "negatives", negative)] {
        let items: Vec<String> = raw
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if items.is_empty() {
            continue;
        }
        out.push_str("<div class=\"news-factors-");
        out.push_str(cls);
        out.push_str("\"><h4>");
        out.push_str(label);
        out.push_str("</h4><ul>");
        for it in &items {
            out.push_str(&format!("<li>{}</li>", esc(it)));
        }
        out.push_str("</ul></div>");
    }
    if out.is_empty() {
        return String::new();
    }
    let mut right = String::from("<div class=\"news-factors-right\">");
    right.push_str(&out);
    right.push_str("</div>");
    right
}

/// (html, offset past the closing delimiter) for the span opening at `i`.
fn span(rest: &str, i: usize, kind: u8) -> Option<(String, usize)> {
    match kind {
        0 => {
            let j = rest[i + 1..].find('`')?;
            Some((
                format!("<code>{}</code>", esc(&rest[i + 1..i + 1 + j])),
                i + 2 + j,
            ))
        }
        1 => {
            let j = rest[i + 2..].find("**")?;
            Some((
                format!("<strong>{}</strong>", esc(&rest[i + 2..i + 2 + j])),
                i + 4 + j,
            ))
        }
        2 => {
            let j = rest[i + 1..].find('*')?;
            Some((format!("<em>{}</em>", esc(&rest[i + 1..i + 1 + j])), i + 2 + j))
        }
        3 => {
            // [text](url)
            let k = rest[i..].find("](")?;
            let u = i + k + 2;
            let e = rest[u..].find(')')?;
            let text = &rest[i + 1..i + k];
            let url = &rest[u..u + e];
            let html = if url.starts_with("http://")
                || url.starts_with("https://")
                || url.starts_with('/')
            {
                format!(
                    "<a href=\"{}\" target=\"_blank\" rel=\"noopener\">{}</a>",
                    esc(url),
                    esc(text)
                )
            } else {
                esc(text)
            };
            Some((html, u + e + 1))
        }
        4 => {
            // [^n] -> superscript link to the footnote list
            let j = rest[i + 2..].find(']')?;
            let n = &rest[i + 2..i + 2 + j];
            Some((
                format!(
                    "<sup class=\"news-fn\"><a href=\"#fn-{}\">[{}]</a></sup>",
                    esc(n),
                    esc(n)
                ),
                i + 3 + j,
            ))
        }
        5 => {
            // bare url -> autolink; stop at whitespace, trim trailing punct
            let end = rest[i..]
                .find(char::is_whitespace)
                .map_or(rest.len(), |k| i + k);
            let url = rest[i..end].trim_end_matches(|c| {
                matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']')
            });
            Some((
                format!(
                    "<a href=\"{}\" target=\"_blank\" rel=\"noopener\">{}</a>",
                    esc(url),
                    esc(url)
                ),
                i + url.len(),
            ))
        }
        _ => None,
    }
}

fn set_note(html: &str) {
    set_html(&format!("<p class=\"news-note muted\">{html}</p>"));
}

/// The "open the original" link, trailing the prose inside the article
/// column (left-aligned with it).
fn source_link(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    format!(
        "<a class=\"btn ghost news-src\" href=\"{u}\" target=\"_blank\" rel=\"noopener\" title=\"open the original\"><i class=\"ph ph-arrow-square-out\"></i>source</a>",
        u = esc(url)
    )
}

fn set_html(html: &str) {
    if let Some(el) = js::query("[data-news]") {
        js::set(&el, "innerHTML", &JsValue::from_str(html));
    }
}

/// "just now" / "12m" / "3h" / "2d", then an absolute date past a week.
fn ago(epoch: i64) -> String {
    if epoch <= 0 {
        return String::new();
    }
    let now = (js_sys::Date::new_0().get_time() / 1000.0) as i64;
    let d = now - epoch;
    if d < 60 {
        return "just now".to_string();
    }
    if d < 3600 {
        return format!("{}m", d / 60);
    }
    if d < 86_400 {
        return format!("{}h", d / 3600);
    }
    if d < 7 * 86_400 {
        return format!("{}d", d / 86_400);
    }
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (_, m, day) = civil_from_days(epoch / 86_400);
    format!("{} {day}", M[(m as usize).saturating_sub(1).min(11)])
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ── EDGAR filings rail ─────────────────────────────────────────────────────
//
// `/api/filings` returns the selected symbol's newest EDGAR forms (server-
// cached a day). The rail lazy-fills when the newsroom becomes visible and
// re-fills when the selection changes while it is visible; a plain click
// embeds the filing in the article pane as an iframe (modifiers keep the
// native new-tab behaviour, and the href stays the no-JS fallback).

/// `2026-11-24` → `17d` (then `3mo`, `1y`) — the rail shows moves, not
/// calendars; the exact date rides in the row's title. Unparseable dates
/// pass through untouched.
fn rel_date(date: &str) -> String {
    let mut it = date.split('-');
    let y = it.next().and_then(|s| s.parse::<i64>().ok());
    let m = it.next().and_then(|s| s.parse::<i64>().ok());
    let d = it.next().and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (y, m, d) else {
        return date.to_string();
    };
    let epoch = days_from_civil(y, m, d) * 86_400;
    let now = (js_sys::Date::new_0().get_time() / 1000.0) as i64;
    let days = (now - epoch) / 86_400;
    if days <= 0 {
        "today".to_string()
    } else if days < 30 {
        format!("{days}d")
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

/// Hinnant's civil → days-since-epoch, the inverse of `civil_from_days`
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Attach the delegated filing click once — same document-level contract
/// as the headlines.
pub fn bind_filings() {
    let handler = js::fn1(move |ev: JsValue| {
        if js::get_num(&ev, "button") != 0.0
            || js::get_bool(&ev, "ctrlKey")
            || js::get_bool(&ev, "metaKey")
            || js::get_bool(&ev, "shiftKey")
        {
            return JsValue::UNDEFINED;
        }
        let target = js::get(&ev, "target");
        let row = js::call(&target, "closest", &[JsValue::from_str(".filing-row")]);
        if js::is_missing(&row) {
            return JsValue::UNDEFINED;
        }
        let url = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
            .as_string()
            .unwrap_or_default();
        if url.is_empty() {
            return JsValue::UNDEFINED;
        }
        let _ = js::call(&ev, "preventDefault", &[]);
        mjs::router_set("/news");
        open_filing(&url);
        JsValue::UNDEFINED
    });
    let g = js::global();
    let _ = js::call(&g, "addEventListener", &[JsValue::from_str("click"), handler.clone()]);
    FIL_HANDLERS.with(|h| h.borrow_mut().push(handler));
}

/// Fill the filings rail for `sym` ("loading filings…" → rows or an empty
/// note). Stale responses are dropped by the symbol check.
pub fn load_filings(sym: &str) {
    let Some(box_) = js::query("[data-filings]") else {
        return;
    };
    if sym.is_empty() {
        FIL_SYM.with(|w| w.borrow_mut().clear());
        set_side(&box_, "<p class=\"muted news-empty\">select a symbol</p>");
        return;
    }
    FIL_SYM.with(|w| *w.borrow_mut() = sym.to_string());
    set_side(&box_, "<p class=\"muted news-empty\">loading filings…</p>");
    let owned = sym.to_string();
    rustex1_kit::api::get(&format!("/api/filings?symbol={sym}"), None, move |v| {
        if FIL_SYM.with(|w| *w.borrow() != owned) {
            return;
        }
        let err = js::get_str(&v, "error");
        let list = js::get(&v, "filings");
        let Some(arr) = list.dyn_ref::<js_sys::Array>() else {
            set_side(&box_, &empty_note(&err));
            return;
        };
        if arr.length() == 0 {
            set_side(&box_, &empty_note(&err));
            return;
        }
        let mut out = String::new();
        let mut seen: Vec<String> = Vec::new();
        for i in 0..arr.length() {
            let f = arr.get(i);
            let form = js::get_str(&f, "form");
            // newest-first: the first row of a form name is its latest
            // filing; cached payloads predate the server-side dedupe
            if seen.contains(&form) {
                continue;
            }
            seen.push(form.clone());
            let date = js::get_str(&f, "date");
            let url = js::get_str(&f, "url");
            out.push_str(&format!(
                "<a class=\"filing-row\" href=\"{url}\" target=\"_blank\" rel=\"noopener\" data-url=\"{url}\" title=\"{date}\"><span class=\"filing-form\">{form}</span><span class=\"filing-date\">{rel}</span></a>",
                url = esc(&url),
                form = esc(&form),
                date = esc(&date),
                rel = esc(&rel_date(&date)),
            ));
        }
        set_side(&box_, &out);
        mark_filings_active();
        // a persisted ?f= hash wins: open the matching filing once
        if !FILING_RESOLVED.with(|f| f.get()) {
            FILING_RESOLVED.with(|f| f.set(true));
            let want = crate::store::url_filing_hash();
            if !want.is_empty() && FILING_URL.with(|f| f.borrow().is_empty()) {
                for i in 0..arr.length() {
                    let u = js::get_str(&arr.get(i), "url");
                    if crate::store::headline_hash(&u) == want {
                        open_filing(&u);
                        break;
                    }
                }
            }
        }
    });
}

/// Embed a filing document in the article pane: the pane is the same one
/// the article text lives in, so an iframe replaces it wholesale and the
/// next headline click replaces the iframe back.
/// The filing url currently embedded ("" when an article owns the pane).
pub fn filing_url() -> String {
    FILING_URL.with(|f| f.borrow().clone())
}

/// Drop the embedded filing (an article is taking the pane back).
pub fn clear_filing() {
    FILING_URL.with(|f| *f.borrow_mut() = String::new());
}

pub fn open_filing(url: &str) {
    if url.is_empty() {
        return;
    }
    FILING_URL.with(|f| *f.borrow_mut() = url.to_string());
    let Some(pane) = js::query("[data-news]") else {
        return;
    };
    // sec.gov refuses cross-origin framing (X-Frame-Options: SAMEORIGIN),
    // so the iframe loads the document through our same-origin proxy
    let enc = js::describe(&js::call_global(
        "encodeURIComponent",
        &[JsValue::from_str(url)],
    ));
    js::set(
        &pane,
        "innerHTML",
        &JsValue::from_str(&format!(
            "<iframe class=\"filing-frame\" src=\"/api/filing-doc?u={enc}\" title=\"EDGAR filing\"></iframe>"
        )),
    );
    mark_active();
    mark_filings_active();
    // the filing's own follow-up thread shows below the document
    load_ask_log(url);
    // mirror the selection into the querystring as &f= (drops &h=)
    crate::store::persist(&crate::store::selected());
}

/// Highlight the filing row whose document is embedded
fn mark_filings_active() {
    let want = FILING_URL.with(|f| f.borrow().clone());
    let Some(rows) = js::query_all(".filing-row[data-url]") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        let url = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
            .as_string()
            .unwrap_or_default();
        js::set_attr(
            &row,
            "data-sel",
            if !want.is_empty() && url == want {
                "1"
            } else {
                "0"
            },
        );
    }
}

/// Lazy-fill: the rail fills when the newsroom becomes visible (or comes
/// back empty after a remount) and re-fills when the selection moved.
fn maybe_filings() {
    let sym = crate::store::selected();
    if sym.is_empty() {
        return;
    }
    let filled = FIL_SYM.with(|w| *w.borrow() == sym)
        && js::query("[data-filings]")
            .map(|el| !js::get_str(&el, "innerHTML").is_empty())
            .unwrap_or(false);
    if filled {
        return;
    }
    load_filings(&sym);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_lists_and_citations() {
        let md = "### Sources\n1. Investing.com — rally\n2. TechCrunch — crash\n\nSee **bold** and [1] cite.";
        let html = md_blocks(md, false);
        assert!(html.contains("<h3>Sources</h3>"), "{html}");
        assert!(
            html.contains("<ol><li>Investing.com — rally</li><li>TechCrunch — crash</li></ol>"),
            "{html}"
        );
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(html.contains("[1]"), "{html}");
        assert!(!html.contains("###"), "{html}");
    }

    #[test]
    fn footnotes() {
        let md = "Rally [^1] driven.\n\n[^1]: Investing.com — rally";
        let html = md_blocks(md, false);
        assert!(
            html.contains("<sup class=\"news-fn\"><a href=\"#fn-1\">[1]</a></sup>"),
            "{html}"
        );
        assert!(
            html.contains("<ol class=\"news-fns\"><li id=\"fn-1\">Investing.com — rally</li></ol>"),
            "{html}"
        );
    }

    #[test]
    fn autolink() {
        let html = md_inline("see https://example.com/a-b. done");
        assert!(
            html.contains(
                "<a href=\"https://example.com/a-b\" target=\"_blank\" rel=\"noopener\">https://example.com/a-b</a>"
            ),
            "{html}"
        );
    }

    #[test]
    fn autolink_at_end() {
        // a url with no trailing whitespace used to slice out of bounds
        let html = md_inline("src https://example.com/x");
        assert!(
            html.contains("<a href=\"https://example.com/x\" target=\"_blank\" rel=\"noopener\">https://example.com/x</a>"),
            "{html}"
        );
    }
}