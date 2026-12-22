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

pub(crate) mod vrvp;

/// One candlestick period button: the label on the button and the
/// (range, interval) pair sent to the server.
pub struct Period {
    pub key: &'static str,
    pub range: &'static str,
    pub interval: &'static str,
}

/// The period buttons, in display order. The default chart (3M · 1D) is
/// the 3M button — the selection when nothing is persisted.
pub const PERIODS: &[Period] = &[
    Period { key: "1D",  range: "1d",  interval: "1m" },
    Period { key: "5D",  range: "5d",  interval: "5m" },
    Period { key: "1M",  range: "1mo", interval: "1d" },
    Period { key: "3M",  range: "3mo", interval: "1d" },
    Period { key: "6M",  range: "6mo", interval: "1d" },
    Period { key: "YTD", range: "ytd", interval: "1d" },
    Period { key: "1Y",  range: "1y",  interval: "1d" },
    Period { key: "5Y",  range: "5y",  interval: "1w" },
    Period { key: "All", range: "all", interval: "1M" },
];

/// A plain-English gloss of a period button, for its tooltip.
pub fn period_desc(p: &Period) -> String {
    let range = match p.range {
        "1d" => "1 day",
        "5d" => "5 days",
        "1mo" => "1 month",
        "3mo" => "3 months",
        "6mo" => "6 months",
        "ytd" => "year to date",
        "1y" => "1 year",
        "5y" => "5 years",
        "all" => "all history",
        other => other,
    };
    let interval = match p.interval {
        "1m" => "1 minute",
        "5m" => "5 minutes",
        "30m" => "30 minutes",
        "1h" => "1 hour",
        "2h" => "2 hours",
        "1d" => "1 day",
        "1w" => "1 week",
        "1M" => "1 month",
        other => other,
    };
    format!("{range} in {interval} intervals")
}

const PERIOD_LS_KEY: &str = "stock.chartPeriod";
const VIEW_LS_PREFIX: &str = "stock.chartView.";
/// The default selection when nothing is persisted: the 3M button.
const DEFAULT_PERIOD: &str = "3M";

fn view_ls_key(sym: &str) -> String {
    format!("{VIEW_LS_PREFIX}{sym}")
}

/// The global persisted period key (3M when none is valid).
pub fn period_key() -> String {
    crate::store::ls_get_key(PERIOD_LS_KEY)
        .filter(|k| PERIODS.iter().any(|p| p.key == k))
        .unwrap_or_else(|| DEFAULT_PERIOD.to_string())
}

/// (range, interval) for the global persisted period.
pub fn current_period() -> (String, String) {
    let key = period_key();
    match PERIODS.iter().find(|p| p.key == key) {
        Some(p) => (p.range.to_string(), p.interval.to_string()),
        None => ("3mo".to_string(), "1d".to_string()),
    }
}

/// Repaint the period buttons so `key` is the active one.
fn repaint_period_buttons(key: &str) {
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
}

/// Persist the global period choice, repaint the active
/// button, and reload the chart at the new period.
pub fn set_period(key: &str) {
    let sym = crate::store::selected();
    crate::store::ls_set_key(PERIOD_LS_KEY, key);
    repaint_period_buttons(key);
    load(&sym);
}

/// Store the charted symbol's view (zoom/pan) so a reload restores it.
fn persist_view() {
    let sym = title_sym();
    if sym.is_empty() {
        return;
    }
    if let Some(v) = VIEW.with(|x| *x.borrow()) {
        crate::store::ls_set_key(
            &view_ls_key(&sym),
            &format!("{},{},{},{}", v.offset, v.count, v.plo, v.phi),
        );
    }
}

/// Restore `sym`'s persisted view (clamped to the candles), or the full
/// view when nothing is persisted.
fn restore_view(cs: &[Candle], sym: &str) -> View {
    PRICE_AUTO.with(|a| a.set(true));
    if let Some(text) = crate::store::ls_get_key(&view_ls_key(sym)) {
        let mut it = text.split(',').filter_map(|s| s.parse::<f64>().ok());
        if let (Some(offset), Some(count), Some(plo), Some(phi)) =
            (it.next(), it.next(), it.next(), it.next())
        {
            let v = apply_auto_price(cs, clamp_view(&View { offset, count, plo, phi }, cs.len()));
            set_view(v);
            return v;
        }
    }
    reset_view(cs)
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

/// Fold a real quote into the latest candle before drawing it.
fn fold_quote(candles: &mut [Candle], price: f64) -> bool {
    if !price.is_finite() || price <= 0.0 { return false; }
    let Some(c) = candles.last_mut() else { return false; };
    c.c = price;
    c.h = c.h.max(price);
    c.l = c.l.min(price);
    true
}

/// The charted candles and the symbol they belong to. The y scale lives
/// in the view (see `View`); the symbol lets the live-tick folding check
/// it, so a tick can't fold into a stale chart's candles while a fetch
/// for another symbol is in flight.
#[derive(Clone)]
struct Plot {
    sym: String,
    cs: Vec<Candle>,
}

/// The chart's viewport: a window into the candles (time axis) and a
/// window into the price scale (y axis). `offset` is the index of the
/// leftmost visible candle (fractional, so panning is smooth), `count`
/// the number of visible candles (the zoom level), `plo`/`phi` the
/// visible price window. The default — and what Alt+R restores — is
/// every candle at the full padded price range.
#[derive(Clone, Copy)]
struct View {
    offset: f64,
    count: f64,
    plo: f64,
    phi: f64,
}

impl View {
    fn price_y(&self, price: f64, height: f64) -> f64 {
        MT + (self.phi - price) / (self.phi - self.plo).max(f64::EPSILON) * height
    }
}

thread_local! {
    static VIEW: std::cell::RefCell<Option<View>> = std::cell::RefCell::new(None);
    static MA: std::cell::RefCell<(String, Vec<(i64, Option<f64>, Option<f64>)>)> = std::cell::RefCell::new((String::new(), Vec::new()));
    static MA_REQUEST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CHART_REQUEST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Rolling averages of daily closes, available only after a full window.
fn daily_averages(closes: &[(i64, f64)]) -> Vec<(i64, Option<f64>, Option<f64>)> {
    let mut sum50 = 0.0;
    let mut sum200 = 0.0;
    closes.iter().enumerate().map(|(i, &(t, close))| {
        sum50 += close;
        sum200 += close;
        if i >= 50 { sum50 -= closes[i - 50].1; }
        if i >= 200 { sum200 -= closes[i - 200].1; }
        (t.div_euclid(86_400), (i >= 49).then_some(sum50 / 50.0), (i >= 199).then_some(sum200 / 200.0))
    }).collect()
}

/// Interpolate between daily values so intraday charts don't draw steps.
fn average_at(averages: &[(i64, Option<f64>, Option<f64>)], t: i64) -> (Option<f64>, Option<f64>) {
    let day = t as f64 / 86_400.0;
    let pos = averages.partition_point(|a| a.0 as f64 <= day);
    if pos == 0 { return (None, None); }
    let previous = averages[pos - 1];
    let Some(next) = averages.get(pos) else { return (previous.1, previous.2); };
    let fraction = ((day - previous.0 as f64) / (next.0 - previous.0) as f64).clamp(0.0, 1.0);
    let interpolate = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => Some(a + (b - a) * fraction),
        (a, _) => a,
    };
    (interpolate(previous.1, next.1), interpolate(previous.2, next.2))
}

#[cfg(test)]
mod moving_average_tests {
    use super::daily_averages;

    #[test]
    fn cached_quote_updates_last_candle_before_paint() {
        let mut candles = vec![super::Candle { t: 1, o: 10.0, h: 11.0, l: 9.0, c: 10.0, v: 1.0 }];
        assert!(super::fold_quote(&mut candles, 12.0));
        assert_eq!((candles[0].c, candles[0].h, candles[0].l), (12.0, 12.0, 9.0));
        assert!(!super::fold_quote(&mut candles, 0.0));
        assert_eq!(candles[0].c, 12.0);
    }

    #[test]
    fn requires_full_window_and_rolls_forward() {
        let closes: Vec<_> = (1..=201).map(|i| (i as i64 * 86_400, i as f64)).collect();
        let averages = daily_averages(&closes);
        assert_eq!(averages[48].1, None);
        assert_eq!(averages[49].1, Some(25.5));
        assert_eq!(averages[198].2, None);
        assert_eq!(averages[199].2, Some(100.5));
        assert_eq!(averages[200].1, Some(176.5));
        assert_eq!(averages[200].2, Some(101.5));
    }
}

/// The view in force; a full view of `cs` when none is set yet.
fn current_view(cs: &[Candle]) -> View {
    VIEW.with(|v| v.borrow().clone()).unwrap_or_else(|| fit_view(cs))
}

/// A view showing every candle at the full padded price range.
fn fit_view(cs: &[Candle]) -> View {
    let (lo, hi) = range(cs);
    View {
        offset: 0.0,
        count: cs.len() as f64,
        plo: lo,
        phi: hi,
    }
}

/// Store `v` as the view in force.
fn set_view(v: View) {
    VIEW.with(|x| *x.borrow_mut() = Some(v));
}

/// Reset to the full view and store it (load, Alt+R); auto-scale back on.
fn reset_view(cs: &[Candle]) -> View {
    PRICE_AUTO.with(|a| a.set(true));
    let v = fit_view(cs);
    set_view(v);
    v
}

/// Smallest number of candles the wheel may zoom in to.
const MIN_BARS: f64 = 2.0;
/// Largest visible-bar count the wheel may zoom out to.
const MAX_BARS: f64 = 1024.0;

/// Clamp a visible-bar count to the zoom bounds — shared by the wheel and
/// the x-axis drag so both zoom identically.
fn clamp_count(count: f64, n: f64) -> f64 {
    count.clamp(MIN_BARS.min(n), MAX_BARS)
}

/// Bar spacing for a view: the plot width over the visible count.
fn view_step(v: &View) -> f64 {
    (W - ML - MR) / v.count.max(1.0)
}

/// Clamp a view's offset/count so the window stays inside the candles.
/// The high bound lets the last candle slide toward the left edge (but not
/// past it), so panning left grows empty "future" space right of the last
/// candle — TradingView's rightOffset. The low bound mirrors it: the first
/// candle can slide toward the right edge, so panning right grows empty
/// "past" space left of the first candle.
fn clamp_view(v: &View, n: usize) -> View {
    let n = n as f64;
    let count = clamp_count(v.count, n);
    let offset = v.offset.clamp((2.0 - count).min(0.0), (n - 2.0).max(0.0));
    View {
        offset,
        count,
        plo: v.plo,
        phi: v.phi,
    }
}

thread_local! {
    /// Whether the price scale auto-fits the visible candles. A y-axis
    /// drag turns it off (manual price zoom); Alt+R turns it back on.
    static PRICE_AUTO: std::cell::Cell<bool> = std::cell::Cell::new(true);
}

/// The visible candle window [i0, i1) for a view.
fn visible_range(cs: &[Candle], v: &View) -> (usize, usize) {
    let n = cs.len();
    let i0 = (v.offset.floor().clamp(0.0, n as f64)) as usize;
    let i1 = ((v.offset + v.count).ceil().clamp(0.0, n as f64)) as usize;
    (i0, i1)
}

/// Re-fit the price window to the visible candles while auto-scale is on.
fn apply_auto_price(cs: &[Candle], mut v: View) -> View {
    if PRICE_AUTO.with(|a| a.get()) {
        let (i0, i1) = visible_range(cs, &v);
        if i1 > i0 {
            let (lo, hi) = range(&cs[i0..i1]);
            v.plo = lo;
            v.phi = hi;
        }
    }
    v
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
    ma: JsValue,
    profile: JsValue,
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

/// Paint stored daily history first, then let the usual candle fetch refresh it.
fn load_averages(sym: String, request: u32, cached: bool) {
    let path = format!("/api/candles?symbol={sym}&range=ma&interval=1d{}", if cached { "&cached=1" } else { "" });
    rustex1_kit::api::get(&path, None, move |v| {
        if WANTED.with(|w| *w.borrow() != sym) || MA_REQUEST.with(|n| n.get() != request) { return; }
        if !js::flag(&v, "demo", false) {
            let candles = js::get(&v, "candles");
            if let Some(list) = candles.dyn_ref::<js_sys::Array>() {
                if list.length() > 0 {
                    let closes: Vec<_> = (0..list.length()).map(|i| {
                        let c = list.get(i);
                        (js::get_num(&c, "t") as i64, js::get_num(&c, "c"))
                    }).collect();
                    MA.with(|m| *m.borrow_mut() = (sym.clone(), daily_averages(&closes)));
                    if PLOT.with(|p| p.borrow().as_ref().is_some_and(|p| p.sym == sym)) {
                        PLOT.with(|p| {
                            if let Some(plot) = p.borrow().as_ref() {
                                set_view(apply_auto_price(&plot.cs, current_view(&plot.cs)));
                            }
                        });
                        repaint();
                    }
                }
            }
        }
        if cached { load_averages(sym.clone(), request, false); }
    });
}

/// Fetch and paint the chart for `sym`. Empty sym clears the panel.
pub fn load(sym: &str) {
    // a symbol swap wipes the chart's DOM — the range tool's nodes go
    // with it, so its state is dropped here too
    reset_range();
    LINES.with(|l| l.borrow_mut().clear());
    DRAFT.with(|d| d.borrow_mut().clear());
    if sym.is_empty() {
        WANTED.with(|w| w.borrow_mut().clear());
        set_title("—");
        set_html("<p class=\"muted chart-note\">add a ticker to draw its candles</p>");
        return;
    }
    WANTED.with(|w| *w.borrow_mut() = sym.to_string());
    PLOT.with(|p| *p.borrow_mut() = None);
    MA.with(|m| *m.borrow_mut() = (sym.to_string(), Vec::new()));
    let request = MA_REQUEST.with(|n| { let next = n.get().wrapping_add(1); n.set(next); next });
    load_averages(sym.to_string(), request, true);
    TICKED.with(|t| t.set(f64::NAN));
    set_title(&name_of(sym).unwrap_or_else(|| sym.to_string()));
    crate::logo::ensure_title(sym);
    repaint_period_buttons(&period_key());
    set_html("<p class=\"muted chart-note\">loading candles…</p>");

    let (p_range, p_interval) = current_period();
    let chart_request = CHART_REQUEST.with(|n| { let next = n.get().wrapping_add(1); n.set(next); next });
    load_chart_candles(sym.to_string(), p_range, p_interval, chart_request, true, false, false);
}

/// Fetch fresh candles for the selected period, keeping the current view visible.
pub fn refresh() {
    let sym = title_sym();
    if sym.is_empty() { return; }
    let (range, interval) = current_period();
    let request = CHART_REQUEST.with(|n| { let next = n.get().wrapping_add(1); n.set(next); next });
    let painted = PLOT.with(|p| p.borrow().as_ref().is_some_and(|p| p.sym == sym));
    load_chart_candles(sym, range, interval, request, false, painted, true);
}

/// Paint the stored series before requesting its normal refresh.
fn load_chart_candles(owned: String, p_range: String, p_interval: String, request: u32, cached: bool, painted: bool, refresh: bool) {
    let mode = if refresh { "&refresh=1" } else if cached { "&cached=1" } else { "" };
    let path = format!("/api/candles?symbol={owned}&range={p_range}&interval={p_interval}{mode}");
    rustex1_kit::api::get(&path, None, move |v| {
        let sym = owned.as_str();
        if WANTED.with(|w| *w.borrow() != sym) || CHART_REQUEST.with(|n| n.get() != request) {
            return;
        }
        let err = js::get_str(&v, "error");
        let candles = js::get(&v, "candles");
        let list = candles.dyn_ref::<js_sys::Array>();
        if list.is_none_or(|list| list.length() == 0) {
            if cached {
                load_chart_candles(owned.clone(), p_range.clone(), p_interval.clone(), request, false, false, false);
            } else if !painted {
                fail(&err);
            }
            return;
        }
        let list = list.unwrap();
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
        if let Some(price) = crate::sse::latest_price(sym) {
            if fold_quote(&mut cs, price) {
                TICKED.with(|t| t.set(price));
            }
        }
        let demo = js::flag(&v, "demo", false);
        load_lines(sym);
        let view = if painted {
            apply_auto_price(&cs, clamp_view(&current_view(&cs), cs.len()))
        } else {
            apply_auto_price(&cs, restore_view(&cs, sym))
        };
        set_view(view);
        let svg = build_svg(&cs, view);
        let html = if demo {
            format!("<p class=\"feederr warn\">{err}</p>{svg}")
        } else {
            svg
        };
        set_html(&html);
        PLOT.with(|p| {
            *p.borrow_mut() = Some(Plot {
                sym: sym.to_string(),
                cs: cs.clone(),
            })
        });
        bind_crosshair();
        // which source served this chart (tradingview / cache / demo)
        if let Some(el) = js::query("[data-chart-source]") {
            js::set_text(&el, &js::get_str(&v, "source"));
        }
        if !err.is_empty() {
            session::toast(&format!("candles: {err}"), if demo { "warn" } else { "err" });
        }
        if cached {
            load_chart_candles(owned.clone(), p_range.clone(), p_interval.clone(), request, false, true, false);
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
    let folded = PLOT.with(|p| {
        let mut b = p.borrow_mut();
        let Some(pl) = b.as_mut() else {
            return None;
        };
        if pl.sym != sym || pl.cs.is_empty() {
            return None;
        }
        let last = pl.cs.len() - 1;
        let c = &mut pl.cs[last];
        let extended = price > c.h || price < c.l;
        c.c = price;
        if price > c.h {
            c.h = price;
        }
        if price < c.l {
            c.l = price;
        }
        Some((c.o, c.h, c.l, extended))
    });
    let Some((o, h, l, extended)) = folded else {
        return;
    };
    // the y scale is the chart's visible price window; a tick that leaves
    // it still folds into the data, the line/chip clamp to the band
    let Some(view) = VIEW.with(|v| *v.borrow()) else {
        return;
    };
    if !(view.phi > view.plo) {
        return;
    }

    let ph_price = (H - MT - MB) * VOL_FRAC;
    let y = |p: f64| view.price_y(p, ph_price);

    // the last candle in place: wick line + body rect, the same nodes the
    // draw pass wrote — the class flips if the live close crossed the open.
    // Only while the last candle is in the visible window (it carries the
    // -last marker); a scrolled-off candle repaints on the next view change.
    let cls = if price >= o { "cc-up" } else { "cc-dn" };
    if let Some(wick) = js::query(".cc-w-last") {
        // A close inside the wick leaves the volume allocation unchanged.
        if extended && vrvp::enabled() {
            vrvp::refresh();
        }
        js::set_attr(&wick, "class", &format!("cc-w {cls} cc-w-last"));
        js::set_attr(&wick, "y1", &num(y(h)));
        js::set_attr(&wick, "y2", &num(y(l)));
    }
    if let Some(body) = js::query(".cc-b-last") {
        let yo = y(o);
        let yc = y(price);
        js::set_attr(&body, "class", &format!("cc-b {cls} cc-b-last"));
        js::set_attr(&body, "y", &num(yo.min(yc)));
        js::set_attr(&body, "height", &num((yo - yc).abs().max(1.0)));
    }

    // last-price line + axis chip on the same scale, clamped to the price
    // band so the chip rides the axis even when the tick leaves the range
    let yc = y(price).clamp(MT, MT + ph_price);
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

/// Which axis (if any) is being dragged to pan the chart.
#[derive(Clone, Copy, PartialEq, Default)]
enum PanAxis {
    #[default]
    None,
    /// bottom time scale — zoom bar spacing
    X,
    /// right price scale — zoom the price range
    Y,
    /// chart body — pan (horizontal always, vertical when manual)
    Body,
}

#[derive(Default)]
struct Pan {
    axis: PanAxis,
    sx: f64,
    sy: f64, // cursor at drag start, viewBox coords
    // view snapshot at drag start — panning works off the delta, so the
    // chart never drifts from accumulated float error
    offset: f64,
    count: f64,
    plo: f64,
    phi: f64,
    /// a Body drag that actually moved (vs a click that settles/clears)
    panned: bool,
    /// the line id a Body press landed on (0 = none): dragging it moves the
    /// whole segment instead of panning
    line: i64,
}

thread_local! {
    static PAN: std::cell::RefCell<Pan> = std::cell::RefCell::new(Pan::default());
}

/// A touch/pen pointer currently down on the chart (client coords).
#[derive(Clone, Copy)]
struct TouchPoint {
    id: f64,
    x: f64,
    y: f64,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum TouchMode {
    #[default]
    None,
    /// one finger down — pan (or a pending line-tool tap)
    Drag,
    /// two fingers down — pinch zoom / pan
    Pinch,
}

#[derive(Clone, Copy)]
struct Pinch {
    v0: View,
    d0: f64,
    /// fractional candle index under the starting midpoint
    anchor: f64,
    /// starting midpoint y (viewBox) for manual price panning
    my0: f64,
}

impl Default for Pinch {
    fn default() -> Self {
        Self {
            v0: View { offset: 0.0, count: 1.0, plo: 0.0, phi: 1.0 },
            d0: 1.0,
            anchor: 0.0,
            my0: 0.0,
        }
    }
}

#[derive(Default)]
struct TouchState {
    mode: TouchMode,
    pts: Vec<TouchPoint>,
    /// single-finger gesture start (client coords) and movement flag
    sx: f64,
    sy: f64,
    moved: bool,
    /// line tool: tap places points instead of panning
    line_tap: bool,
    pinch: Option<Pinch>,
}

thread_local! {
    static TOUCH: std::cell::RefCell<TouchState> = std::cell::RefCell::new(TouchState::default());
}

/// A user-drawn line: its points as (unix seconds, price).
#[derive(Clone)]
struct Line {
    id: i64,
    pts: Vec<(f64, f64)>,
}

thread_local! {
    /// User-drawn lines for the charted symbol, loaded from /api/lines.
    static LINES: std::cell::RefCell<Vec<Line>> = std::cell::RefCell::new(Vec::new());
    /// Whether the line tool is active.
    static LINE_TOOL: std::cell::Cell<bool> = std::cell::Cell::new(false);
    /// In-progress line points (t, price) — a single segment: the anchor.
    static DRAFT: std::cell::RefCell<Vec<(f64, f64)>> = std::cell::RefCell::new(Vec::new());
    /// Last cursor position (viewBox), for the draft preview.
    static CURSOR: std::cell::Cell<(f64, f64)> = std::cell::Cell::new((0.0, 0.0));
    /// Whether Shift is held — snaps the draft segment to 45° from the anchor.
    static SHIFT: std::cell::Cell<bool> = std::cell::Cell::new(false);
    /// The selected line's id (0 = none); DEL removes it.
    static SELECTED: std::cell::Cell<i64> = std::cell::Cell::new(0);
    /// The (line id, point index) whose handle is being dragged (-1 = none).
    static DRAG_HANDLE: std::cell::Cell<(i64, usize)> = std::cell::Cell::new((-1, 0));
    /// The dragged line's points as grabbed, for the whole-line drag.
    static DRAG_PTS: std::cell::RefCell<Vec<(f64, f64)>> = std::cell::RefCell::new(Vec::new());
}

/// Whether the line tool is on (the toolbar button mirrors it).
pub fn line_tool_on() -> bool {
    LINE_TOOL.with(|t| t.get())
}

/// Cursor over the chart: the default arrow over a selected line's handle,
/// a finger over a line, the crosshair everywhere else.
fn set_chart_cursor(x: f64, y: f64) {
    let Some(el) = js::query("[data-chart]") else {
        return;
    };
    let cur = if handle_hit(x, y).is_some() {
        "default"
    } else if line_hit(x, y).is_some() {
        "pointer"
    } else {
        "crosshair"
    };
    let style = js::get(&el, "style");
    js::set_str(&style, "cursor", cur);
}

/// Snap (x, y) to the nearest 45° ray from the anchor (t0, p0), keeping the
/// cursor's distance from the anchor — the Shift-key straight-line aid.
fn snap_45(
    cs: &[Candle],
    view: &View,
    step: f64,
    ph_price: f64,
    span: f64,
    t0: f64,
    p0: f64,
    x: f64,
    y: f64,
) -> (f64, f64) {
    let ax = ML + step * (time_to_index(cs, t0) - view.offset) + step / 2.0;
    let ay = MT + (view.phi - p0) / span * ph_price;
    let dx = x - ax;
    let dy = y - ay;
    let len = (dx * dx + dy * dy).sqrt();
    let eighth = std::f64::consts::PI / 4.0;
    let ang = (dy.atan2(dx) / eighth).round() * eighth;
    (ax + len * ang.cos(), ay + len * ang.sin())
}

/// Fractional candle index for a timestamp: interpolate between the
/// surrounding bars, extrapolate by the local slope outside the range.
fn time_to_index(cs: &[Candle], t: f64) -> f64 {
    let n = cs.len();
    if n < 2 {
        return 0.0;
    }
    if t <= cs[0].t as f64 {
        let slope = (cs[1].t - cs[0].t) as f64;
        return (t - cs[0].t as f64) / slope;
    }
    if t >= cs[n - 1].t as f64 {
        let slope = (cs[n - 1].t - cs[n - 2].t) as f64;
        return (n - 2) as f64 + (t - cs[n - 2].t as f64) / slope;
    }
    let mut i = 0;
    while i + 1 < n && (cs[i + 1].t as f64) < t {
        i += 1;
    }
    let t0 = cs[i].t as f64;
    let t1 = cs[i + 1].t as f64;
    let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
    i as f64 + f
}

/// Timestamp at a fractional candle index: interpolate between the
/// surrounding bars, extrapolate by the local slope outside the range so
/// a point can be placed into the future.
fn index_to_time(cs: &[Candle], idx: f64) -> f64 {
    let n = cs.len();
    if n == 0 {
        return 0.0;
    }
    if n == 1 {
        return cs[0].t as f64;
    }
    if idx <= 0.0 {
        let slope = (cs[1].t - cs[0].t) as f64;
        return cs[0].t as f64 + idx * slope;
    }
    if idx >= (n - 1) as f64 {
        let slope = (cs[n - 1].t - cs[n - 2].t) as f64;
        return cs[n - 1].t as f64 + (idx - (n - 1) as f64) * slope;
    }
    let i = idx.floor() as usize;
    let f = idx - idx.floor();
    cs[i].t as f64 + (cs[i + 1].t as f64 - cs[i].t as f64) * f
}

/// Toggle the line tool; repaint the button and drop any draft.
pub fn toggle_line_tool() {
    let on = !LINE_TOOL.with(|t| t.get());
    LINE_TOOL.with(|t| t.set(on));
    if let Some(btn) = js::query(".line-tool-btn") {
        js::set_attr(
            &btn,
            "class",
            if on { "line-tool-btn on" } else { "line-tool-btn" },
        );
    }
    if !on {
        DRAFT.with(|d| d.borrow_mut().clear());
    }
    update_line_preview();
}

/// Drop a line point at the cursor's (t, price).
fn add_line_point(x: f64, y: f64) {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    // with Shift held, snap the point to the nearest 45° ray from the anchor
    // so the committed segment matches the preview
    let (x, y) = if SHIFT.with(|s| s.get()) {
        match DRAFT.with(|d| d.borrow().first().copied()) {
            Some((t0, p0)) => snap_45(&plot.cs, &view, step, ph_price, span, t0, p0, x, y),
            None => (x, y),
        }
    } else {
        (x, y)
    };
    let idx = view.offset + (x - ML) / step - 0.5;
    let t = index_to_time(&plot.cs, idx);
    let price = view.phi - (y - MT) / ph_price * span;
    DRAFT.with(|d| d.borrow_mut().push((t, price)));
    update_line_preview();
}

/// Finish the draft: commit it (>=2 points) to the symbol's lines and save.
fn finish_line() {
    let draft = DRAFT.with(|d| std::mem::take(&mut *d.borrow_mut()));
    if draft.len() < 2 {
        update_line_preview();
        return;
    }
    // a committed line ends the drawing session: the tool deactivates, so
    // the next line needs the button or the `l` hotkey again
    LINE_TOOL.with(|t| t.set(false));
    if let Some(btn) = js::query(".line-tool-btn") {
        js::set_attr(&btn, "class", "line-tool-btn");
    }
    let id = LINES.with(|l| l.borrow().iter().map(|ln| ln.id).max().unwrap_or(0) + 1);
    LINES.with(|l| l.borrow_mut().push(Line { id, pts: draft }));
    persist_lines();
    repaint();
    update_line_preview();
}

/// Reposition the draft preview polyline from DRAFT + the last cursor.
fn update_line_preview() {
    let Some(svg) = js::query("[data-chart] svg") else {
        return;
    };
    let Some(el) = js::query_within(&svg, ".cc-line-draft") else {
        return;
    };
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let mut pts = DRAFT.with(|d| d.borrow().clone());
    if LINE_TOOL.with(|t| t.get()) && !pts.is_empty() {
        let (cx, cy) = CURSOR.with(|c| c.get());
        // with Shift held, the live end snaps to the nearest 45° ray
        let (ex, ey) = if SHIFT.with(|s| s.get()) {
            let (t0, p0) = pts[0];
            snap_45(&plot.cs, &view, step, ph_price, span, t0, p0, cx, cy)
        } else {
            (cx, cy)
        };
        pts.push((
            index_to_time(&plot.cs, view.offset + (ex - ML) / step - 0.5),
            view.phi - (ey - MT) / ph_price * span,
        ));
    }
    let s = pts
        .iter()
        .map(|(t, p)| {
            format!(
                "{:.1},{:.1}",
                ML + step * (time_to_index(&plot.cs, *t) - view.offset) + step / 2.0,
                MT + (view.phi - *p) / span * ph_price
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    js::set_attr(&el, "points", &s);
}

/// Load the symbol's lines from localStorage.
fn load_lines(sym: &str) {
    let mut out = Vec::new();
    if let Some(text) = crate::store::ls_get_key(&format!("stock.lines.{sym}")) {
        let json = js::get(&js::global(), "JSON");
        let v = js::call(&json, "parse", &[JsValue::from_str(&text)]);
        if let Some(arr) = v.dyn_ref::<js_sys::Array>() {
            for i in 0..arr.length() {
                let e = arr.get(i);
                let id = js::get_num(&e, "id") as i64;
                let pv = js::get(&e, "points");
                let mut pts = Vec::new();
                if let Some(pa) = pv.dyn_ref::<js_sys::Array>() {
                    for j in 0..pa.length() {
                        let p = pa.get(j);
                        pts.push((js::get_num(&p, "t"), js::get_num(&p, "price")));
                    }
                }
                out.push(Line { id, pts });
            }
        }
    }
    LINES.with(|l| *l.borrow_mut() = out);
}
fn persist_lines() {
    let sym = title_sym();
    if sym.is_empty() {
        return;
    }
    let lines = LINES.with(|l| l.borrow().clone());
    let mut s = String::from("[");
    for (i, ln) in lines.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{{\"id\":{},\"points\":[", ln.id));
        for (j, (t, p)) in ln.pts.iter().enumerate() {
            if j > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"t\":{},\"price\":{}}}", t, p));
        }
        s.push_str("]}");
    }
    s.push(']');
    crate::store::ls_set_key(&format!("stock.lines.{sym}"), &s);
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
        if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
            handle_move(&ev);
        } else if PAN.with(|p| p.borrow().axis != PanAxis::None) {
            pan_move(&ev);
        } else {
            range_move(&ev);
        }
        JsValue::UNDEFINED
    });
    let up = js::fn1(|ev: JsValue| {
        if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
            handle_up();
        } else if PAN.with(|p| p.borrow().axis != PanAxis::None) {
            pan_up(&ev);
        } else {
            range_up(&ev);
        }
        JsValue::UNDEFINED
    });
    let key = js::fn1(|ev: JsValue| {
        range_key(&ev);
        JsValue::UNDEFINED
    });
    let pmove = js::fn1(|ev: JsValue| {
        on_pointer_move(&ev);
        JsValue::UNDEFINED
    });
    let pup = js::fn1(|ev: JsValue| {
        on_pointer_end(&ev, false);
        JsValue::UNDEFINED
    });
    let pcancel = js::fn1(|ev: JsValue| {
        on_pointer_end(&ev, true);
        JsValue::UNDEFINED
    });

    let g = js::global();
    let opts = js::obj();
    js::set_bool(&opts, "passive", false);
    let opts: JsValue = opts.into();
    for (prop, ty, closure) in [
        ("__STOCK_RANGE_MOVE__", "mousemove", &mv),
        ("__STOCK_RANGE_UP__", "mouseup", &up),
        ("__STOCK_RANGE_KEY__", "keydown", &key),
        ("__STOCK_PTR_MOVE__", "pointermove", &pmove),
        ("__STOCK_PTR_UP__", "pointerup", &pup),
        ("__STOCK_PTR_CANCEL__", "pointercancel", &pcancel),
    ] {
        let old = js::get(&g, prop);
        if !js::is_missing(&old) {
            let _ = js::call(&g, "removeEventListener", &[JsValue::from_str(ty), old]);
        }
        let _ = js::call(
            &g,
            "addEventListener",
            &[JsValue::from_str(ty), closure.clone(), opts.clone()],
        );
        js::set(&g, prop, closure);
    }

    RANGE_HANDLERS.with(|h| {
        let mut h = h.borrow_mut();
        h.push(mv);
        h.push(up);
        h.push(key);
        h.push(pmove);
        h.push(pup);
        h.push(pcancel);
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

/// Window keydown: Alt+R resets the chart scales (time back to the full
/// window, price re-fit to it); ESC cancels an in-progress measurement —
/// a held drag or an armed rectangle.
fn range_key(ev: &JsValue) {
    let key = js::get_str(ev, "key");
    // hotkeys are inert while typing in a field
    let tag = js::get_str(&js::get(ev, "target"), "tagName");
    if tag == "INPUT" || tag == "TEXTAREA" {
        return;
    }
    if key == "l" || key == "L" {
        toggle_line_tool();
        return;
    }
    if key == "Delete" && SELECTED.with(|s| s.get()) != 0 {
        let id = SELECTED.with(|s| s.get());
        SELECTED.with(|s| s.set(0));
        delete_line(id);
        return;
    }
    if LINE_TOOL.with(|t| t.get()) && key == "Escape" {
        DRAFT.with(|d| d.borrow_mut().clear());
        update_line_preview();
        return;
    }
    if js::get_bool(ev, "altKey") && (key == "r" || key == "R") {
        let _ = js::call(ev, "preventDefault", &[]);
        if let Some(plot) = PLOT.with(|p| p.borrow().clone()) {
            if !plot.cs.is_empty() {
                reset_view(&plot.cs);
                persist_view();
                repaint();
            }
        }
        return;
    }
    if key == "Escape"
        && RANGE.with(|r| matches!(r.borrow().state, RState::Drag | RState::Armed))
    {
        reset_range();
    }
}

/// Client coords → viewBox coords, unclamped — the axis-pan, wheel and
/// touch handlers need the raw position (the margins are valid drag
/// targets).
fn client_to_view(cx: f64, cy: f64) -> Option<(f64, f64)> {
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
    let x = (cx - js::get_num(&rect, "left") - ox) / scale;
    let y = (cy - js::get_num(&rect, "top") - oy) / scale;
    Some((x, y))
}

/// Client coords from a mouse/pointer event → viewBox coords, unclamped.
fn view_xy_raw(ev: &JsValue) -> Option<(f64, f64)> {
    client_to_view(
        js::get_num(ev, "clientX"),
        js::get_num(ev, "clientY"),
    )
}

/// Client coords → viewBox coords, clamped to the plot area.
fn view_xy(ev: &JsValue) -> Option<(f64, f64)> {
    let H = chart_h();
    let (x, y) = view_xy_raw(ev)?;
    Some((x.clamp(ML, W - MR), y.clamp(MT, H - MB)))
}

// ── touch / pen gestures ──────────────────────────────────────────────────
//
// Pointer events (not mouse/touch pairs) with pointer capture on the
// persistent `[data-chart]` div: repaint() swaps the <svg>, and capture
// keeps move/up events flowing to div → window after that swap. One
// finger pans (or drags an axis to zoom, mirroring the mouse); two
// fingers pinch-zoom the time axis around their midpoint. Mouse events
// stay on the existing path; pointerType "mouse" is ignored here.

fn is_touch_pointer(ev: &JsValue) -> bool {
    let ty = js::get_str(ev, "pointerType");
    ty != "mouse"
}

/// Remember/update a pointer in the active touch list.
fn touch_put(id: f64, x: f64, y: f64) -> usize {
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(p) = t.pts.iter_mut().find(|p| p.id == id) {
            p.x = x;
            p.y = y;
        } else {
            t.pts.push(TouchPoint { id, x, y });
        }
        t.pts.len()
    })
}

fn touch_remove(id: f64) -> (usize, Option<TouchPoint>) {
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        t.pts.retain(|p| p.id != id);
        (t.pts.len(), t.pts.first().copied())
    })
}

fn touch_two_client() -> Option<((f64, f64), (f64, f64))> {
    TOUCH.with(|t| {
        let t = t.borrow();
        if t.pts.len() < 2 {
            return None;
        }
        let a = t.pts[0];
        let b = t.pts[1];
        Some(((a.x, a.y), (b.x, b.y)))
    })
}

fn on_pointer_down(ev: &JsValue) {
    if !is_touch_pointer(ev) {
        return;
    }
    let _ = js::call(ev, "preventDefault", &[]);
    let id = js::get_num(ev, "pointerId");
    let cx = js::get_num(ev, "clientX");
    let cy = js::get_num(ev, "clientY");
    if let Some(div) = js::query("[data-chart]") {
        let _ = js::call(&div, "setPointerCapture", &[JsValue::from_f64(id)]);
    }
    let len = touch_put(id, cx, cy);
    if len >= 2 {
        let already = TOUCH.with(|t| t.borrow().mode == TouchMode::Pinch);
        if !already {
            cancel_single_gesture();
            start_pinch();
        }
    } else if len == 1 {
        start_single_client(cx, cy);
    }
}

/// Drop an in-progress single-finger drag without treating it as a tap
/// (used when the second finger of a pinch lands).
fn cancel_single_gesture() {
    if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
        handle_up();
    } else {
        let (axis, panned, line) = PAN.with(|p| {
            let p = p.borrow();
            (p.axis, p.panned, p.line)
        });
        if axis != PanAxis::None {
            PAN.with(|p| p.borrow_mut().axis = PanAxis::None);
            if axis == PanAxis::Body && line > 0 && panned {
                persist_lines();
            } else if panned || axis != PanAxis::Body {
                persist_view();
            }
            DRAG_PTS.with(|d| d.borrow_mut().clear());
        }
    }
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        t.line_tap = false;
        t.moved = false;
        t.pinch = None;
    });
    on_leave();
}

fn start_single_client(cx: f64, cy: f64) {
    let Some((x, y)) = client_to_view(cx, cy) else {
        return;
    };
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        t.mode = TouchMode::Drag;
        t.sx = cx;
        t.sy = cy;
        t.moved = false;
        t.line_tap = false;
        t.pinch = None;
    });
    let H = chart_h();
    if y > H - MB {
        start_pan_at(PanAxis::X, x, y);
        return;
    }
    if x > W - MR {
        start_pan_at(PanAxis::Y, x, y);
        return;
    }
    if LINE_TOOL.with(|t| t.get()) {
        TOUCH.with(|t| t.borrow_mut().line_tap = true);
        CURSOR.with(|c| c.set((x.clamp(ML, W - MR), y.clamp(MT, H - MB))));
        return;
    }
    if let Some((id, idx)) = handle_hit(x, y) {
        DRAG_HANDLE.with(|d| d.set((id, idx)));
        on_leave();
        wire_range();
        return;
    }
    start_pan_at(PanAxis::Body, x, y);
}

fn start_pinch() {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let Some((a, b)) = touch_two_client() else {
        return;
    };
    let Some((x0, y0)) = client_to_view(a.0, a.1) else {
        return;
    };
    let Some((x1, y1)) = client_to_view(b.0, b.1) else {
        return;
    };
    let d0 = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt().max(1.0);
    let mx0 = (x0 + x1) / 2.0;
    let my0 = (y0 + y1) / 2.0;
    let v0 = current_view(&plot.cs);
    let step0 = view_step(&v0);
    let anchor = v0.offset + (mx0 - ML) / step0;
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        t.mode = TouchMode::Pinch;
        t.moved = true;
        t.line_tap = false;
        t.pinch = Some(Pinch { v0, d0, anchor, my0 });
    });
    on_leave();
}

fn pinch_move() {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let n = plot.cs.len();
    if n == 0 {
        return;
    }
    let Some(pinch) = TOUCH.with(|t| t.borrow().pinch) else {
        return;
    };
    let Some((a, b)) = touch_two_client() else {
        return;
    };
    let Some((x0, y0)) = client_to_view(a.0, a.1) else {
        return;
    };
    let Some((x1, y1)) = client_to_view(b.0, b.1) else {
        return;
    };
    let d = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt().max(1.0);
    let mx = (x0 + x1) / 2.0;
    let my = (y0 + y1) / 2.0;
    // fingers apart (d > d0) → fewer visible bars (zoom in)
    let new_count = clamp_count(pinch.v0.count * pinch.d0 / d, n as f64);
    let step = (W - ML - MR) / new_count.max(1.0);
    let offset = pinch.anchor - (mx - ML) / step;
    let mut plo = pinch.v0.plo;
    let mut phi = pinch.v0.phi;
    if !PRICE_AUTO.with(|a| a.get()) {
        let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
        let span = (phi - plo).max(f64::EPSILON);
        let dprice = (my - pinch.my0) * span / ph_price;
        plo += dprice;
        phi += dprice;
    }
    let view = View { offset, count: new_count, plo, phi };
    let v = apply_auto_price(&plot.cs, clamp_view(&view, n));
    set_view(v);
    repaint();
}

fn on_pointer_move(ev: &JsValue) {
    if !is_touch_pointer(ev) {
        return;
    }
    let id = js::get_num(ev, "pointerId");
    let cx = js::get_num(ev, "clientX");
    let cy = js::get_num(ev, "clientY");
    let (tracked, mode, len) = TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        let Some(p) = t.pts.iter_mut().find(|p| p.id == id) else {
            return (false, TouchMode::None, 0);
        };
        p.x = cx;
        p.y = cy;
        if t.mode == TouchMode::Drag {
            let dx = cx - t.sx;
            let dy = cy - t.sy;
            if dx * dx + dy * dy > 36.0 {
                t.moved = true;
            }
        }
        (true, t.mode, t.pts.len())
    });
    if !tracked {
        return;
    }
    let _ = js::call(ev, "preventDefault", &[]);
    if mode == TouchMode::Pinch {
        if len >= 2 {
            pinch_move();
        }
        return;
    }
    if mode == TouchMode::Drag {
        if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
            handle_move(ev);
            return;
        }
        let (axis, line_tap) = TOUCH.with(|t| {
            let t = t.borrow();
            (PAN.with(|p| p.borrow().axis), t.line_tap)
        });
        if axis != PanAxis::None {
            if let Some((x, y)) = view_xy_raw(ev) {
                pan_move_at(x, y);
            }
        } else if line_tap {
            if let Some((x, y)) = view_xy_raw(ev) {
                let H = chart_h();
                CURSOR.with(|c| {
                    c.set((x.clamp(ML, W - MR), y.clamp(MT, H - MB)))
                });
                update_line_preview();
            }
        }
    }
}

fn on_pointer_end(ev: &JsValue, cancelled: bool) {
    if !is_touch_pointer(ev) {
        return;
    }
    let id = js::get_num(ev, "pointerId");
    let cx = js::get_num(ev, "clientX");
    let cy = js::get_num(ev, "clientY");
    TOUCH.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(p) = t.pts.iter_mut().find(|p| p.id == id) {
            p.x = cx;
            p.y = cy;
            if t.mode == TouchMode::Drag {
                let dx = cx - t.sx;
                let dy = cy - t.sy;
                if dx * dx + dy * dy > 36.0 {
                    t.moved = true;
                }
            }
        }
    });
    if cancelled {
        touch_remove(id);
        cancel_single_gesture();
        TOUCH.with(|t| {
            let mut t = t.borrow_mut();
            t.mode = TouchMode::None;
            t.pinch = None;
            t.pts.clear();
        });
        return;
    }
    let (len, remaining) = touch_remove(id);
    let mode = TOUCH.with(|t| t.borrow().mode);
    if len == 0 {
        if mode == TouchMode::Pinch {
            TOUCH.with(|t| {
                let mut t = t.borrow_mut();
                t.mode = TouchMode::None;
                t.pinch = None;
                t.moved = false;
            });
            persist_view();
        } else if mode == TouchMode::Drag {
            finish_single(ev);
            TOUCH.with(|t| {
                let mut t = t.borrow_mut();
                t.mode = TouchMode::None;
                t.line_tap = false;
                t.moved = false;
            });
        }
    } else if len == 1 && mode == TouchMode::Pinch {
        // one finger lifted out of a pinch: continue as a pan
        persist_view();
        TOUCH.with(|t| {
            let mut t = t.borrow_mut();
            t.mode = TouchMode::None;
            t.pinch = None;
            t.moved = false;
        });
        if let Some(p) = remaining {
            start_single_client(p.x, p.y);
        }
    }
}

fn finish_single(ev: &JsValue) {
    let (line_tap, moved, sx, sy) = TOUCH.with(|t| {
        let t = t.borrow();
        (t.line_tap, t.moved, t.sx, t.sy)
    });
    if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
        handle_up();
        return;
    }
    if line_tap {
        if !moved {
            if let Some((x, y)) = client_to_view(sx, sy) {
                let H = chart_h();
                if x >= ML && x <= W - MR && y >= MT && y <= H - MB {
                    let len = DRAFT.with(|d| d.borrow().len());
                    SHIFT.with(|s| s.set(false));
                    CURSOR.with(|c| c.set((x, y)));
                    add_line_point(x, y);
                    if len >= 1 {
                        finish_line();
                    }
                }
            }
        }
        return;
    }
    let (axis, panned) = PAN.with(|p| {
        let p = p.borrow();
        (p.axis, p.panned)
    });
    if axis != PanAxis::None {
        pan_up(ev);
        if axis == PanAxis::Body && !panned && !moved {
            on_move_client(sx, sy, false);
        }
    }
}

/// SVG mousedown: SHIFT+LMB starts a measurement at the click point; a
/// plain LMB settles an armed rectangle, and otherwise clears whatever
/// is on the chart — a settled rectangle, or a drag orphaned by a lost
/// mouseup.
fn on_down(ev: &JsValue) {
    if js::get_num(ev, "button") != 0.0 {
        return;
    }
    // axis drags: the bottom time scale zooms bar spacing, the right
    // price scale zooms the price range. Checked before the range tool so
    // a drag that starts on an axis never measures.
    let H = chart_h();
    if let Some((x, y)) = view_xy_raw(ev) {
        if y > H - MB {
            start_pan(PanAxis::X, x, y, ev);
            return;
        }
        if x > W - MR {
            start_pan(PanAxis::Y, x, y, ev);
            return;
        }
        if LINE_TOOL.with(|t| t.get()) {
            // line tool: first click sets the anchor, second commits the
            // single segment (shift does not start a rect while armed)
            let _ = js::call(ev, "preventDefault", &[]);
            SHIFT.with(|s| s.set(js::get_bool(ev, "shiftKey")));
            let len = DRAFT.with(|d| d.borrow().len());
            add_line_point(x, y);
            if len >= 1 {
                finish_line();
            }
            return;
        }
        if !js::get_bool(ev, "shiftKey") {
            // a selected line's handle under the cursor: drag the point
            if let Some((id, idx)) = handle_hit(x, y) {
                let _ = js::call(ev, "preventDefault", &[]);
                DRAG_HANDLE.with(|d| d.set((id, idx)));
                on_leave();
                wire_range();
                return;
            }
            // plain LMB in the plot: a candidate pan; a click with no
            // movement settles/clears the range tool on mouseup
            start_pan(PanAxis::Body, x, y, ev);
            return;
        }
        // shift+LMB: range measurement; drop any line selection first
        if SELECTED.with(|s| s.get()) != 0 {
            SELECTED.with(|s| s.set(0));
            repaint();
        }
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
}

/// Begin an axis drag: snapshot the view, remember the grab point, and
/// hand the cursor to the window-level drag handlers (wire_range).
fn start_pan(axis: PanAxis, x: f64, y: f64, ev: &JsValue) {
    let _ = js::call(ev, "preventDefault", &[]);
    start_pan_at(axis, x, y);
}

fn start_pan_at(axis: PanAxis, x: f64, y: f64) {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let view = current_view(&plot.cs);
    let line = if axis == PanAxis::Body {
        line_hit(x, y).unwrap_or(0)
    } else {
        0
    };
    PAN.with(|p| {
        *p.borrow_mut() = Pan {
            axis,
            sx: x,
            sy: y,
            offset: view.offset,
            count: view.count,
            plo: view.plo,
            phi: view.phi,
            panned: false,
            line,
        }
    });
    if line > 0 {
        DRAG_PTS.with(|d| {
            *d.borrow_mut() = LINES
                .with(|l| l.borrow().iter().find(|ln| ln.id == line).map(|ln| ln.pts.clone()))
                .unwrap_or_default();
        });
    }
    on_leave(); // the crosshair yields to the pan
    wire_range();
}

/// Window mousemove while an axis drag is live. X zooms the time axis
/// anchored at the right edge (bar spacing scales with the distance from
/// it — drag left = farther = zoom in); Y zooms the price range around
/// its centre (drag down = shrink, up = expand) and switches the price
/// scale to manual. Both work off the drag-start snapshot.
fn pan_move(ev: &JsValue) {
    let Some((x, y)) = view_xy_raw(ev) else {
        return;
    };
    pan_move_at(x, y);
}

fn pan_move_at(x: f64, y: f64) {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let n = plot.cs.len();
    if n == 0 {
        return;
    }
    let (axis, sx, sy, offset, count, plo, phi, panned, line) = PAN.with(|p| {
        let p = p.borrow();
        (
            p.axis,
            p.sx,
            p.sy,
            p.offset,
            p.count,
            p.plo,
            p.phi,
            p.panned,
            p.line,
        )
    });
    if axis == PanAxis::None {
        return;
    }
    let view = if axis == PanAxis::X {
        // time zoom anchored at the right edge: barSpacing scales with the
        // distance from it, so count scales inversely (t / i)
        let pw = W - ML - MR;
        let t = ((W - MR) - x).clamp(0.0, pw);
        let i = ((W - MR) - sx).clamp(0.0, pw);
        let new_count = if i > 1e-6 {
            clamp_count(count * i / t.max(1e-6), n as f64)
        } else {
            count
        };
        View {
            offset: (offset + count) - new_count, // right edge stays
            count: new_count,
            plo,
            phi,
        }
    } else if axis == PanAxis::Body {
        let dx = x - sx;
        let dy = y - sy;
        if !panned && dx.abs() + dy.abs() < 3.0 {
            return; // a click, not a drag — settles/clears on mouseup
        }
        PAN.with(|p| p.borrow_mut().panned = true);
        if line > 0 {
            // a press on a line: move the whole segment, don't pan
            line_drag_move(line, sx, sy, x, y);
            return;
        }
        let step = (W - ML - MR) / count.max(1.0);
        let mut v = View {
            offset: offset - dx / step, // drag left reveals newer bars
            count,
            plo,
            phi,
        };
        // vertical pan only when the price scale is manual
        if !PRICE_AUTO.with(|a| a.get()) {
            let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
            let d = dy * (phi - plo) / ph_price;
            v.plo += d;
            v.phi += d;
        }
        v
    } else {
        // price zoom around the centre: the ratio of the grab point to the
        // cursor (both measured from the bottom, 20% padding) scales the
        // half-range — drag down expands, up shrinks
        let h = (chart_h() - MT - MB) * VOL_FRAC;
        let grab = h - (sy - MT);
        let cur = (h - (y - MT)).max(0.0);
        let pad = 0.2 * (h - 1.0);
        let t = ((grab + pad) / (cur + pad)).max(0.1);
        let centre = (plo + phi) / 2.0;
        let half = (phi - plo) / 2.0 * t;
        View {
            offset,
            count,
            plo: centre - half,
            phi: centre + half,
        }
    };
    if axis == PanAxis::Y {
        PRICE_AUTO.with(|a| a.set(false));
    }
    let view = apply_auto_price(&plot.cs, clamp_view(&view, n));
    set_view(view);
    repaint();
}

/// Window mouseup: end the pan. A Body press that never moved was a
/// click — settle an armed rectangle or clear a settled one.
fn pan_up(_ev: &JsValue) {
    let (axis, panned, sx, sy, line) = PAN.with(|p| {
        let p = p.borrow();
        (p.axis, p.panned, p.sx, p.sy, p.line)
    });
    PAN.with(|p| p.borrow_mut().axis = PanAxis::None);
    if axis == PanAxis::Body && !panned {
        // while the rect tool is up, a click settles/clears it and never
        // selects a line; only an idle chart selects
        if RANGE.with(|r| r.borrow().state != RState::Idle) {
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
            } else {
                reset_range();
            }
        } else {
            let hit = line_hit(sx, sy);
            let prev = SELECTED.with(|s| s.get());
            SELECTED.with(|s| s.set(hit.unwrap_or(0)));
            if hit.is_some() || prev != 0 {
                repaint();
            }
        }
    } else if axis == PanAxis::Body && line > 0 {
        // a dragged line: persist the moved points
        persist_lines();
    }
    // a pan/zoom that moved the view: persist it for this symbol
    persist_view();
}

/// Translate the dragged line by the grab-to-cursor delta (viewBox px),
/// moving every point rigidly with the cursor.
fn line_drag_move(line: i64, sx: f64, sy: f64, x: f64, y: f64) {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let dx = x - sx;
    let dy = y - sy;
    let pts = DRAG_PTS
        .with(|p| p.borrow().clone())
        .iter()
        .map(|(t, p)| {
            let px = ML + step * (time_to_index(&plot.cs, *t) - view.offset) + step / 2.0;
            let py = MT + (view.phi - *p) / span * ph_price;
            (
                index_to_time(&plot.cs, view.offset + (px + dx - ML) / step - 0.5),
                view.phi - (py + dy - MT) / ph_price * span,
            )
        })
        .collect::<Vec<_>>();
    LINES.with(|l| {
        let mut l = l.borrow_mut();
        if let Some(ln) = l.iter_mut().find(|ln| ln.id == line) {
            ln.pts = pts;
        }
    });
    repaint();
}

/// The id of the line whose segment passes within a few px of (x, y).
fn line_hit(x: f64, y: f64) -> Option<i64> {
    let plot = PLOT.with(|p| p.borrow().clone())?;
    if plot.cs.is_empty() {
        return None;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let px = |t: f64| ML + step * (time_to_index(&plot.cs, t) - view.offset) + step / 2.0;
    let py = |p: f64| MT + (view.phi - p) / span * ph_price;
    let lines = LINES.with(|l| l.borrow().clone());
    for ln in &lines {
        for w in ln.pts.windows(2) {
            if seg_dist(x, y, px(w[0].0), py(w[0].1), px(w[1].0), py(w[1].1)) < 6.0 {
                return Some(ln.id);
            }
        }
    }
    None
}

/// Distance from (px,py) to the segment (x1,y1)-(x2,y2).
fn seg_dist(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-9 {
        return ((px - x1).powi(2) + (py - y1).powi(2)).sqrt();
    }
    let t = (((px - x1) * dx + (py - y1) * dy) / len2).clamp(0.0, 1.0);
    let cx = x1 + t * dx;
    let cy = y1 + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Remove a line from the chart and the server.
fn delete_line(id: i64) {
    LINES.with(|l| l.borrow_mut().retain(|ln| ln.id != id));
    persist_lines();
    repaint();
}

/// The (line id, point index) of the selected line's handle under (x, y).
fn handle_hit(x: f64, y: f64) -> Option<(i64, usize)> {
    let sel = SELECTED.with(|s| s.get());
    if sel == 0 {
        return None;
    }
    let plot = PLOT.with(|p| p.borrow().clone())?;
    if plot.cs.is_empty() {
        return None;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let px = |t: f64| ML + step * (time_to_index(&plot.cs, t) - view.offset) + step / 2.0;
    let py = |p: f64| MT + (view.phi - p) / span * ph_price;
    let lines = LINES.with(|l| l.borrow().clone());
    let ln = lines.iter().find(|l| l.id == sel)?;
    for (i, (t, p)) in ln.pts.iter().enumerate() {
        let dx = x - px(*t);
        let dy = y - py(*p);
        if (dx * dx + dy * dy).sqrt() < 6.0 {
            return Some((sel, i));
        }
    }
    None
}

/// Window mousemove while dragging a handle: move that point to the cursor.
fn handle_move(ev: &JsValue) {
    let Some((x, y)) = view_xy_raw(ev) else {
        return;
    };
    let (id, idx) = DRAG_HANDLE.with(|d| d.get());
    if id < 0 {
        return;
    }
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    let ph_price = (chart_h() - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    // with Shift held, snap the dragged handle to 45° from the segment's
    // other point (the fixed end)
    let (x, y) = if js::get_bool(ev, "shiftKey") {
        let anchor = LINES.with(|l| {
            l.borrow()
                .iter()
                .find(|ln| ln.id == id)
                .and_then(|ln| ln.pts.get(if idx == 0 { 1 } else { 0 }).copied())
        });
        match anchor {
            Some((t0, p0)) => snap_45(&plot.cs, &view, step, ph_price, span, t0, p0, x, y),
            None => (x, y),
        }
    } else {
        (x, y)
    };
    let t = index_to_time(&plot.cs, view.offset + (x - ML) / step - 0.5);
    let price = view.phi - (y - MT) / ph_price * span;
    LINES.with(|l| {
        let mut l = l.borrow_mut();
        if let Some(ln) = l.iter_mut().find(|ln| ln.id == id) {
            if let Some(pt) = ln.pts.get_mut(idx) {
                *pt = (t, price);
            }
        }
    });
    repaint();
}

/// Window mouseup: end the handle drag and persist the moved point.
fn handle_up() {
    let (id, _) = DRAG_HANDLE.with(|d| {
        let v = d.get();
        d.set((-1, 0));
        v
    });
    if id < 0 {
        return;
    }
    persist_lines();
}

/// Wheel over the chart. Vertical delta zooms the time axis: the right
/// edge stays by default, holding Ctrl/Cmd pins the candle under the
/// cursor. Horizontal delta (trackpad two-finger) pans time. The price
/// window re-fits to the visible candles while auto-scale is on.
fn on_wheel(ev: &JsValue) {
    let _ = js::call(ev, "preventDefault", &[]);
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let n = plot.cs.len();
    if n == 0 {
        return;
    }
    let mut v = current_view(&plot.cs);
    let dy = js::get_num(ev, "deltaY");
    let dx = js::get_num(ev, "deltaX");
    if dy != 0.0 {
        let step = view_step(&v);
        // deltaY is ~±100 per mouse notch; the exponent keeps the zoom
        // smooth across mouse / trackpad deltas
        let factor = 1.12_f64.powf((dy / 100.0).clamp(-4.0, 4.0));
        let count = clamp_count(v.count * factor, n as f64);
        let offset = if js::get_bool(ev, "ctrlKey") {
            // anchor on the cursor: the candle under it stays put
            let Some((x, _)) = view_xy_raw(ev) else {
                return;
            };
            let ci = v.offset + (x - ML) / step - 0.5;
            let step2 = (W - ML - MR) / count.max(1.0);
            ci - (x - ML) / step2 + 0.5
        } else {
            // right edge stays: the rightmost visible candle keeps its place
            v.offset + v.count - count
        };
        v.offset = offset;
        v.count = count;
    }
    if dx != 0.0 {
        // trackpad two-finger horizontal scroll pans time
        v.offset -= dx * 0.1;
    }
    let v = apply_auto_price(&plot.cs, clamp_view(&v, n));
    set_view(v);
    persist_view();
    repaint();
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
    let view = current_view(&plot.cs);
    if n == 0 || !(view.phi > view.plo) {
        return;
    }

    let ph_price = (H - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let price_of = |yy: f64| view.phi - (yy - MT) / ph_price * span;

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
    let step = view_step(&view);
    let (bars, days, vol_m) = {
        let i0 = ((view.offset + (rx - ML) / step).floor() as i64).clamp(0, n as i64 - 1);
        let i1 = ((view.offset + (rx + rw - ML - 1e-9) / step).floor() as i64)
            .clamp(0, n as i64 - 1);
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
        let fi = (view.offset + (x - ML - step / 2.0) / step).clamp(0.0, (n - 1) as f64);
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
/// Painted against `view` — the visible candle window and price window —
/// so zoom/pan is just a repaint with a new view.
fn build_svg(cs: &[Candle], view: View) -> String {
    CHART_H.with(|c| c.set(panel_h()));
    let H = chart_h();
    let n = cs.len();

    let pw = W - ML - MR;
    let ph = H - MT - MB;
    // the price scale owns the top of the plot; the bottom band is volume
    let ph_price = ph * VOL_FRAC;
    let step = view_step(&view);
    let bw = (step * 0.62).max(1.5);
    let y = |p: f64| view.price_y(p, ph_price);
    let x_of = |i: f64| ML + step * (i - view.offset) + step / 2.0;

    // visible candle window [i0, i1); edge candles that overhang the
    // margins are clipped by the plot clipPath below
    let (i0, i1) = visible_range(cs, &view);

    let mut s = String::with_capacity(2048 + (i1 - i0) * 170);
    s.push_str(&format!(
        "<svg class=\"cc\" viewBox=\"0 0 {W} {H}\" preserveAspectRatio=\"xMidYMid meet\" role=\"img\" aria-label=\"daily candles\">\
         <defs><clipPath id=\"cc-plot\"><rect x=\"{ML}\" y=\"{MT}\" width=\"{pw:.1}\" height=\"{ph:.1}\"/></clipPath></defs>"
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

    // horizontal grid + price labels (5 divisions of the visible window)
    for i in 0..=4 {
        let p = view.plo + (view.phi - view.plo) * i as f64 / 4.0;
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

    // The price histogram stays behind candles, drawings and the crosshair.
    s.push_str("<g class=\"cc-vrvp\">");
    vrvp::draw(&mut s, &cs[i0..i1], view, ph_price);
    s.push_str("</g>");

    // Daily moving averages are mapped onto the current candle timestamps.
    MA.with(|m| {
        let averages = m.borrow();
        for (column, color, label) in [(1, "#26a69a", "50 day MA"), (2, "#f2c94c", "200 day MA")] {
            let mut points = Vec::new();
            for i in i0.saturating_sub(1)..(i1 + 1).min(n) {
                let (ma50, ma200) = average_at(&averages.1, cs[i].t);
                if let Some(value) = if column == 1 { ma50 } else { ma200 } {
                    points.push(format!("{:.1},{:.1}", x_of(i as f64), y(value)));
                }
            }
            if !points.is_empty() {
                s.push_str(&format!("<polyline clip-path=\"url(#cc-plot)\" aria-label=\"{label}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"1.5\" points=\"{}\"/>", points.join(" ")));
            }
        }
    });

    // candles: wick line + body rect, green up / red down. The last
    // candle carries a -last marker so tick_last finds it even when the
    // view has moved off it.
    s.push_str("<g clip-path=\"url(#cc-plot)\">");
    for i in i0..i1 {
        let c = &cs[i];
        let x = x_of(i as f64);
        let cls = if c.c >= c.o { "cc-up" } else { "cc-dn" };
        let lastw = if i == n - 1 { " cc-w-last" } else { "" };
        let lastb = if i == n - 1 { " cc-b-last" } else { "" };
        let yo = y(c.o);
        let yc = y(c.c);
        let top = yo.min(yc);
        let hgt = (yo - yc).abs().max(1.0);
        s.push_str(&format!(
            "<line class=\"cc-w {cls}{lastw}\" x1=\"{x:.1}\" y1=\"{yh:.1}\" x2=\"{x:.1}\" y2=\"{yl:.1}\"/>",
            yh = y(c.h),
            yl = y(c.l)
        ));
        s.push_str(&format!(
            "<rect class=\"cc-b {cls}{lastb}\" x=\"{xw:.1}\" y=\"{ty:.1}\" width=\"{w:.1}\" height=\"{h:.1}\"/>",
            xw = x - bw / 2.0,
            ty = top,
            w = bw,
            h = hgt
        ));
    }
    s.push_str("</g>");

    // user-drawn lines, re-projected through the current view so they stay
    // glued to the same bars/prices across zoom / pan / interval
    let lines = LINES.with(|l| l.borrow().clone());
    if !lines.is_empty() {
        s.push_str("<g clip-path=\"url(#cc-plot)\">");
        for ln in &lines {
            let pts = ln
                .pts
                .iter()
                .map(|(t, p)| format!("{:.1},{:.1}", x_of(time_to_index(cs, *t)), y(*p)))
                .collect::<Vec<_>>()
                .join(" ");
            s.push_str(&format!("<polyline class=\"cc-line\" points=\"{pts}\"/>"));
        }
        // selection handles at each end of the selected line, clipped with
        // the lines so they never spill over the axes
        let sel = SELECTED.with(|s| s.get());
        if sel != 0 {
            if let Some(ln) = lines.iter().find(|l| l.id == sel) {
                for (t, p) in &ln.pts {
                    s.push_str(&format!(
                        "<circle class=\"cc-line-handle\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"3.5\"/>",
                        x_of(time_to_index(cs, *t)),
                        y(*p)
                    ));
                }
            }
        }
        s.push_str("</g>");
    }

    // last close: dotted line plus its exact value in an axis chip, the
    // same treatment the crosshair gives its lines
    let yl = y(cs[n - 1].c).clamp(MT, MT + ph_price);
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

    // volume bars along the bottom band, tinted by the candle's direction,
    // scaled to the visible window's max
    let vol_top = MT + ph_price + 3.0;
    let vol_h = (H - MB) - vol_top;
    let vmax = cs[i0..i1].iter().map(|c| c.v).fold(0.0, f64::max);
    if vmax > 0.0 {
        s.push_str("<g clip-path=\"url(#cc-plot)\">");
        for i in i0..i1 {
            let c = &cs[i];
            let x = x_of(i as f64);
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
        s.push_str("</g>");
    }

    // date labels, ~6 evenly spaced across the full plot width; the date at
    // each position is interpolated from the view, so the axis always fills
    // the width and only the dates change with zoom/pan
    let yb = H - 10.0;
    let t0 = index_to_time(cs, view.offset) as i64;
    let t1 = index_to_time(cs, view.offset + view.count) as i64;
    if t1 - t0 < 3 * 86_400 {
        // under ~3 days: hour ticks, day numbers at the boundaries
        let span_h = ((t1 - t0) / 3600).max(1);
        let step_h = if span_h <= 8 {
            1
        } else if span_h <= 16 {
            2
        } else if span_h <= 32 {
            3
        } else if span_h <= 72 {
            6
        } else {
            12
        };
        let step_s = step_h * 3600;
        let x_of_t = |t: i64| ML + pw * ((t - t0) as f64) / ((t1 - t0) as f64).max(1.0);
        // ticks live where the candles do; past the last bar there is no
        // time to mark
        let t_end = t1.min(cs[n - 1].t);
        // day numbers at each midnight in the window
        let mut midnights: Vec<i64> = Vec::new();
        let mut mm = (t0.div_euclid(86_400) + 1) * 86_400;
        while mm <= t_end {
            midnights.push(mm);
            mm += 86_400;
        }
        for &m in &midnights {
            let x = x_of_t(m);
            if x >= ML && x <= W - MR {
                let (_, _, d) = civil_from_days(m.div_euclid(86_400));
                s.push_str(&format!(
                    "<text class=\"cc-lbl\" x=\"{x:.1}\" y=\"{yb:.1}\" text-anchor=\"middle\">{d}</text>"
                ));
            }
        }
        // hour ticks between, skipping any hugging a midnight
        let mut t = (t0.div_euclid(3600) + 1) * 3600;
        while t <= t_end {
            if !midnights.iter().any(|&m| (t - m).abs() < step_s / 2) {
                let x = x_of_t(t);
                if x >= ML && x <= W - MR {
                    let hh = (t % 86_400) / 3600;
                    s.push_str(&format!(
                        "<text class=\"cc-lbl\" x=\"{x:.1}\" y=\"{yb:.1}\" text-anchor=\"middle\">{hh:02}:00</text>"
                    ));
                }
            }
            t += step_s;
        }
    } else {
        let n_lbl = 6;
        for k in 0..n_lbl {
            let x = ML + pw * (k as f64 + 0.5) / n_lbl as f64;
            let idx = view.offset + (x - ML) / step - 0.5;
            s.push_str(&format!(
                "<text class=\"cc-lbl\" x=\"{x:.1}\" y=\"{yb:.1}\" text-anchor=\"middle\">{lab}</text>",
                lab = date_label(index_to_time(cs, idx) as i64)
            ));
        }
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

    // the in-progress line's preview (points set live by the cursor),
    // clipped like the committed lines
    s.push_str("<g clip-path=\"url(#cc-plot)\"><polyline class=\"cc-line-draft\" points=\"\"/></g>");

    s.push_str(&format!(
        "<text class=\"cc-ohlc\" x=\"{:.1}\" y=\"{:.1}\"></text>\
         <text class=\"cc-ma-readout\" x=\"{ma_x:.1}\" y=\"{ma_y:.1}\"></text>\
         <g class=\"cc-cross\" style=\"display:none\">\
         <text class=\"cc-vrvp-hover\" x=\"{profile_x}\" y=\"{profile_y}\" text-anchor=\"end\"/>\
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
        H - 13.0,
        profile_x = W - MR - 125.0,
        profile_y = MT + 2.0,
        ma_x = ML + 4.0,
        ma_y = MT + 16.0,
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

fn update_ma_readout(cross: &Cross, candle: &Candle) {
    let (ma50, ma200) = MA.with(|m| {
        let averages = m.borrow();
        average_at(&averages.1, candle.t)
    });
    let label = |value: Option<f64>| value.map(fmt::price).unwrap_or_else(|| "—".to_string());
    js::set(&cross.ma, "innerHTML", &JsValue::from_str(&format!(
        "<tspan fill=\"#26a69a\">MA 50 {}</tspan>  <tspan fill=\"#f2c94c\">MA 200 {}</tspan>",
        label(ma50), label(ma200)
    )));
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
        ma: pick(".cc-ma-readout"),
        profile: pick(".cc-vrvp-hover"),
    };
    if let Some(plot) = PLOT.with(|p| p.borrow().clone()) {
        if !plot.cs.is_empty() {
            js::set(
                &cross.ohlc,
                "innerHTML",
                &JsValue::from_str(&ohlc_text(&plot.cs, plot.cs.len() - 1)),
            );
            update_ma_readout(&cross, &plot.cs[plot.cs.len() - 1]);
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
    // wheel: zoom the time axis (Ctrl anchors on the cursor). The svg is
    // not window/document/body, so its wheel listener is non-passive and
    // preventDefault stops the page scrolling while zooming.
    let wh = js::fn1(|ev: JsValue| {
        on_wheel(&ev);
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &svg,
        "addEventListener",
        &[JsValue::from_str("wheel"), wh],
    );
    // touch/pen gestures: pointer capture lands on the persistent chart
    // container, so moves keep arriving after repaint swaps the <svg>
    let pd = js::fn1(|ev: JsValue| {
        on_pointer_down(&ev);
        JsValue::UNDEFINED
    });
    let _ = js::call(
        &svg,
        "addEventListener",
        &[JsValue::from_str("pointerdown"), pd],
    );
    wire_range();
    // re-assert the column sort on row re-renders (see sse::watch_rows)
    crate::sse::watch_rows();
    // follow the panel's size so the drawing fills it (see refit)
    watch_panel();
}

/// Redraw the cached candles at the current view (zoom / pan / reset) —
/// no refetch — and re-arm the listeners. The range tool's rectangle,
/// if any, is repositioned against the new view.
fn repaint() {
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let view = current_view(&plot.cs);
    set_html(&build_svg(&plot.cs, view));
    bind_crosshair();
    if RANGE.with(|r| r.borrow().state != RState::Idle) {
        draw_range();
    }
}

/// Rebuild the svg in place when the panel's aspect changes (window
/// resize, split drag): a stale viewBox aspect letterboxes again. The
/// cached candles are redrawn at the current view — no refetch — and the
/// listeners re-arm.
fn refit() {
    let h = panel_h();
    if (h - chart_h()).abs() < 4.0 {
        return;
    }
    if !PLOT.with(|p| p.borrow().is_some()) {
        return;
    }
    CHART_H.with(|c| c.set(h));
    repaint();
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
    let cx = js::get_num(ev, "clientX");
    let cy = js::get_num(ev, "clientY");
    on_move_client(cx, cy, js::get_bool(ev, "shiftKey"));
}

fn on_move_client(cx: f64, cy: f64, shift: bool) {
    let H = chart_h();
    // the range tool / an axis pan own the cursor while they're active
    if RANGE.with(|r| matches!(r.borrow().state, RState::Drag | RState::Armed)) {
        return;
    }
    if PAN.with(|p| p.borrow().axis != PanAxis::None) {
        return;
    }
    if DRAG_HANDLE.with(|d| d.get().0 >= 0) {
        return;
    }
    let Some(plot) = PLOT.with(|p| p.borrow().clone()) else {
        return;
    };
    let Some(cross) = CROSS.with(|c| c.borrow().clone()) else {
        return;
    };
    if plot.cs.is_empty() {
        return;
    }
    let Some((x, y)) = client_to_view(cx, cy) else {
        return;
    };
    set_chart_cursor(x, y);
    SHIFT.with(|s| s.set(shift));
    if !(x >= ML && x <= W - MR && y >= MT && y <= H - MB) {
        on_leave();
        return;
    }
    if LINE_TOOL.with(|t| t.get()) {
        // the draft preview tracks the cursor, and the crosshair keeps
        // following it too (no early return)
        CURSOR.with(|c| c.set((x, y)));
        update_line_preview();
    }

    let n = plot.cs.len();
    let view = current_view(&plot.cs);
    let step = view_step(&view);
    // the fractional candle index under the cursor, unclamped: within the
    // data the vertical line snaps to the nearest candle, beyond it (the
    // past/future empty space) it follows the cursor and the date label
    // extrapolates
    let fi = view.offset + (x - ML) / step - 0.5;
    let i = fi.round().clamp(0.0, n as f64 - 1.0) as usize;
    let beyond = fi < 0.0 || fi > (n - 1) as f64;
    let cx = if beyond {
        x
    } else {
        ML + step * (i as f64 - view.offset) + step / 2.0
    };
    let ph_price = (H - MT - MB) * VOL_FRAC;
    let span = (view.phi - view.plo).max(f64::EPSILON);
    let price = view.phi - (y - MT) / ph_price * span;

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
    vrvp::hover(&cross.profile, if y <= MT + ph_price { price } else { f64::NAN });
    js::set_attr(&cross.xbg, "x", &num(cx - 38.0));
    js::set_attr(&cross.xbg, "y", &num(H - 24.0));
    js::set_attr(&cross.xbg, "width", &num(76.0));
    js::set_attr(&cross.xbg, "height", &num(15.0));
    js::set_attr(&cross.xlab, "x", &num(cx));
    let xlab_t = if beyond {
        index_to_time(&plot.cs, fi) as i64
    } else {
        plot.cs[i].t
    };
    js::set_text(&cross.xlab, &local_label(xlab_t));
    js::set(
        &cross.ohlc,
        "innerHTML",
        &JsValue::from_str(&ohlc_text(&plot.cs, i)),
    );
    update_ma_readout(&cross, &plot.cs[i]);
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
            update_ma_readout(&cross, &plot.cs[plot.cs.len() - 1]);
        }
    }
}

/// "Sep 12" from a unix timestamp (UTC day — good enough for labels).
fn date_label(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let _ = y;
    format!("{} {d}", MONTHS[(m - 1).clamp(0, 11) as usize])
}

/// The crosshair's x label: the local calendar day plus the local clock
/// time ("Dec 6 2:26p"), read off a Date so the viewer's zone applies.
fn local_label(t: i64) -> String {
    let g = js::global();
    let ctor = js::get(&g, "Date");
    let reflect = js::get(&g, "Reflect");
    let args = js::new_array();
    js::push(&args, &JsValue::from_f64(t as f64 * 1000.0));
    let d = js::call(&reflect, "construct", &[ctor, args.into()]);
    let mo = js::call(&d, "getMonth", &[]).as_f64().unwrap_or(0.0) as usize;
    let day = js::call(&d, "getDate", &[]).as_f64().unwrap_or(0.0) as i64;
    let hr = js::call(&d, "getHours", &[]).as_f64().unwrap_or(0.0) as i64;
    let mi = js::call(&d, "getMinutes", &[]).as_f64().unwrap_or(0.0) as i64;
    let h12 = if hr % 12 == 0 { 12 } else { hr % 12 };
    let ap = if hr < 12 { "a" } else { "p" };
    format!("{} {day} {h12}:{mi:02}{ap}", MONTHS[mo.clamp(0, 11)])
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
