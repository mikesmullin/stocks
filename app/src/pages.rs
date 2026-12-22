//! Routes.
//!
//! `/` is the watchlist: candlestick chart on the left, quote sidebar on
//! the right. Clicking a quote row re-points the chart at that symbol.
//! `/storybook` demonstrates `quoteRow` in isolation (with a tiny paint
//! harness, since its fast values normally come from the SSE loop, not from
//! props).

use rustex1_kit::{js, lit, m, mjs, Node};
use rustex1_kit::mjs::Def;
use wasm_bindgen::prelude::*;

use crate::perf_badge;
use crate::store;

thread_local! {
    /// Per-demo-row tick-flash state, so the storybook buttons show the
    /// same price flash the live board does.
    static DEMO_FLASH: std::cell::RefCell<std::collections::HashMap<String, crate::flash::PriceFlash>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub fn register() {
    // m-js's router stamps the matched route's title onto document.title on
    // every navigation (start, set, popstate), so the <title> in index.html
    // is only the first paint. Pin the tab title through the framework's own
    // hook — a one-shot DOM write would be overwritten by the next nav.
    js::call(
        &mjs::router(),
        "setTitleFormat",
        &[js::fn1(|_: JsValue| JsValue::from_str("stock"))],
    );

    // "/" and "/news" share one template — the panels hide, they don't
    // unmount — and the make runs on every navigation to them, so it also
    // schedules the rehydrate that covers route switches which DO remount
    // (storybook replaces the whole shell and takes the painted content
    // with it)
    mjs::router_register("/", "stock · watchlist", |_| {
        let tree = home();
        schedule_rehydrate();
        tree
    });
    mjs::router_register("/news", "stock · newsroom", |_| {
        let tree = home();
        schedule_rehydrate();
        tree
    });
    mjs::router_register("/storybook", "stock · storybook", |_| storybook());
}

/// Re-run the direct-DOM writers after a route make, but only for
/// containers that came back empty: m-js diffing the same template in
/// place keeps painted content (chart svg, info, newsroom) and the
/// no-op check leaves it alone; a foreign tree's remount empties them
/// and they get refilled.
fn schedule_rehydrate() {
    let _ = js::call_global(
        "setTimeout",
        &[js::fn0(|| {
            rehydrate();
            JsValue::UNDEFINED
        })],
    );
}

fn rehydrate() {
    let sel = store::selected();
    if let Some(el) = js::query("[data-chart]") {
        if js::query_within(&el, "svg").is_none() {
            crate::chart::load(&sel);
        }
    }
    if let Some(el) = js::query("[data-info]") {
        if js::get_str(&el, "innerHTML").is_empty() {
            crate::info::load(&sel);
        }
    }
    if let Some(el) = js::query("[data-news-side]") {
        if js::get_str(&el, "innerHTML").is_empty() {
            crate::newsroom::load_headlines(&sel);
        }
    }
    if let Some(el) = js::query("[data-filings]") {
        if js::get_str(&el, "innerHTML").is_empty() {
            crate::newsroom::load_filings(&sel);
        }
    }
    // an article left open in the store is refetched (server-cached a day)
    // when its pane came back empty
    let url = store::news_url();
    if !url.is_empty() {
        if let Some(el) = js::query("[data-news]") {
            if js::get_str(&el, "innerHTML").is_empty() {
                let st = mjs::store_ref("watchlist");
                crate::newsroom::load(&url, &js::get_str(&st, "newsTitle"));
            }
        }
    }
}

fn route_methods(d: &mut Def) {
    d.method("go", |_this, args| {
        mjs::router_link(&js::arg(&args, 0));
        // the router pushes a path-only URL — re-mirror the selection
        crate::store::persist(&crate::store::selected());
        JsValue::UNDEFINED
    });
    // which card the content area shows follows the route, so every tab
    // has a permalink (/ and /news) the m-js router pushes and pops
    d.method("isNews", |_this, _args| {
        JsValue::from_bool(mjs::router_uri() == "/news")
    });
    d.method("isActive", |_this, args| {
        JsValue::from_bool(mjs::router_uri() == js::arg_str(&args, 0))
    });
    d.method("refreshHeadlines", |_this, _args| {
        crate::newsroom::refresh_headlines();
        JsValue::UNDEFINED
    });
    // candlestick period choice: persist + repaint the tag/buttons + reload
    d.method("setPeriod", |_this, args| {
        let key = js::arg_str(&args, 0);
        crate::chart::set_period(&key);
        JsValue::UNDEFINED
    });
    d.method("refreshChart", |_this, _args| {
        crate::chart::refresh();
        JsValue::UNDEFINED
    });
    d.method("toggleVRVP", |_this, _args| {
        crate::chart::vrvp::toggle();
        JsValue::UNDEFINED
    });
    // line tool: toggle click-to-draw on the chart
    d.method("toggleLineTool", |_this, _args| {
        crate::chart::toggle_line_tool();
        JsValue::UNDEFINED
    });
}

fn topbar() -> Node {
    let href_home = mjs::router_href("/");
    let href_news = mjs::router_href("/news");
    m("header").class("topbar").kids(vec![
        m("div").class("brand").kids(vec![
            // the brand icon doubles as the connection status light:
            // tone class + status tooltip, replacing the old badge
            m("i")
                .bind("class", "'ph ph-chart-line ' + $store.watchlist.statusTone")
                .bind("title", "$store.watchlist.status"),
            m("b").child(lit("stock")),
        ]),
        m("nav").class("nav").kids(vec![
            // view tabs: each is a permalink the m-js router pushes and
            // pops — the content area follows the route, not a store flag
            m("a")
                .attr("href", &href_home)
                .bind("class", "isActive('/') ? 'on' : ''")
                .on("click", "go($event)")
                .kids(vec![Node::icon("house"), m("span").child(lit("charts"))]),
            m("a")
                .attr("href", &href_news)
                .bind("class", "isActive('/news') ? 'on' : ''")
                .on("click", "go($event)")
                .kids(vec![Node::icon("newspaper"), m("span").child(lit("news"))]),
            // no storybook tab: the demo route is reached by typing the
            // URL, not by a topbar link
        ]),
        // m-js draw-call readout, pinned right (kit's .topbar-right)
        m("span").class("topbar-right").kids(vec![perf_badge::badge()]),
    ])
}

fn home() -> JsValue {
    let mut d = Def::new().named("route /");
    d.tree(m("div").class("shell").kids(vec![
        topbar(),
        m("main").class("layout").kids(vec![chart_card(), news_card(), side()]),
    ]));
    route_methods(&mut d);
    d.finish()
}

/// The candlestick panel: title carries the charted symbol (`data-chart-title`),
/// body is the SVG container (`data-chart`) — both written directly by
/// `chart.rs`, never by m-js. The panel stays in the DOM while the newsroom
/// is up (only `hide`d), so the painted SVG survives the visit.
fn chart_card() -> Node {
    let active = crate::chart::period_key();
    m("section")
        .bind("class", "'card chart-card' + (isNews() ? ' hide' : '')")
        .kids(vec![
            m("div").class("card-title").kids(vec![
                m("img").class("title-logo").attr("alt", "").attr("hidden", ""),
                m("b").attr("data-chart-title", ""),
                // compound period list: each button is a (range, interval)
                // pair; the active one mirrors the persisted choice
                // (setPeriod repaints it without a remount)
                m("span").class("period-btns").kids(
                    crate::chart::PERIODS
                        .iter()
                        .map(|p| {
                            let cls = if p.key == active { "period-btn on" } else { "period-btn" };
                            m("button")
                                .class(cls)
                                .attr("type", "button")
                                .attr("data-period", p.key)
                                .attr("title", &crate::chart::period_desc(p))
                                .child(lit(p.key))
                                .on("click", &format!("setPeriod('{}')", p.key))
                        })
                        .collect(),
                ),
                m("button")
                    .class("vrvp-btn")
                    .attr("type", "button")
                    .attr("aria-pressed", if crate::chart::vrvp::enabled() { "true" } else { "false" })
                    .attr("title", "Visible Range Volume Profile · Estimated volume by price from visible candles. Amber marks the point of control (POC), the busiest price band.")
                    .child(lit("VRVP"))
                    .on("click", "toggleVRVP()"),
                // line tool: toggles click-to-draw on the chart
                m("button")
                    .class(if crate::chart::line_tool_on() {
                        "line-tool-btn on"
                    } else {
                        "line-tool-btn"
                    })
                    .attr("type", "button")
                    .attr("title", "line tool")
                    .kids(vec![m("i").class("ph ph-line-segment")])
                    .on("click", "toggleLineTool()"),
                m("button")
                    .class("chart-refresh")
                    .attr("type", "button")
                    .attr("title", "refresh candles")
                    .attr("aria-label", "refresh candles")
                    .kids(vec![Node::icon("arrows-clockwise")])
                    .on("click", "refreshChart()"),
            ]),
            m("div").class("chart").attr("data-chart", "").child(lit("")),
        ])
}

/// The newsroom panel: the headline rides in the title bar (m-js owns it —
/// it comes from the store, not the DOM), the article body is an empty
/// container `newsroom.rs` fills with one innerHTML write. Hidden while the
/// view is "chart".
fn news_card() -> Node {
    m("section")
        .bind("class", "'card news-card' + (isNews() ? '' : ' hide')")
        .kids(vec![
            m("div").class("card-title").kids(vec![
                Node::icon("newspaper"),
                m("b").child(lit("Newsroom")),
            ]),
            m("div").class("news-main").kids(vec![
                m("div").class("news-left").kids(vec![
                    // one scroll container: the article and the follow-up
                    // conversation share a single scrollbar
                    m("div").class("news-scroll").kids(vec![
                        m("div").class("news-body").attr("data-news", "").child(lit("")),
                        m("div").class("ask-log").attr("data-ask-log", "").child(lit("")),
                    ]),
                    // the input stays pinned under the scroll area
                    m("div").class("ask-area").kids(vec![
                        m("input")
                            .attr("type", "text")
                            .class("ask-input")
                            .attr("data-ask-input", "")
                            .attr("placeholder", "Ask a follow-up question")
                            .attr("autocomplete", "off")
                            .attr("spellcheck", "false"),
                    ]),
                ]),
            ]),
        ])
}

/// Right sidebar: the quote list with its add-ticker control
/// tucked inside the card, under the heading.
/// One sortable column head: label plus the sort-state caret. Clicking
/// cycles the column asc → desc → unsorted; clicking another column
/// resets this one and takes asc.
fn head_cell(label: &str, col: &str, cls: &str) -> Node {
    let icon = format!(
        "$store.watchlist.sortCol=='{col}' \
         ? ('q-sort on ' + ($store.watchlist.sortDir=='asc' ? 'ph ph-caret-up' : 'ph ph-caret-down')) \
         : 'q-sort'"
    );
    let mut s = m("span")
        .kids(vec![lit(label), m("i").bind("class", &icon)])
        .on("click", &format!("$store.watchlist.sort('{col}')"))
        .attr("title", &format!("sort by {label}"));
    if !cls.is_empty() {
        s = s.class(cls);
    }
    s
}

fn side() -> Node {
    m("aside").class("side").kids(vec![
        m("section").class("card side-card").kids(vec![
            m("div").class("pane-top").kids(vec![
                m("div").class("card-title").kids(vec![
                    // sun in the regular session — the feed labels it
                    // "market" — moon before or after it
                    m("i").bind(
                        "class",
                        "$store.watchlist.session === '' || $store.watchlist.session === 'market' || $store.watchlist.session === 'regular' ? 'ph ph-sun' : 'ph ph-moon'",
                    ),
                    m("span").child(lit("quotes")),
                    m("span").class("grow"),
                    m("button")
                        .attr("type", "button")
                        .class("btn primary q-add")
                        .attr("title", "add ticker")
                        .on("click", "$store.watchlist.toggle()")
                        .kids(vec![Node::icon("plus")]),
                ]),
                addbar(),
                // the column head lives inside the scroll region as a sticky row
                // so it shares the rows' content box (and the scrollbar gutter)
                m("div").class("qrows").attr("data-feed", "").kids(vec![
                    m("div").class("qhead").kids(vec![
                        m("span").attr("aria-hidden", "true"),
                        head_cell("symbol", "sym", ""),
                        head_cell("last", "price", "r"),
                        head_cell("chg", "chg", "r"),
                        head_cell("chg%", "chgpct", "r"),
                    ]),
                    m("div")
                        .for_each("t in $store.watchlist.tickers")
                        .key("t.sym")
                        .child(Node::host_bound("quoteRow", &[("sym", "t.sym")])),
                ]),
                m("div")
                    .class("empty")
                    .iff("$store.watchlist.tickers.length === 0")
                    .kids(vec![
                        m("p").child(lit("no tickers yet")),
                        m("p")
                            .class("muted tiny")
                            .child(lit("hit + to add one — e.g. AAPL, MSFT, SPCX")),
                    ]),
                m("p")
                    .class("feederr")
                    .attr("data-feederr", "")
                    .attr("hidden", "")
                    .child(lit("")),
            ]),
            // the grabber on the dividing line drags the split vertically
            m("div")
                .class("splitter")
                .attr("title", "drag to resize")
                .on("pointerdown", "$store.watchlist.splitStart($event)"),
            // lower pane: metadata about the selected symbol
            m("div").class("pane-bottom").kids(vec![
                m("div").class("pane-content").kids(vec![
                    m("div").class("news-side").kids(vec![
                        m("div").class("news-side-head headlines-head").kids(vec![
                            m("span").child(lit("headlines")),
                            m("button").class("headlines-refresh")
                                .attr("type", "button")
                                .attr("title", "refresh headlines")
                                .attr("aria-label", "refresh headlines")
                                .on("click", "refreshHeadlines()")
                                .kids(vec![Node::icon("arrows-clockwise")]),
                        ]),
                        m("div").attr("data-news-side", "").child(lit("")),
                        m("details").class("filings").kids(vec![
                            m("summary").class("news-side-head filings-head").child(lit("filings")),
                            m("div").class("filings-list").attr("data-filings", "").child(lit("")),
                        ]),
                    ]),
                    m("div").class("card-title").kids(vec![
                        Node::icon("info"),
                        m("span").child(lit("info")),
                    ]),
                    m("div").class("info").attr("data-info", "").child(lit("")),
                ]),
            ]),
        ]),
    ])
}

fn addbar() -> Node {
    m("div")
        .class("addbar")
        .iff("$store.watchlist.editing")
        .kids(vec![
            m("input")
                    .attr("type", "text")
                    .class("addinput")
                    .attr("placeholder", "ticker — AAPL, BRK.B, ^GSPC …")
                    .attr("autocomplete", "off")
                    .attr("spellcheck", "false")
                    // the input lives under x-if: focus it the moment it
                    // inserts, so the button click lands straight in the box
                    .attr("x-init", "$el.focus()")
                    .model("$store.watchlist.draft")
                    .on("keydown.enter", "$store.watchlist.add()")
                    .on("keydown.escape", "$store.watchlist.cancel()"),
                // live uniqueness hint while typing: the add button's
                // reject-toast stays the enforcement, this just shows it
                // before the submit
                m("span")
                    .class("addwarn")
                    .bind(
                        "class",
                        "'addwarn' + ($store.watchlist.tickers.some(t => t.sym === $store.watchlist.draft.trim().toUpperCase()) ? ' on' : '')",
                    )
                    .child(lit("already on the list")),
                m("button")
                    .attr("type", "button")
                    .class("btn")
                    .on("click", "$store.watchlist.add()")
                    .kids(vec![Node::icon("check"), m("span").child(lit("add"))]),
                m("button")
                    .attr("type", "button")
                    .class("btn ghost")
                    .on("click", "$store.watchlist.cancel()")
                .kids(vec![Node::icon("x"), m("span").child(lit("cancel"))]),
        ])
}

fn storybook() -> JsValue {
    let mut d = Def::new().named("route /storybook");
    d.tree(m("div").class("shell").kids(vec![
        topbar(),
        m("main").class("page").kids(vec![
            m("section").class("card").kids(vec![
                m("div").class("card-title").kids(vec![
                    Node::icon("squares-four"),
                    m("span").child(lit("quoteRow")),
                ]),
                m("p")
                    .class("muted tiny story-note")
                    .child(lit(
                        "structure comes from m-js ($store.watchlist.tickers); the price cell is an empty node the SSE loop fills character-by-character with the tick flash — m-js never redraws it at 1 Hz. the buttons below emulate one feed tick by hand.",
                    )),
                m("div").class("qrows demo").attr("data-demo", "").kids(vec![
                    // host_bound values are JS expressions — literals need quotes
                    Node::host_bound("quoteRow", &[("sym", "'AAPL'"), ("removable", "false")]),
                    Node::host_bound("quoteRow", &[("sym", "'TSLA'"), ("removable", "false")]),
                ]),
                m("div").class("row").kids(vec![
                    m("button")
                        .attr("type", "button")
                        .class("btn")
                        .on("click", "demo('up')")
                        .child(lit("paint up")),
                    m("button")
                        .attr("type", "button")
                        .class("btn")
                        .on("click", "demo('down')")
                        .child(lit("paint down")),
                    m("button")
                        .attr("type", "button")
                        .class("btn ghost")
                        .on("click", "demo('clear')")
                        .child(lit("clear")),
                ]),
            ]),
        ]),
    ]));
    route_methods(&mut d);
    d.method("demo", |_this, args| {
        let mode = js::arg_str(&args, 0);
        demo_paint(&mode);
        JsValue::UNDEFINED
    });
    d.finish()
}

/// The storybook's stand-in for one SSE tick: the same direct writes the
/// feed performs, on the demo rows.
fn demo_paint(mode: &str) {
    let Some(rows) = js::query_all("[data-demo] [data-q]") else {
        return;
    };
    let n = js::get_num(&rows, "length") as usize;
    for i in 0..n {
        let row = js::get(&rows, &i.to_string());
        match mode {
            "up" => {
                js::set_attr(&row, "data-dir", "up");
                js::set_attr(&row, "data-state", "ok");
                flash_price(&row, "341.20", 341.20);
                write_name(&row, "Apple Inc.");
                write_chg(&row, "+1.05", "+0.31%");
            }
            "down" => {
                js::set_attr(&row, "data-dir", "down");
                js::set_attr(&row, "data-state", "ok");
                flash_price(&row, "339.10", 339.10);
                write_name(&row, "Demo Industries");
                write_chg(&row, "-2.10", "-0.61%");
            }
            _ => {
                js::set_attr(&row, "data-dir", "flat");
                js::set_attr(&row, "data-state", "ok");
                flash_price(&row, "—", 0.0);
                write_name(&row, "—");
                write_chg(&row, "—", "—");
            }
        }
    }
}

fn flash_price(row: &JsValue, text: &str, price: f64) {
    let sym = js::call(row, "getAttribute", &[JsValue::from_str("data-q")])
        .as_string()
        .unwrap_or_default();
    let Some(el) = js::query_within(row, ".q-price") else {
        return;
    };
    DEMO_FLASH.with(|f| {
        let mut f = f.borrow_mut();
        f.entry(sym).or_default().paint(&el, text, price);
    });
}

fn write_name(row: &JsValue, name: &str) {
    if let Some(el) = js::query_within(row, ".q-sym") {
        js::set_attr(&el, "title", name);
    }
}

fn write_chg(row: &JsValue, chg: &str, pct: &str) {
    if let Some(el) = js::query_within(row, ".q-chg") {
        js::set_text(&el, chg);
    }
    if let Some(el) = js::query_within(row, ".q-chgpct") {
        js::set_text(&el, pct);
    }
}