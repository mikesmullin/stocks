//! The candlestick chart: fetch `/api/candles?symbol=…` and paint an SVG
//! straight into the chart panel.
//!
//! Same contract as the quote feed — m-js owns structure, direct DOM owns
//! content: the chart container is an empty `<div>` in the route template
//! and everything inside it (the `<svg>`, gridlines, labels) is written as
//! one `innerHTML` per symbol change. The chart never redraws at 1 Hz; it
//! only repaints when the selected ticker changes.

use rustex1_kit::{js, session};
use wasm_bindgen::JsCast;

use crate::fmt;

/// One candlestick period button: the label on the button and the
/// (range, interval) pair sent to the server.
pub struct Period {
    pub key: &'static str,
    pub range: &'static str,
    pub interval: &'static str,
}

/// The period buttons, in display order. The default chart (3M · 1H) is
/// the 3M button — the selection when nothing is persisted.
pub const PERIODS: &[Period] = &[
    Period { key: "1D",  range: "1d",  interval: "1m" },
    Period { key: "5D",  range: "5d",  interval: "5m" },
    Period { key: "1M",  range: "1mo", interval: "30m" },
    Period { key: "3M",  range: "3mo", interval: "1h" },
    Period { key: "6M",  range: "6mo", interval: "2h" },
    Period { key: "YTD", range: "ytd", interval: "1d" },
    Period { key: "1Y",  range: "1y",  interval: "1d" },
    Period { key: "5Y",  range: "5y",  interval: "1w" },
    Period { key: "All", range: "all", interval: "1M" },
];

const PERIOD_LS_KEY: &str = "stock.chartPeriod";
/// The default selection when nothing is persisted: the 3M button.
const DEFAULT_PERIOD: &str = "3M";

/// The persisted period key (the default 3M when nothing is persisted).
pub fn period_key() -> String {
    crate::store::ls_get_key(PERIOD_LS_KEY)
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| DEFAULT_PERIOD.to_string())
}

/// (range, interval) for the current selection.
pub fn current_period() -> (String, String) {
    let key = period_key();
    match PERIODS.iter().find(|p| p.key == key) {
        Some(p) => (p.range.to_string(), p.interval.to_string()),
        None => ("3mo".to_string(), "1h".to_string()),
    }
}

/// Persist a period choice, repaint the active button, and reload
/// the chart for the selected symbol at the new period.
pub fn set_period(key: &str) {
    crate::store::ls_set_key(PERIOD_LS_KEY, key);
    if let Some(rows) = js::query_all(".period-btn") {
        let n = js::get_num(&rows, "length") as usize;
        for i in 0..n {
            let btn = js::get(&rows, &i.to_string());
            let k = js::call(&btn, "getAttribute", &[JsValue::from_str("data-period")])
                .as_string()
                .unwrap_or_default();
            let cls = if k == key { "period-btn on" } else { "period-btn" };
            js::set_attr(&btn, "class", cls);
        }
    }
    load(&crate::store::selected());
}

#[derive(Clone)]
struct Candle {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
}

/// The charted candles plus the y scale they were drawn against — the
/// crosshair handlers need both to map pointer coords back to data. The
/// symbol it belongs to lets the live-tick folding check it, so a tick
/// can't fold into a stale chart's candles while a fetch for another
/// symbol is in flight.
#[derive(Clone)]
struct Plot {
    sym: String,
    cs: Vec<Candle>,
    lo: f64,
    hi: f64,
}

/// Cached handles for the crosshair nodes of the svg on screen.
#[derive(Clone)]
struct Cross {
    group: JsValue,
    h: JsValue,
    v: JsValue,
    ybg: JsValue,
    ylab: JsValue,
    xbg: JsValue,
    xlab: JsValue,
    ohlc: JsValue,
}

thread_local! {
    static PLOT: std::cell::RefCell<Option<Plot>> = std::cell::RefCell::new(None);
    static CROSS: std::cell::RefCell<Option<Cross>> = std::cell::RefCell::new(None);
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// viewBox geometry
const W: f64 = 1000.0;
thread_local! {
    /// Current viewBox height, derived from the chart panel's aspect at
    /// paint time so the svg fills the panel instead of letterboxing;
    /// 440 until the first paint.
    static CHART_H: std::cell::Cell<f64> = const { std::cell::Cell::new(440.0) };
    /// The panel-size observer, kept alive for the boot's life
    static PANEL_OBS: std::cell::RefCell<Vec<JsValue>> =
        std::cell::RefCell::new(Vec::new());
    static PANEL_WATCHED: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

fn chart_h() -> f64 {
    CHART_H.with(|c| c.get())
}

/// The panel's height in viewBox units: the width stays 1000, so the
/// height follows the panel's aspect and the drawing fills the box with
/// no empty bands at any window shape. Degenerate panels are guarded by
/// the zero check below; the refit keeps the aspect in sync on resize.
fn panel_h() -> f64 {
    let Some(el) = js::query("[data-chart]") else {
        return chart_h();
    };
    let w = js::get_num(&el, "clientWidth");
    let h = js::get_num(&el, "clientHeight");
    if w <= 0.0 || h <= 0.0 {
        return chart_h();
    }
    W * h / w
}
const ML: f64 = 10.0; // left margin
const MR: f64 = 64.0; // right margin — price labels live here
const MT: f64 = 12.0;
const MB: f64 = 30.0; // bottom margin — date labels
/// Share of the plot the price scale owns; the band below it is volume.
const VOL_FRAC: f64 = 0.78;

thread_local! {
    /// The symbol the last `load()` asked for; a response for an older
    /// symbol is dropped so a fast ticker switch can't paint the wrong chart.
    static WANTED: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    /// Company names seen on the quote feed, so a symbol we've watched
    /// before can title the chart with its full name immediately.
    static NAMES: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Last live price applied to the chart's marker — a repeated price
    /// skips the DOM writes (NaN = fresh chart, force the first apply).
    static TICKED: std::cell::Cell<f64> = std::cell::Cell::new(f64::NAN);
}

/// Record a company name from the quote feed; if it belongs to the charted
/// symbol, refresh the chart title (full name over ticker).
pub fn remember_name(sym: &str, name: &str) {
    NAMES.with(|n| {
        n.borrow_mut().insert(sym.to_string(), name.to_string());
    });
    if WANTED.with(|w| *w.borrow() == sym) {
        set_title(name);
    }
}

fn name_of(sym: &str) -> Option<String> {
    NAMES.with(|n| n.borrow().get(sym).cloned())
}

/// Fetch and paint the chart for `sym`. Empty sym clears the panel.
pub fn load(sym: &str) {
    // a symbol swap wipes the chart's DOM — the range tool's nodes go
    // with it, so its state is dropped here too
    reset_range();
    if sym.is_empty() {
        WANTED.with(|w| w.borrow_mut().clear());
        set_title("—");
        set_html("<p class=\"muted chart-note\">add a ticker to draw its candles</p>");
        return;
    }
    WANTED.with(|w| *w.borrow_mut() = sym.to_string());
    TICKED.with(|t| t.set(f64::NAN));
    set_title(&name_of(sym).unwrap_or_else(|| sym.to_string()));
    crate::logo::ensure_title(sym);
    set_html("<p class=\"muted chart-note\">loading candles…</p>");

    let (p_range, p_interval) = current_period();
    let path = format!("/api/candles?symbol={sym}&range={p_range}&interval={p_interval}");
    let owned = sym.to_string();
    rustex1_kit::api::get(&path, None, move |v| {
        let sym = owned.as_str();
        // a newer load() may have superseded this response
        if WANTED.with(|w| *w.borrow() != sym) {
            return;
        }
        let err = js::get_str(&v, "error");
        let candles = js::get(&v, "candles");
        let Some(list) = candles.dyn_ref::<js_sys::Array>() else {
            fail(&err);
            return;
        };
        if list.length() == 0 {
            fail(&err);
            return;
        }
        let mut cs = Vec::with_capacity(list.length() as usize);
        for i in 0..list.length() {
            let c = list.get(i);
            cs.push(Candle {
                t: js::get_num(&c, "t") as i64,
                o: js::get_num(&c, "o"),
                h: js::get_num(&c, "h"),
                l: js::get_num(&c, "l"),
                c: js::get_num(&c, "c"),
                v: js::get_num(&c, "v"),
            });
        }
        let demo = js::flag(&v, "demo", false);
        let svg = build_svg(&cs);
        let html = if demo {
            format!("<p class=\"feederr warn\">{err}</p>{svg}")
        } else {
            svg
        };
        set_html(&html);
        let (lo, hi) = range(&cs);
        PLOT.with(|p| {
            *p.borrow_mut() = Some(Plot {
                sym: sym.to_string(),
                cs: cs.clone(),
                lo,
                hi,
            })
        });
        bind_crosshair();
        // fold the latest known quote into the last candle right away —
        // the next SSE tick would do it within a second, but the chart
        // should not paint a stale last candle in the meantime
        if let Some(price) = crate::sse::latest_price(sym) {
            tick_last(sym, price);
        }
        // which source served this chart (tradingview / cache / demo)
        if let Some(el) = js::query("[data-chart-source]") {
            js::set_text(&el, &js::get_str(&v, "source"));
        }
        if !err.is_empty() {
            session::toast(&format!("candles: {err}"), if demo { "warn" } else { "err" });
        }
    });
}

fn fail(err: &str) {
    let msg = if err.is_empty() {
        "no candle data for this symbol".to_string()
    } else {
        err.to_string()
    };
    set_html(&format!("<p class=\"feederr\">{msg}</p>"));
}

fn set_title(sym: &str) {
    if let Some(el) = js::query("[data-chart-title]") {
        js::set_text(&el, sym);
    }
}

/// The symbol currently charted — the chart title's logo belongs to it.
pub fn title_sym() -> String {
    WANTED.with(|w| w.borrow().clone())
}

/// Follow the live quote: when a tick arrives for the charted symbol,
/// fold the price into the last candlestick (its close becomes the live
/// price, its wick stretching if the trade moved past the recorded
/// high/low) and repaint just that candle, the last-price line, and the
/// axis chip in place — no full redraw. The y scale stays the chart's
/// candle range; a price that leaves the plotted band draws into the
/// margin, while the chip clamps to the axis edge (its label keeps the
/// exact value). A no-op until the chart's svg exists (loading, error,
/// or another symbol charted), so the caller doesn't need to gate on it.
pub fn tick_last(sym: &str, price: f64) {
    let H = chart_h();
    if WANTED.with(|w| *w.borrow() != sym) {
        return;
    }
    if !price.is_finite() || price <= 0.0 {
        return;
    }
    // the chip is only meaningful once the chart is painted
    let Some(lbl) = js::query(".cc-last-lbl") else {
        return;
    };
    // dedupe: a flat feed shouldn't rewrite the same attributes each tick
    if TICKED.with(|t| t.get()) == price {
        return;
    }
    TICKED.with(|t| t.set(price));

    // fold the tick into the last candle of the charted symbol — close
    // becomes the live price, wick stretches to include it. Only when
    // PLOT belongs to this symbol: during a symbol switch the old chart's
    // candles are still cached until the new response lands.
    let scale = PLOT.with(|p| {
        let mut b = p.borrow_mut();
        let Some(pl) = b.as_mut() else {
            return None;
        };
        if pl.sym != sym || pl.cs.is_empty() {
            return None;
        }
        let last = pl.cs.len() - 1;
        let c = &mut pl.cs[last];
        c.c = price;
        if price > c.h {
            c.h = price;
        }
        if price < c.l {
            c.l = price;
        }
        Some((c.o, c.h, c.l, pl.lo, pl.hi))
    });
    let Some((o, h, l, lo, hi)) = scale.filter(|(_, _, _, lo, hi)| hi > lo) else {
        return;
    };

    let ph = H - MT - MB;
    let y = |p: f64| MT + (hi - p) / (hi - lo) * (ph * VOL_FRAC);

    // the last candle in place: wick line + body rect, the same nodes the
    // draw pass wrote — the class flips if the live close crossed the open
    let cls = if price >= o { "cc-up" } else { "cc-dn" };
    if let Some(wick) = node_last(".cc-w") {
        js::set_attr(&wick, "class", &format!("cc-w {cls}"));
        js::set_attr(&wick, "y1", &num(y(h)));
        js::set_attr(&wick, "y2", &num(y(l)));
    }
    if let Some(body) = node_last(".cc-b") {
        let yo = y(o);
        let yc = y(price);
        js::set_attr(&body, "class", &format!("cc-b {cls}"));
        js::set_attr(&body, "y", &num(yo.min(yc)));
        js::set_attr(&body, "height", &num((yo - yc).abs().max(1.0)));
    }

    // last-price line + axis chip on the same scale, clamped to the price
    // band so the chip rides the axis even when the tick leaves the range
    let yc = y(price).clamp(MT, MT + ph * VOL_FRAC);
    if let Some(line) = js::query(".cc-last") {
        js::set_attr(&line, "y1", &num(yc));
        js::set_attr(&line, "y2", &num(yc));
    }
    if let Some(bg) = js::query(".cc-last-bg") {
        js::set_attr(&bg, "y", &num(yc - 8.0));
    }
    js::set_attr(&lbl, "y", &num(yc + 3.5));
    js::set_text(&lbl, &fmt::price(price));

    // the OHLC readout mirrors the last candle — but only while the
    // crosshair is parked; hovering owns the readout for its own candle.
    // The style *attribute* is the source of truth here — the `.style`
    // property reads back as a CSSStyleDeclaration, not a string.
    if let Some(cross) = CROSS.with(|c| c.borrow().clone()) {
        let style = js::call(&cross.group, "getAttribute", &[JsValue::from_str("style")]);
        if style.as_string().unwrap_or_default().contains("none") {
            if let Some(plot) = PLOT.with(|p| p.borrow().clone()) {
                js::set(
                    &cross.ohlc,
                    "innerHTML",
                    &JsValue::from_str(&ohlc_text(&plot.cs, plot.cs.len() - 1)),
                );
            }
        }
    }
}

/// The last node matching `sel` in the document — the last candle's
/// wick/body; `None` until the chart is painted.
fn node_last(sel: &str) -> Option<JsValue> {
    let list = js::query_all(sel)?;
    let n = js::get_num(&list, "length");
    if n == 0.0 {
        return None;
    }
    Some(js::get(&list, &((n - 1.0) as usize).to_string()))
}

// ── range tool (SHIFT+LMB drag) ────────────────────────────────────────────
//
// SHIFT+LMB on the chart draws a semi-transparent rectangle from the
// click point to the cursor; LMB settles it (it stays until the next
// plain LMB), ESC cancels the in-progress drag. The span marks its
// start/end values on both axes with a blue highlight between them, and
// a tooltip above the rectangle reports the move: the end price, the
// percent change from the anchor price, and the bars/days/volume the x
// range covers. All of it is direct-DOM written, like the crosshair —
// m-js never sees the nodes.

/// Where the measurement rectangle is in its lifecycle.
#[derive(Clone, Copy, PartialEq, Default)]
enum RState {
    #[default]
    Idle,
    /// SHIFT+LMB held — the rectangle follows the cursor
    Drag,
    /// shift+click released without real movement — the rectangle still
    /// follows the cursor until the next plain LMB settles it
    Armed,
    /// settled (a drag released, or an armed rectangle clicked) —
    /// stays until the next plain LMB on the chart
    Set,
}

#[derive(Default)]
struct Range {
    x0: f64,
    y0: f64, // anchor — where SHIFT+LMB went down
    x1: f64,
    y1: f64, // live end — follows the cursor
    state: RState,
}

thread_local! {
    static RANGE: std::cell::RefCell<Range> = std::cell::RefCell::new(Range::default());
    /// The window-level drag listeners, kept alive for the boot's life —
    /// a dropped JsValue would free the closures behind them.
    static RANGE_HANDLERS: std::cell::RefCell<Vec<JsValue>> =
        std::cell::RefCell::new(Vec::new());
    /// Whether this boot wired the window listeners already —
    /// bind_crosshair runs per chart repaint, the window listeners once.
    static RANGE_WIRED: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Increase is blue, decrease red (anchor below the settled point is an
/// increase); the axis highlight is always blue.
const R_BLUE: &str = "#5b9dff";
const R_RED: &str = "#ff6b6b";

/// Drop the measurement: state gone, any nodes still in the DOM hidden.
fn reset_range() {
    RANGE.with(|r| r.borrow_mut().state = RState::Idle);
    for sel in [
        ".cc-range-bands",
        ".cc-range-rect",
        ".cc-range-axlbls",
        ".cc-range-tip",
    ] {
        if let Some(el) = js::query(sel) {
            js::set_attr(&el, "style", "display:none");
        }
    }
}

/// Wire the window-level listeners the drag needs (move / up / ESC) —
/// once per boot. A previous boot may have left its own listeners on
/// window pointing at its now-stale state; detach those first, the same
/// contract as parking the SSE stream on `window.__STOCK_ES__`.
fn wire_range() {
    if RANGE_WIRED.with(|w| w.get()) {
        return;
    }
    RANGE_WIRED.with(|w| w.set(true));

    let mv = js::fn1(|ev: JsValue| {
        range_move(&ev);
        JsValue::UNDEFINED
    });
    let up = js::fn1(|ev: JsValue| {
        range_up(&ev);
        JsValue::UNDEFINED
    });
    let key = js::fn1(|ev: JsValue| {
        range_key(&ev);
        JsValue::UNDEFINED
    });

    let g = js::global();
    for (prop, ty, closure) in [
        ("__STOCK_RANGE_MOVE__", "mousemove", &mv),
        ("__STOCK_RANGE_UP__", "mouseup", &up),
        ("__STOCK_RANGE_KEY__", "keydown", &key),
    ] {
        let old = js::get(&g, prop);
        if !js::is_missing(&old) {
            let _ = js::call(&g, "removeEventListener", &[JsValue::from_str(ty), old]);
        }
        let _ = js::call(&g, "addEventListener", &[JsValue::from_str(ty), closure.clone()]);
        js::set(&g, prop, closure);
    }

    RANGE_HANDLERS.with(|h| {
        let mut h = h.borrow_mut();
        h.push(mv);
        h.push(up);
        h.push(key);
    });
}

/// Window mousemove while drawing — a held drag or an armed click: the
/// rectangle tracks the cursor, clamped to the plot area, so dragging
/// past the svg edge doesn't lose the measurement.
fn range_move(ev: &JsValue) {
    let active = RANGE.with(|r| matches!(r.borrow().state, RState::Drag | RState::Armed));
    if !active {
        return;
    }
    let Some((x, y)) = view_xy(ev) else {
        return;
    };
    RANGE.with(|r| {
        let mut r = r.borrow_mut();
        r.x1 = x;
        r.y1 = y;
    });
    draw_range();
}

/// Window mouseup while drawing: a real drag settles the rectangle on
/// release; a press-and-release that barely moved was a click, so the
/// rectangle stays armed and keeps following the cursor until the next
/// plain LMB settles it.
fn range_up(ev: &JsValue) {
    if js::get_num(ev, "button") != 0.0 {
        return;
    }
    let changed = RANGE.with(|r| {
        let mut r = r.borrow_mut();
        if r.state != RState::Drag {
            return false;
        }
        // view units ≈ pixels here; under ~3px of travel it's a click,
        // not a drag
        if (r.x1 - r.x0).abs() + (r.y1 - r.y0).abs() > 3.0 {
            r.state = RState::Set;
        } else {
            r.state = RState::Armed;
        }
        true
    });
    if changed {
        draw_range();
    }
}

/// Window keydown: ESC cancels an in-progress measurement — a held drag
/// or an armed rectangle.
fn range_key(ev: &JsValue) {
    if js::get_str(ev, "key") == "Escape"
        && RANGE.with(|r| matches!(r.borrow().state, RState::Drag | RState::Armed))
    {
        reset_range();
    }
}

/// Client coords → viewBox coords, clamped to the plot area.
fn view_xy(ev: &JsValue) -> Option<(f64, f64)> {
    let H = chart_h();
    let svg = js::query("[data-chart] svg")?;
    let rect = js::call(&svg, "getBoundingClientRect", &[]);
    let rw = js::get_num(&rect, "width");
    let rh = js::get_num(&rect, "height");
    if rw <= 0.0 || rh <= 0.0 {
        return None;
    }
    // the same meet-scaled mapping the crosshair uses
    let scale = (rw / W).min(rh / H);
    let ox = (rw - W * scale) / 2.0;
    let oy = (rh - H * scale) / 2.0;
    let x = (js::get_num(ev, "clientX") - js::get_num(&rect, "left") - ox) / scale;
    let y = (js::get_num(ev, "clientY") - js::get_num(&rect, "top") - oy) / scale;
    Some((x.clamp(ML, W - MR), y.clamp(MT, H - MB)))
}

/// SVG mousedown: SHIFT+LMB starts a measurement at the click point; a
/// plain LMB settles an armed rectangle, and otherwise clears whatever
/// is on the chart — a settled rectangle, or a drag orphaned by a lost
/// mouseup.
fn on_down(ev: &JsValue) {
    if js::get_num(ev, "button") != 0.0 {
        return;
    }
    if !js::get_bool(ev, "shiftKey") {
        let settled = RANGE.with(|r| {
            let mut r = r.borrow_mut();
            if r.state == RState::Armed {
                r.state = RState::Set;
                true
            } else {
                false
            }
        });
        if settled {
            draw_range();
        } else if RANGE.with(|r| r.borrow().state != RState::Idle) {
            reset_range();
        }
        return;
    }
    let Some((x, y)) = view_xy(ev) else {
        return;
    };
    // no text selection / native drag for the duration of the draw
    let _ = js::call(ev, "preventDefault", &[]);
    on_leave(); // the crosshair yields to the range tool
    RANGE.with(|r| {
        *r.borrow_mut() = Range {
            x0: x,
            y0: y,
            x1: x,
            y1: y,
            state: RState::Drag,
        }
    });
    wire_range();
    draw_range();
}

/// Reposition every range node from the current state: the rectangle,
/// the axis highlights between its two points, the axis start/end
/// values, and the tooltip above the rectangle. Runs on every mousemove
/// while drawing and once when the measurement settles.
fn draw_range() {
    let H = chart_h();
    let (state, x0, y0, x1, y1) = RANGE.with(|r| {
        let r = r.borrow();
        (r.state, r.x0, r.y0, r.x1, r.y1)
    });
    if state == RState::Idle {
        return;
    }
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let n = plot.cs.len();
    if n == 0 || !(plot.hi > plot.lo) {
        return;
    }

    let ph = H - MT - MB;
    let price_of = |yy: f64| plot.hi - (yy - MT) / ph * (plot.hi - plot.lo);

    let p0 = price_of(y0);
    let p1 = price_of(y1);
    let chg = if p0 > 0.0 { (p1 - p0) / p0 * 100.0 } else { 0.0 };
    let color = if chg >= 0.0 { R_BLUE } else { R_RED };

    let rx = x0.min(x1);
    let ry = y0.min(y1);
    let rw = (x1 - x0).abs();
    let rh = (y1 - y0).abs();

    // the candles the x span touches — a slot the rect clips at either
    // edge still counts in full (round-up at both ends), so the counts
    // agree with the selection's visual reach and the axis chips
    let step = (W - ML - MR) / n as f64;
    let (bars, days, vol_m) = {
        let i0 = (((rx - ML) / step).floor() as i64).clamp(0, n as i64 - 1);
        let i1 =
            (((rx + rw - ML - 1e-9) / step).floor() as i64).clamp(0, n as i64 - 1);
        if i1 < i0 {
            (0, 0, 0.0)
        } else {
            (
                (i1 - i0 + 1) as usize,
                plot.cs[i1 as usize].t.div_euclid(86_400)
                    - plot.cs[i0 as usize].t.div_euclid(86_400)
                    + 1,
                plot.cs[i0 as usize..=i1 as usize].iter().map(|c| c.v).sum::<f64>() / 1_000_000.0,
            )
        }
    };

    // the rectangle itself
    if let Some(el) = js::query(".cc-range-rect") {
        js::set_attr(&el, "style", "");
        js::set_attr(&el, "x", &num(rx));
        js::set_attr(&el, "y", &num(ry));
        js::set_attr(&el, "width", &num(rw));
        js::set_attr(&el, "height", &num(rh));
        js::set_attr(&el, "fill", color);
        js::set_attr(&el, "fill-opacity", "0.16");
    }
    // the axis highlights between the two points (always blue)
    if let Some(el) = js::query(".cc-range-band-x") {
        js::set_attr(&el, "x", &num(rx));
        js::set_attr(&el, "width", &num(rw));
    }
    if let Some(el) = js::query(".cc-range-band-y") {
        js::set_attr(&el, "y", &num(ry));
        js::set_attr(&el, "height", &num(rh));
    }
    if let Some(el) = js::query(".cc-range-bands") {
        js::set_attr(&el, "style", "");
    }
    // start/end values on each axis, each on a solid rounded chip like
    // the crosshair's line labels
    let date_at = |x: f64| -> String {
        let fi = ((x - ML - step / 2.0) / step).clamp(0.0, (n - 1) as f64);
        let i = fi.floor() as usize;
        let j = (i + 1).min(n - 1);
        let t = plot.cs[i].t as f64
            + (plot.cs[j].t as f64 - plot.cs[i].t as f64) * (fi - i as f64);
        date_label(t as i64)
    };
    // y chips: the right margin's fixed width, same as the crosshair's
    for (bg_sel, sel, yy, text) in [
        (".cc-range-ybg-a", ".cc-range-ylab-a", y0, fmt::price(p0)),
        (".cc-range-ybg-b", ".cc-range-ylab-b", y1, fmt::price(p1)),
    ] {
        if let Some(el) = js::query(sel) {
            js::set_attr(&el, "x", &num(W - MR + 6.0));
            js::set_attr(&el, "y", &num(yy + 3.5));
            js::set_text(&el, &text);
        }
        if let Some(bg) = js::query(bg_sel) {
            js::set_attr(&bg, "x", &num(W - MR + 1.0));
            js::set_attr(&bg, "y", &num(yy - 8.0));
            js::set_attr(&bg, "width", &num(MR - 4.0));
            js::set_attr(&bg, "height", &num(16.0));
        }
    }
    // x chips: width follows the text so the chip keeps its padding
    for (bg_sel, sel, xx, text) in [
        (".cc-range-xbg-a", ".cc-range-xlab-a", x0, date_at(x0)),
        (".cc-range-xbg-b", ".cc-range-xlab-b", x1, date_at(x1)),
    ] {
        let w = text.len() as f64 * 6.2 + 12.0;
        let cx = (xx - w / 2.0).clamp(2.0, W - w - 2.0);
        if let Some(el) = js::query(sel) {
            js::set_attr(&el, "x", &num(cx + w / 2.0));
            js::set_attr(&el, "y", &num(H - 13.0));
            js::set_text(&el, &text);
        }
        if let Some(bg) = js::query(bg_sel) {
            js::set_attr(&bg, "x", &num(cx));
            js::set_attr(&bg, "y", &num(H - 24.0));
            js::set_attr(&bg, "width", &num(w));
            js::set_attr(&bg, "height", &num(15.0));
        }
    }
    if let Some(el) = js::query(".cc-range-axlbls") {
        js::set_attr(&el, "style", "");
    }
    // tooltip above the rectangle: the price delta + percent change,
    // the span, and its volume
    let l1 = format!("{} ({})", fmt::signed(p1 - p0), fmt::pct(chg));
    let l2 = format!("{bars} bars, {days}d");
    // a billion-plus volume reads as 1.4B, not 1431.6 M
    let l3 = if vol_m >= 1000.0 {
        format!("Vol {:.1}B", vol_m / 1000.0)
    } else {
        format!("Vol {vol_m:.1} M")
    };
    let chars = [l1.len(), l2.len(), l3.len()].into_iter().max().unwrap_or(0);
    let tw = chars as f64 * 6.7 + 16.0; // mono estimate + padding
    let th = 51.0;
    let tx = (rx + rw / 2.0 - tw / 2.0).clamp(4.0, W - tw - 4.0);
    // above the rectangle; flipped inside its top edge when the svg
    // can't fit it
    let ty = if ry - th - 8.0 >= 2.0 { ry - th - 8.0 } else { ry + 8.0 };
    if let Some(el) = js::query(".cc-range-tip-bg") {
        js::set_attr(&el, "x", &num(tx));
        js::set_attr(&el, "y", &num(ty));
        js::set_attr(&el, "width", &num(tw));
        js::set_attr(&el, "height", &num(th));
        js::set_attr(&el, "stroke", color);
    }
    let mid = tx + tw / 2.0;
    for (i, line) in [&l1, &l2, &l3].into_iter().enumerate() {
        if let Some(el) = js::query(&format!(".cc-tip-l{}", i + 1)) {
            js::set_attr(&el, "x", &num(mid));
            js::set_attr(&el, "y", &num(ty + 17.0 + i as f64 * 13.0));
            js::set_text(&el, line);
        }
    }
    if let Some(el) = js::query(".cc-range-tip") {
        js::set_attr(&el, "style", "");
    }
}

fn set_html(html: &str) {
    if let Some(el) = js::query("[data-chart]") {
        js::set(&el, "innerHTML", &JsValue::from_str(html));
    }
}

use wasm_bindgen::JsValue;

/// The whole chart as one SVG string: candles, grid, price scale on the
/// right, date labels along the bottom, dashed line at the last close.
fn build_svg(cs: &[Candle]) -> String {
    CHART_H.with(|c| c.set(panel_h()));
    let H = chart_h();
    let n = cs.len();
    let (lo, hi) = range(cs);

    let pw = W - ML - MR;
    let ph = H - MT - MB;
    // the price scale owns the top of the plot; the bottom band is volume
    let ph_price = ph * VOL_FRAC;
    let step = pw / n as f64;
    let bw = (step * 0.62).max(1.5);
    let y = |p: f64| MT + (hi - p) / (hi - lo) * ph_price;

    let mut s = String::with_capacity(2048 + n * 170);
    s.push_str(&format!(
        "<svg class=\"cc\" viewBox=\"0 0 {W} {H}\" preserveAspectRatio=\"xMidYMid meet\" role=\"img\" aria-label=\"daily candles\">"
    ));

    // range tool (shift+drag): the axis highlights sit under everything
    // else, so gridlines and labels stay crisp over the tint
    s.push_str(&format!(
        "<g class=\"cc-range-bands\" style=\"display:none\">\
         <rect class=\"cc-range-band-x\" x=\"0\" y=\"{yb:.1}\" width=\"0\" height=\"{hb:.1}\"/>\
         <rect class=\"cc-range-band-y\" x=\"{xb:.1}\" y=\"0\" width=\"{wb:.1}\" height=\"0\"/>\
         </g>",
        yb = H - MB,
        hb = MB,
        xb = W - MR,
        wb = MR
    ));

    // horizontal grid + price labels
    for i in 0..=4 {
        let p = lo + (hi - lo) * i as f64 / 4.0;
        let yy = y(p);
        s.push_str(&format!(
            "<line class=\"cc-grid\" x1=\"{ML}\" y1=\"{yy:.1}\" x2=\"{xr:.1}\" y2=\"{yy:.1}\"/>",
            xr = W - MR
        ));
        s.push_str(&format!(
            "<text class=\"cc-lbl\" x=\"{xr:.1}\" y=\"{ly:.1}\">{lab}</text>",
            xr = W - MR + 6.0,
            ly = yy + 3.5,
            lab = fmt::price(p)
        ));
    }

    // candles: wick line + body rect, green up / red down
    for (i, c) in cs.iter().enumerate() {
        let x = ML + step * (i as f64) + step / 2.0;
        let cls = if c.c >= c.o { "cc-up" } else { "cc-dn" };
        let yo = y(c.o);
        let yc = y(c.c);
        let top = yo.min(yc);
        let hgt = (yo - yc).abs().max(1.0);
        s.push_str(&format!(
            "<line class=\"cc-w {cls}\" x1=\"{x:.1}\" y1=\"{yh:.1}\" x2=\"{x:.1}\" y2=\"{yl:.1}\"/>",
            yh = y(c.h),
            yl = y(c.l)
        ));
        s.push_str(&format!(
            "<rect class=\"cc-b {cls}\" x=\"{xw:.1}\" y=\"{ty:.1}\" width=\"{w:.1}\" height=\"{h:.1}\"/>",
            xw = x - bw / 2.0,
            ty = top,
            w = bw,
            h = hgt
        ));
    }

    // last close: dotted line plus its exact value in an axis chip, the
    // same treatment the crosshair gives its lines
    let yl = y(cs[n - 1].c);
    s.push_str(&format!(
        "<line class=\"cc-last\" x1=\"{ML}\" y1=\"{yl:.1}\" x2=\"{xr:.1}\" y2=\"{yl:.1}\"/>\
         <rect class=\"cc-last-bg\" x=\"{bx:.1}\" y=\"{by:.1}\" width=\"{bw:.1}\" height=\"16\" rx=\"3\"/>\
         <text class=\"cc-last-lbl\" x=\"{tx:.1}\" y=\"{ty:.1}\">{px}</text>",
        xr = W - MR,
        bx = W - MR + 1.0,
        by = yl - 8.0,
        bw = MR - 4.0,
        tx = W - MR + 6.0,
        ty = yl + 3.5,
        px = fmt::price(cs[n - 1].c),
    ));

    // the range tool's measurement rectangle — square corners, no
    // outline, just the translucent fill (fill/stroke colors set live)
    s.push_str("<rect class=\"cc-range-rect\" style=\"display:none\"/>");

    // volume bars along the bottom band, tinted by the candle's direction
    let vol_top = MT + ph_price + 3.0;
    let vol_h = (H - MB) - vol_top;
    let vmax = cs.iter().map(|c| c.v).fold(0.0, f64::max);
    if vmax > 0.0 {
        for (i, c) in cs.iter().enumerate() {
            let x = ML + step * (i as f64) + step / 2.0;
            let bh = (c.v / vmax * vol_h).max(1.0);
            let cls = if c.c >= c.o { "cc-up" } else { "cc-dn" };
            s.push_str(&format!(
                "<rect class=\"cc-vol {cls}\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\"/>",
                x - bw / 2.0,
                vol_top + vol_h - bh,
                bw,
                bh
            ));
        }
    }

    // date labels, ~6 across
    let every = (n / 6).max(1);
    for i in (0..n).step_by(every) {
        let x = ML + step * (i as f64) + step / 2.0;
        s.push_str(&format!(
            "<text class=\"cc-lbl\" x=\"{x:.1}\" y=\"{yb:.1}\" text-anchor=\"middle\">{lab}</text>",
            yb = H - 10.0,
            lab = date_label(cs[i].t)
        ));
    }

    // range tool: start/end values — prices in the right margin, dates
    // on the x row — positioned live by the range tool
    s.push_str(&format!(
        "<g class=\"cc-range-axlbls\" style=\"display:none\">\
         <rect class=\"cc-range-axbg cc-range-ybg-a\" rx=\"3\"/>\
         <rect class=\"cc-range-axbg cc-range-ybg-b\" rx=\"3\"/>\
         <rect class=\"cc-range-axbg cc-range-xbg-a\" rx=\"3\"/>\
         <rect class=\"cc-range-axbg cc-range-xbg-b\" rx=\"3\"/>\
         <text class=\"cc-range-axlbl cc-range-ylab-a\" text-anchor=\"start\"/>\
         <text class=\"cc-range-axlbl cc-range-ylab-b\" text-anchor=\"start\"/>\
         <text class=\"cc-range-axlbl cc-range-xlab-a\" text-anchor=\"middle\" y=\"{yb:.1}\"/>\
         <text class=\"cc-range-axlbl cc-range-xlab-b\" text-anchor=\"middle\" y=\"{yb:.1}\"/>\
         </g>",
        yb = H - 13.0
    ));

    s.push_str(&format!(
        "<text class=\"cc-ohlc\" x=\"{:.1}\" y=\"{:.1}\"></text>\
         <g class=\"cc-cross\" style=\"display:none\">\
         <line class=\"cc-cross-h\"/>\
         <line class=\"cc-cross-v\"/>\
         <rect class=\"cc-cross-bg cc-ybg\" rx=\"3\"/>\
         <text class=\"cc-cross-lbl cc-ylab\" x=\"{:.1}\"/>\
         <rect class=\"cc-cross-bg cc-xbg\" rx=\"3\"/>\
         <text class=\"cc-cross-lbl cc-xlab\" text-anchor=\"middle\" y=\"{:.1}\"></text>\
         </g>",
        ML + 4.0,
        MT + 2.0,
        W - MR + 6.0,
        // baseline centered in the x chip (chip y=H-24, h=15 → center
        // H-16.5; +3.5 puts 10px caps symmetric in it, like the y chips)
        H - 13.0
    ));

    // the range tooltip — topmost layer
    s.push_str("<g class=\"cc-range-tip\" style=\"display:none\">\
         <rect class=\"cc-range-tip-bg\" rx=\"4\"/>\
         <text class=\"cc-range-tip-txt\" text-anchor=\"middle\">\
         <tspan class=\"cc-tip-l1\"/>\
         <tspan class=\"cc-tip-l2\"/>\
         <tspan class=\"cc-tip-l3\"/>\
         </text>\
         </g>");

    s.push_str("</svg>");
    s
}

/// Padded price range for the y scale.
fn range(cs: &[Candle]) -> (f64, f64) {
    let mut lo = f64::MAX;
    let mut hi = f64::MIN;
    for c in cs {
        lo = lo.min(c.l);
        hi = hi.max(c.h);
    }
    if !(hi > lo) {
        hi = lo + 1.0;
    }
    let pad = (hi - lo) * 0.06;
    (lo - pad, hi + pad)
}

/// One attribute-value string helper for the crosshair writes.
fn num(v: f64) -> String {
    format!("{v:.1}")
}

/// The OHLC readout line for candle `i` (last candle when none given).
/// The four prices ride in tspans tinted by the candle's direction —
/// light green when it closed up, light red when down — the same split
/// the candle bodies use.
fn ohlc_text(cs: &[Candle], i: usize) -> String {
    let c = &cs[i.min(cs.len().saturating_sub(1))];
    let cls = if c.c >= c.o { "cc-ohlc-up" } else { "cc-ohlc-dn" };
    // volume rides along in the range tooltip's human units
    let vol_m = c.v / 1_000_000.0;
    let vol = if vol_m >= 1000.0 {
        format!("{:.1}B", vol_m / 1000.0)
    } else {
        format!("{vol_m:.1}M")
    };
    format!(
        "{}  O <tspan class=\"{cls}\">{}</tspan> H <tspan class=\"{cls}\">{}</tspan> L <tspan class=\"{cls}\">{}</tspan> C <tspan class=\"{cls}\">{}</tspan> V <tspan class=\"{cls}\">{vol}</tspan>",
        date_label(c.t),
        fmt::price(c.o),
        fmt::price(c.h),
        fmt::price(c.l),
        fmt::price(c.c),
        vol = vol,
    )
}

/// Wire the crosshair on the svg this chart just wrote: cache the node
/// handles, show the last candle's OHLC, and listen on the svg itself —
/// the handlers die with the element, so a symbol swap re-arms cleanly.
fn bind_crosshair() {
    let Some(svg) = js::query("[data-chart] svg") else {
        return;
    };
    let pick = |sel: &str| js::query_within(&svg, sel).unwrap_or(JsValue::UNDEFINED);
    let cross = Cross {
        group: pick(".cc-cross"),
        h: pick(".cc-cross-h"),
        v: pick(".cc-cross-v"),
        ybg: pick(".cc-ybg"),
        ylab: pick(".cc-ylab"),
        xbg: pick(".cc-xbg"),
        xlab: pick(".cc-xlab"),
        ohlc: pick(".cc-ohlc"),
    };
    if let Some(plot) = PLOT.with(|p| p.borrow().clone()) {
        if !plot.cs.is_empty() {
            js::set(
                &cross.ohlc,
                "innerHTML",
                &JsValue::from_str(&ohlc_text(&plot.cs, plot.cs.len() - 1)),
            );
        }
    }
    CROSS.with(|c| *c.borrow_mut() = Some(cross));
    let mv = js::fn1(|ev: JsValue| {
        on_move(&ev);
        JsValue::UNDEFINED
    });
    let lv = js::fn1(|_ev: JsValue| {
        on_leave();
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &svg,
        "addEventListener",
        &[JsValue::from_str("mousemove"), mv],
    );
    let _ = js::call(
        &svg,
        "addEventListener",
        &[JsValue::from_str("mouseleave"), lv],
    );
    // range tool: shift+LMB starts a measurement, a plain LMB clears a
    // settled one; the drag itself is tracked on window (wire_range)
    let md = js::fn1(|ev: JsValue| {
        on_down(&ev);
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &svg,
        "addEventListener",
        &[JsValue::from_str("mousedown"), md],
    );
    wire_range();
    // re-assert the column sort on row re-renders (see sse::watch_rows)
    crate::sse::watch_rows();
    // follow the panel's size so the drawing fills it (see refit)
    watch_panel();
}

/// Rebuild the svg in place when the panel's aspect changes (window
/// resize, split drag): a stale viewBox aspect letterboxes again. The
/// cached candles are redrawn — no refetch — and the listeners re-arm.
fn refit() {
    let h = panel_h();
    if (h - chart_h()).abs() < 4.0 {
        return;
    }
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    CHART_H.with(|c| c.set(h));
    set_html(&build_svg(&plot.cs));
    bind_crosshair();
    if RANGE.with(|r| r.borrow().state != RState::Idle) {
        draw_range();
    }
}

/// Watch the panel's size once per boot; the callback refits the chart.
fn watch_panel() {
    if PANEL_WATCHED.with(|w| w.get()) {
        return;
    }
    let Some(el) = js::query("[data-chart]") else {
        return;
    };
    let cb = js::fn0(move || {
        refit();
        JsValue::UNDEFINED
    });
    let args = js::new_array();
    args.push(&cb);
    let ctor = js::get(&js::global(), "ResizeObserver");
    let Some(f) = ctor.dyn_ref::<js_sys::Function>() else {
        return;
    };
    if let Ok(obs) = js_sys::Reflect::construct(f, &args) {
        let _ = js::call(&obs, "observe", &[el]);
        PANEL_OBS.with(|o| o.borrow_mut().push(obs));
        PANEL_WATCHED.with(|w| w.set(true));
    }
}

/// Pointer in, values out: the vertical line snaps to the nearest candle,
/// the horizontal one tracks the exact y; both axis labels follow.
fn on_move(ev: &JsValue) {
    let H = chart_h();
    // the range tool owns the cursor while a measurement is being drawn
    if RANGE.with(|r| matches!(r.borrow().state, RState::Drag | RState::Armed)) {
        return;
    }
    let Some(svg) = js::query("[data-chart] svg") else {
        return;
    };
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let Some(cross) = CROSS.with(|c| c.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let rect = js::call(&svg, "getBoundingClientRect", &[]);
    let rw = js::get_num(&rect, "width");
    let rh = js::get_num(&rect, "height");
    if rw <= 0.0 || rh <= 0.0 {
        return;
    }
    // preserveAspectRatio="meet": uniform scale, centred letterbox
    let scale = (rw / W).min(rh / H);
    let ox = (rw - W * scale) / 2.0;
    let oy = (rh - H * scale) / 2.0;
    let x = (js::get_num(ev, "clientX") - js::get_num(&rect, "left") - ox) / scale;
    let y = (js::get_num(ev, "clientY") - js::get_num(&rect, "top") - oy) / scale;
    if !(x >= ML && x <= W - MR && y >= MT && y <= H - MB) {
        on_leave();
        return;
    }

    let n = plot.cs.len();
    let step = (W - ML - MR) / n as f64;
    let i = ((x - ML - step / 2.0) / step)
        .round()
        .clamp(0.0, n as f64 - 1.0) as usize;
    let cx = ML + step * i as f64 + step / 2.0;
    let ph = H - MT - MB;
    let price = plot.hi - (y - MT) / (ph * VOL_FRAC) * (plot.hi - plot.lo);

    js::set_attr(&cross.group, "style", "display:block");
    js::set_attr(&cross.h, "x1", &num(ML));
    js::set_attr(&cross.h, "x2", &num(W - MR));
    js::set_attr(&cross.h, "y1", &num(y));
    js::set_attr(&cross.h, "y2", &num(y));
    js::set_attr(&cross.v, "x1", &num(cx));
    js::set_attr(&cross.v, "x2", &num(cx));
    js::set_attr(&cross.v, "y1", &num(MT));
    js::set_attr(&cross.v, "y2", &num(H - MB));
    js::set_attr(&cross.ybg, "x", &num(W - MR + 1.0));
    js::set_attr(&cross.ybg, "y", &num(y - 8.0));
    js::set_attr(&cross.ybg, "width", &num(MR - 4.0));
    js::set_attr(&cross.ybg, "height", &num(16.0));
    js::set_attr(&cross.ylab, "y", &num(y + 3.5));
    js::set_text(&cross.ylab, &fmt::price(price));
    js::set_attr(&cross.xbg, "x", &num(cx - 24.0));
    js::set_attr(&cross.xbg, "y", &num(H - 24.0));
    js::set_attr(&cross.xbg, "width", &num(48.0));
    js::set_attr(&cross.xbg, "height", &num(15.0));
    js::set_attr(&cross.xlab, "x", &num(cx));
    js::set_text(&cross.xlab, &date_label(plot.cs[i].t));
    js::set(
        &cross.ohlc,
        "innerHTML",
        &JsValue::from_str(&ohlc_text(&plot.cs, i)),
    );
}

/// Pointer out: hide the crosshair, put the last candle back in the readout.
fn on_leave() {
    let Some(cross) = CROSS.with(|c| c.borrow().clone()) else {
        return;
    };
    js::set_attr(&cross.group, "style", "display:none");
    if let Some(plot) = PLOT.with(|p| p.borrow().clone()) {
        if !plot.cs.is_empty() {
            js::set(
                &cross.ohlc,
                "innerHTML",
                &JsValue::from_str(&ohlc_text(&plot.cs, plot.cs.len() - 1)),
            );
        }
    }
}

/// "Sep 12" from a unix timestamp (UTC day — good enough for labels).
fn date_label(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let _ = y;
    format!("{} {d}", MONTHS[(m - 1).clamp(0, 11) as usize])
}

/// Howard Hinnant's `civil_from_days` — days since 1970-01-01 to
/// (year, month, day), no dependencies.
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