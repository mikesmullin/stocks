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
    /// url → byline ("Benzinga · 10h"), captured when the rail renders so
    /// the article head can carry it under the headline.
    static BYLINES: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// The lazy first-headline default fires at most once per page.
    static AUTO_OPENED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The filing URL currently embedded in the article pane ("" = none);
    /// headline and filing rows highlight against it.
    static FILING_URL: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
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
    rustex1_kit::api::get(&format!("/api/news?symbol={sym}"), None, move |v| {
        if WANTED_SYM.with(|w| *w.borrow() != owned) {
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
        maybe_filings_on_selection();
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
    let Some(rows) = js::query_all(".news-row[data-url]") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        let url = js::call(&row, "getAttribute", &[JsValue::from_str("data-url")])
            .as_string()
            .unwrap_or_default();
        let cnt = counts.get(&url).copied().unwrap_or(0);
        let Some(t) = js::query_within(&row, ".news-t") else {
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

/// Fetch and render the article for `url`.
pub fn load(url: &str, title: &str) {
    if url.is_empty() {
        return;
    }
    WANTED.with(|w| *w.borrow_mut() = url.to_string());
    // an article takes the pane back from any open filing
    FILING_URL.with(|f| *f.borrow_mut() = String::new());
    mark_filings_active();
    // a new article resets the follow-up thread; the cached turns for this
    // url (if any) are re-rendered below
    if let Some(log) = js::query("[data-ask-log]") {
        js::set(&log, "innerHTML", &JsValue::from_str(""));
    }
    set_note(
        "<i class=\"ph ph-circle-notch ph-spin\"></i><i class=\"ph ph-robot\"></i>fetching article…",
    );
    mark_active();

    let enc = |s: &str| {
        js::describe(&js::call_global(
            "encodeURIComponent",
            &[JsValue::from_str(s)],
        ))
    };
    // re-render the cached follow-up thread for this article, if any — a
    // refresh lands back on the same conversation
    let owned_url = url.to_string();
    rustex1_kit::api::get(&format!("/api/asklog?url={}", enc(url)), None, move |v| {
        if WANTED.with(|w| *w.borrow() != owned_url) {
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
            html.push_str(&format!("<div class=\"ask-q\">{}</div>{when}", esc(&q)));
            html.push_str(&format!("<div class=\"ask-a\">{}</div>", md_paragraphs(&a)));
        }
        js::set(&log, "innerHTML", &JsValue::from_str(&html));
    });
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
        // the Source button points at the original publisher url; the feed
        // carries none for some items, and then there is no button
        set_html(&format!(
            "{head}{sum}{takes}{}{}",
            render(&text),
            source_link(&crate::store::news_origin())
        ));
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
    js::set(&payload, "article_url", &JsValue::from_str(&crate::store::news_url()));
    rustex1_kit::api::post_json("/api/ask", &payload, move |v| {
        remove_pending();
        let answer = js::get_str(&v, "answer");
        if !answer.is_empty() {
            append_turn("a", &answer, 0);
            // the rail's indicator for this article gains a question
            let url = crate::store::news_url();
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
            format!("<div class=\"ask-q\">{}</div>{when}", esc(text))
        }
        "a" => format!("<div class=\"ask-a\">{}</div>", md_paragraphs(text)),
        "pending" => "<div class=\"ask-pending\"><i class=\"ph ph-circle-notch ph-spin\"></i>researching…</div>".to_string(),
        _ => format!("<div class=\"ask-err\">{}</div>", esc(text)),
    };
    let _ = js::call(
        &log,
        "insertAdjacentHTML",
        &[JsValue::from_str("beforeend"), JsValue::from_str(&html)],
    );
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

/// The article text as paragraphs: blank lines separate paragraphs; newlines
/// inside a paragraph become spaces so the 650px measure word-wraps them.
/// Everything is escaped — the model's output is text, never markup.
fn render(text: &str) -> String {
    let mut out = String::new();
    for para in text.split("\n\n") {
        let words: Vec<&str> = para
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() {
            continue;
        }
        let body = words
            .iter()
            .map(|w| esc(w))
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!("<p>{body}</p>"));
    }
    if out.is_empty() {
        out.push_str("<p class=\"muted\">(the article came back empty)</p>");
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
fn md_paragraphs(md: &str) -> String {
    let is_item = |l: &str| l.starts_with("- ") || l.starts_with("* ");
    let mut out = String::new();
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
            if is_item(lines[i]) {
                if !para_lines.is_empty() {
                    out.push_str(&format!("<p>{}</p>", join_inline(&para_lines)));
                    para_lines.clear();
                }
                let mut items = String::new();
                while i < lines.len() && is_item(lines[i]) {
                    items.push_str(&format!("<li>{}</li>", md_inline(&lines[i][2..])));
                    i += 1;
                }
                out.push_str(&format!("<ul>{items}</ul>"));
            } else {
                para_lines.push(lines[i]);
                i += 1;
            }
        }
        if !para_lines.is_empty() {
            out.push_str(&format!("<p>{}</p>", join_inline(&para_lines)));
        }
    }
    out
}

fn join_inline(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|l| md_inline(l))
        .collect::<Vec<_>>()
        .join("<br>")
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
        let link = rest.find('[');
        let Some((i, kind)) = [
            code.map(|i| (i, 0u8)),
            bold.map(|i| (i, 1)),
            italic.map(|i| (i, 2)),
            link.map(|i| (i, 3)),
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
        _ => {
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
    });
}

/// Embed a filing document in the article pane: the pane is the same one
/// the article text lives in, so an iframe replaces it wholesale and the
/// next headline click replaces the iframe back.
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

/// Selection changed: re-fill the rail only while the newsroom is visible
/// (the visibility hook covers the rest).
fn maybe_filings_on_selection() {
    if mjs::router_uri() == "/news" {
        maybe_filings();
    }
}