//! Tick-flash price painting — the reusable half of the quote row's
//! direct-DOM contract.
//!
//! The price cell holds one `<span>` per character. On every quote:
//! digits identical to the previous quote keep no class (they inherit
//! white); digits that moved take the colour of the move — `pc-u` green
//! for an increase, `pc-d` red for a decrease — and their text is
//! rewritten. Only characters that differ are touched, so a tick costs a
//! couple of text/class writes per row, never a rebuild of the cell.
//!
//! Used by `sse.rs` for the live board and by the storybook demo, so both
//! show the same behaviour.

use wasm_bindgen::prelude::*;

use rustex1_kit::js;

#[derive(Clone, Default)]
pub struct PriceFlash {
    /// last formatted price painted — the baseline for the flash
    prev: String,
    prev_price: f64,
    /// per character span: 0 white, 1 up, 2 down
    cls: Vec<u8>,
    chars: Vec<JsValue>,
}

impl PriceFlash {
    /// `text` is the formatted price (`fmt::price`), `price` the raw value
    /// (0.0 when unknown) — the raw value decides the flash direction.
    pub fn paint(&mut self, el: &JsValue, text: &str, price: f64) {
        let dir: u8 = if self.prev_price <= 0.0 || price <= 0.0 {
            // first quote for this symbol: nothing has "moved" yet
            0
        } else if price > self.prev_price {
            1
        } else if price < self.prev_price {
            2
        } else {
            0
        };

        let chars: Vec<char> = text.chars().collect();
        if self.chars.len() != chars.len() {
            let _ = js::call(el, "replaceChildren", &[]);
            self.chars.clear();
            self.cls.clear();
            for _ in 0..chars.len() {
                let span = js::create("span");
                let _ = js::call(el, "appendChild", &[span.clone()]);
                self.chars.push(span);
                self.cls.push(0);
            }
        }

        let prev: Vec<char> = self.prev.chars().collect();
        for (i, ch) in chars.iter().enumerate() {
            let same = prev.get(i) == Some(ch);
            let want = if same { 0 } else { dir };
            if self.cls[i] != want {
                let name = match want {
                    1 => "pc-u",
                    2 => "pc-d",
                    _ => "",
                };
                js::set_str(&self.chars[i], "className", name);
                self.cls[i] = want;
            }
            if !same {
                js::set_text(&self.chars[i], &ch.to_string());
            }
        }
        self.prev = text.to_string();
        self.prev_price = price;
    }
}