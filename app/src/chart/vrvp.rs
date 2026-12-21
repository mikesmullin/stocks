//! Visible Range Volume Profile. The source is OHLCV, so each candle's
//! volume is spread uniformly between its low and high.
use super::{
    chart_h, current_view, visible_range, Candle, View, CROSS, MB, ML, MR, MT, PLOT, VOL_FRAC, W,
};
use crate::store;
use rustex1_kit::js;
use std::cell::{Cell, RefCell};
use std::fmt::Write;
use wasm_bindgen::JsValue;

const ROWS: usize = 64;
const KEY: &str = "stock.chartVRVP";

thread_local! {
    static ENABLED: Cell<bool> = Cell::new(store::ls_get_key(KEY).as_deref() != Some("false"));
    static CURSOR_PRICE: Cell<f64> = const { Cell::new(f64::NAN) };
    // Keep the painted bins for the crosshair, including zero-volume gaps.
    static PROFILE: RefCell<Option<Profile>> = const { RefCell::new(None) };
}

pub(crate) fn enabled() -> bool {
    ENABLED.with(Cell::get)
}

pub(crate) fn toggle() {
    let on = !enabled();
    ENABLED.with(|v| v.set(on));
    let pressed = if on { "true" } else { "false" };
    store::ls_set_key(KEY, pressed);
    if let Some(btn) = js::query(".vrvp-btn") {
        js::set_attr(&btn, "aria-pressed", pressed);
    }
    refresh();
}

struct Profile {
    low: f64,
    high: f64,
    volume: [f64; ROWS],
    poc: usize,
    mean: f64,
}

impl Profile {
    fn calculate(cs: &[Candle]) -> Option<Self> {
        let valid = cs.iter().filter(|c| {
            c.l.is_finite() && c.h.is_finite() && c.h >= c.l && c.v.is_finite() && c.v > 0.0
        });
        let low = valid.clone().map(|c| c.l).reduce(f64::min)?;
        let high = valid.clone().map(|c| c.h).reduce(f64::max)?;
        let mut volume = [0.0; ROWS];
        // Measure overlap in row units. The very top price belongs to the
        // last row, including when a flat candle lands exactly on it.
        let position = |p: f64| {
            if high == low {
                0.0
            } else {
                (p - low) / (high - low) * ROWS as f64
            }
        };
        for c in valid {
            let a = position(c.l);
            let b = position(c.h);
            let first = (a as usize).min(ROWS - 1);
            if a == b {
                volume[first] += c.v;
                continue;
            }
            let end = (b.ceil() as usize).min(ROWS);
            for (j, bin) in volume[first..end].iter_mut().enumerate() {
                let bottom = (first + j) as f64;
                let overlap = b.min(bottom + 1.0) - a.max(bottom);
                *bin += c.v * (overlap / (b - a));
            }
        }
        let mut poc = 0;
        for i in 1..ROWS {
            if volume[i] > volume[poc] {
                poc = i;
            }
        }
        let mean = volume.iter().sum::<f64>() / if high == low { 1.0 } else { ROWS as f64 };
        Some(Self {
            low,
            high,
            volume,
            poc,
            mean,
        })
    }

    fn step(&self) -> f64 {
        (self.high - self.low) / ROWS as f64
    }

    fn price(&self, row: f64) -> f64 {
        self.low + row * self.step()
    }

    fn label(&self, row: f64) -> String {
        let price = self.price(row);
        let digits = if self.step() > 0.0 {
            (-self.step().log10()).ceil().clamp(2.0, 6.0) as usize
        } else {
            2
        };
        format!("{price:.digits$}")
    }

    fn readout(&self, price: f64) -> String {
        if !(self.low..=self.high).contains(&price) {
            return String::new();
        }
        let i = if self.high == self.low {
            0
        } else {
            (((price - self.low) / self.step()) as usize).min(ROWS - 1)
        };
        let v = self.volume[i];
        let amount = if v >= 1e9 {
            format!("{:.2}B", v / 1e9)
        } else if v >= 1e6 {
            format!("{:.2}M", v / 1e6)
        } else if v >= 1e3 {
            format!("{:.1}K", v / 1e3)
        } else {
            format!("{v:.2}")
        };
        let band = if self.high == self.low {
            self.label(0.0)
        } else {
            format!("{}–{}", self.label(i as f64), self.label((i + 1) as f64))
        };
        format!("VRVP  {band}  ·  ≈{amount}  ·  {:.2}× avg", v / self.mean)
    }

    fn bars(&self, s: &mut String, view: View, height: f64) {
        let right = W - MR;
        let max_width = (right - ML) * 0.22;
        let y = |row| view.price_y(self.price(row), height);
        let center = y(self.poc as f64 + 0.5);
        if (MT..=MT + height).contains(&center) {
            write!(s, r#"<line class="cc-vrvp-line" x1="{ML}" x2="{right}" y1="{center:.2}" y2="{center:.2}"/>"#).unwrap();
        }
        for (i, &v) in self.volume.iter().enumerate() {
            if v == 0.0 {
                continue;
            }
            let width = max_width * (v / self.volume[self.poc]);
            let (top, bottom) = if self.high == self.low {
                (center - 2.0, center + 2.0)
            } else {
                (y((i + 1) as f64), y(i as f64))
            };
            // Clip to the price band on manual y zoom, above time volume.
            let gap = ((bottom - top) * 0.16).min(1.0);
            let top = (top + gap / 2.0).max(MT);
            let h = (bottom - gap / 2.0).min(MT + height) - top;
            if h <= 0.0 {
                continue;
            }
            let cls = if i == self.poc { " cc-vrvp-poc" } else { "" };
            write!(s, r#"<rect class="cc-vrvp-bar{cls}" x="{:.2}" y="{top:.2}" width="{width:.2}" height="{h:.2}"/>"#, right - width).unwrap();
        }
    }
}

pub(super) fn draw(s: &mut String, visible: &[Candle], view: View, height: f64) {
    if !enabled() {
        PROFILE.with(|p| *p.borrow_mut() = None);
        return;
    }
    let profile = Profile::calculate(visible);
    let label = if let Some(p) = &profile {
        p.bars(s, view, height);
        format!("POC  {}", p.label(p.poc as f64 + 0.5))
    } else {
        "VRVP · No volume".to_owned()
    };
    write!(
        s,
        r#"<text class="cc-vrvp-label" x="{}" y="{}" text-anchor="end">{label}</text>"#,
        W - MR - 4.0,
        MT + 2.0
    )
    .unwrap();
    PROFILE.with(|p| *p.borrow_mut() = profile);
}

/// Update only the overlay on toggle or when a live tick extends the wick.
pub(super) fn refresh() {
    let Some(layer) = js::query(".cc-vrvp") else {
        return;
    };
    PLOT.with(|plot| {
        let plot = plot.borrow();
        let Some(plot) = plot.as_ref() else { return };
        let view = current_view(&plot.cs);
        let (start, end) = visible_range(&plot.cs, &view);
        let mut s = String::new();
        draw(
            &mut s,
            &plot.cs[start..end],
            view,
            (chart_h() - MT - MB) * VOL_FRAC,
        );
        js::set(&layer, "innerHTML", &JsValue::from_str(&s));
    });
    // A stationary crosshair can outlive a toggle or a new high/low.
    CROSS.with(|c| {
        if let Some(cross) = c.borrow().as_ref() {
            js::set_text(&cross.profile, "");
            hover(&cross.profile, CURSOR_PRICE.with(Cell::get));
        }
    });
}

pub(super) fn hover(label: &JsValue, price: f64) {
    CURSOR_PRICE.with(|v| v.set(price));
    PROFILE.with(|p| {
        if let Some(p) = p.borrow().as_ref() {
            js::set_text(label, &p.readout(price));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(l: f64, h: f64, v: f64) -> Candle {
        Candle {
            t: 0,
            o: l,
            h,
            l,
            c: h,
            v,
        }
    }

    #[test]
    fn apportions_partial_rows_and_conserves_volume() {
        // One unit per row, plus 30 spread over 1.5 rows.
        let p = Profile::calculate(&[
            candle(0.0, ROWS as f64, ROWS as f64),
            candle(2.5, 4.0, 30.0),
        ])
        .unwrap();
        assert_eq!(p.volume[2..5], [11.0, 21.0, 1.0]);
        assert_eq!(p.poc, 3);
        assert_eq!(p.price(p.poc as f64 + 0.5), 3.5);
        assert_eq!(p.volume.iter().sum::<f64>(), ROWS as f64 + 30.0);
    }

    #[test]
    fn flat_candles_at_extremes_leave_the_gap_empty() {
        let p = Profile::calculate(&[candle(5.0, 5.0, 1.0), candle(6.0, 6.0, 3.0)]).unwrap();
        assert_eq!(p.volume[0], 1.0);
        assert_eq!(p.volume[ROWS - 1], 3.0);
        assert_eq!(p.poc, ROWS - 1);
        assert_eq!(p.mean, 4.0 / ROWS as f64);
        assert!(p.readout(5.5).contains("0.00× avg"));
        assert!(p.readout(6.0).contains("≈3.00"));
        assert!(p.readout(6.1).is_empty());
    }

    #[test]
    fn single_price_has_one_full_width_bar() {
        let p = Profile::calculate(&[candle(10.0, 10.0, 100.0)]).unwrap();
        assert_eq!(p.mean, 100.0);
        let mut svg = String::new();
        p.bars(
            &mut svg,
            View {
                offset: 0.0,
                count: 1.0,
                plo: 9.0,
                phi: 11.0,
            },
            200.0,
        );
        assert_eq!(svg.matches("cc-vrvp-bar").count(), 1);
        assert!(svg.contains("cc-vrvp-poc"));
        assert!(svg.contains(&format!("width=\"{:.2}\"", (W - MR - ML) * 0.22)));
    }

    #[test]
    fn missing_or_invalid_volume_has_no_point_of_control() {
        assert!(Profile::calculate(&[]).is_none());
        assert!(Profile::calculate(&[
            candle(1.0, 2.0, 0.0),
            candle(1.0, 2.0, -1.0),
            candle(1.0, 2.0, f64::NAN),
            candle(2.0, 1.0, 10.0),
            candle(0.0, f64::INFINITY, 10.0),
        ])
        .is_none());
    }
}
