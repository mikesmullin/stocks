//! Display formatting for quote values. Pure functions — no JS, no state.
//! (Rust's format strings have no thousands-separator flag, so grouping is
//! done by hand.)

/// 1234567 → "1,234,567"
fn commas(whole: i64) -> String {
    let digits: Vec<char> = whole.to_string().chars().collect();
    let mut int = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            int.push(',');
        }
        int.push(*ch);
    }
    int
}

fn grouped(p: f64) -> String {
    let neg = p < 0.0;
    let abs = p.abs();
    if abs >= 1000.0 {
        // a thousand and up: cents are noise at that size, whole units only
        let whole = (abs * 100.0).round() as i64 / 100;
        return format!("{}{}", if neg { "-" } else { "" }, commas(whole));
    }
    let cents = (abs * 100.0).round() as i64;
    let whole = cents / 100;
    let c = cents % 100;
    format!("{}{}.{:02}", if neg { "-" } else { "" }, commas(whole), c)
}

/// 1,234.56 — thousands separators, two decimals; a thousand and up drops
/// the decimals (46,733, not 46,733.50).
pub fn price(p: f64) -> String {
    grouped(p)
}

/// "+1.05" / "-2.10" — dollar change with an explicit sign.
pub fn signed(v: f64) -> String {
    if v.abs() < 0.005 {
        return "+0.00".to_string();
    }
    format!("{:+.2}", v)
}

/// "+0.31%" / "-0.61%" — percent change with an explicit sign.
pub fn pct(v: f64) -> String {
    if v.abs() < 0.005 {
        return "+0.00%".to_string();
    }
    format!("{:+.2}%", v)
}

/// How long ago a print landed: "just now" / "14m ago" / "3h ago" /
/// "2d ago". Used for closed markets, whose last trade is the honest
/// answer to "why is this number not moving?".
pub fn ago(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{}m ago", s / 60),
        3_600..=86_399 => format!("{}h ago", s / 3_600),
        _ => format!("{}d ago", s / 86_400),
    }
}

/// HH:MM:SS in the browser's local timezone from a unix timestamp.
/// `tz_offset_min` is `Date#getTimezoneOffset()` (minutes *behind* UTC;
/// e.g. MST → 420), so local = utc − offset.
pub fn clock(ts: i64, tz_offset_min: f64) -> String {
    let local = ts - (tz_offset_min as i64) * 60;
    let sod = local.rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}