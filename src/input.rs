//! HTML input numeric domains and stepping, shared by the DOM and native UI.
//! WHATWG HTML snapshot e5071a20 (2026-09-06), #number-state,
//! #common-input-element-apis, #attr-input-step and #dates-and-times.

pub mod picker;

const DAY: f64 = 86_400_000.0;

/// HTML #email-state-(type=email). Preserve the local part byte for
/// byte. UTS #46 §§4.2–4.3 and URL #concept-domain-to-unicode: convert
/// only the domain, without treating the string as a URL or an IP host.
fn address_domain(address: &str, display: bool) -> Result<std::borrow::Cow<'_, str>, ()> {
    use std::borrow::Cow;
    let Some((local, domain)) = address.split_once('@') else {
        return Ok(Cow::Borrowed(address));
    };
    if domain.is_empty() || domain.contains('@') {
        return Ok(Cow::Borrowed(address));
    }
    let domain = if display {
        if !domain
            .as_bytes()
            .windows(4)
            .any(|s| s.eq_ignore_ascii_case(b"xn--"))
        {
            return Ok(Cow::Borrowed(address));
        }
        let (unicode, status) = idna::domain_to_unicode(domain);
        if status.is_err()
            || !idna::domain_to_ascii_strict(&unicode).is_ok_and(|s| s.eq_ignore_ascii_case(domain))
        {
            return Ok(Cow::Borrowed(address));
        }
        unicode
    } else {
        if domain.is_ascii() {
            return Ok(Cow::Borrowed(address));
        }
        idna::domain_to_ascii_strict(domain).map_err(|_| ())?
    };
    Ok(Cow::Owned(format!("{local}@{domain}")))
}

/// HTML #url-state-(type=url) and #email-state-(type=email), after
/// removing line breaks. Infra split on commas adds no trailing token.
pub(crate) fn sanitize_address(ty: &str, value: &str, multiple: bool) -> String {
    let mut output = String::with_capacity(value.len());
    let mut append = |s: &str| {
        let s = s.trim_matches(['\t', '\n', '\x0c', '\r', ' ']);
        if ty == "email"
            && !s.is_ascii()
            && let Ok(converted) = address_domain(s, false)
        {
            output.push_str(&converted);
        } else {
            output.push_str(s);
        }
    };
    if ty == "email" && multiple {
        for (i, s) in value.split_terminator(',').enumerate() {
            if i != 0 {
                append(",");
            }
            append(s);
        }
    } else {
        append(value);
    }
    output
}

pub(crate) fn email_display(value: &str, multiple: bool) -> Option<String> {
    if !value
        .as_bytes()
        .windows(4)
        .any(|s| s.eq_ignore_ascii_case(b"xn--"))
    {
        return None;
    }
    let mut out = String::new();
    for (i, s) in value
        .splitn(if multiple { usize::MAX } else { 1 }, ',')
        .enumerate()
    {
        if i != 0 {
            out.push(',');
        }
        out.push_str(&address_domain(s, true).ok()?);
    }
    (out != value).then_some(out)
}

pub(crate) fn bad_email_domain(value: &str, multiple: bool) -> bool {
    !value.is_ascii()
        && value
            .splitn(if multiple { usize::MAX } else { 1 }, ',')
            .any(|s| address_domain(s, false).is_err())
}

/// HTML's parser deliberately accepts a numeric prefix. Value sanitization
/// instead uses `valid_number`, which checks the entire authoring grammar.
pub(crate) fn parse_number(s: &str) -> Option<f64> {
    let s = s.trim_start_matches(['\t', '\n', '\u{c}', '\r', ' ']);
    let b = s.as_bytes();
    let mut i = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let start = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut digits = i - start;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        digits += i - start;
    }
    if digits == 0 {
        return None;
    }
    let end = i;
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            i = end;
        }
    }
    s[..i]
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| if n == 0.0 { 0.0 } else { n })
}

pub(crate) fn valid_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = usize::from(b.first() == Some(&b'-'));
    let start = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let integer = i > start;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    } else if !integer {
        return false;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == b.len() && parse_number(s).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NumericType {
    Number,
    Range,
    Date,
    Month,
    Week,
    Time,
    DateTime,
}

impl NumericType {
    pub(crate) fn from_type(t: &str) -> Option<Self> {
        Some(match t {
            "number" => Self::Number,
            "range" => Self::Range,
            "date" => Self::Date,
            "month" => Self::Month,
            "week" => Self::Week,
            "time" => Self::Time,
            "datetime-local" => Self::DateTime,
            _ => return None,
        })
    }

    pub(crate) fn parse(self, s: &str) -> Option<f64> {
        match self {
            Self::Number | Self::Range => parse_number(s),
            Self::Month => {
                let (y, m) = month(s)?;
                Some(((y - 1970) * 12 + m - 1) as f64)
            }
            Self::Date => Some(date(s)? as f64 * DAY),
            Self::Week => {
                let (y, w) = s.split_once("-W")?;
                let y = year(y)?;
                let w = two_digits(w)?;
                let start = week_start(y);
                (w >= 1 && w <= (week_start(y + 1) - start) / 7)
                    .then_some((start + (w - 1) * 7) as f64 * DAY)
            }
            Self::Time => time(s),
            Self::DateTime => {
                let (d, t) = s.split_once(['T', ' '])?;
                Some(date(d)? as f64 * DAY + time(t)?)
            }
        }
    }

    pub(crate) fn format(self, n: f64) -> String {
        if !n.is_finite() {
            return String::new();
        }
        if matches!(self, Self::Number | Self::Range) {
            // HTML's "best representation" delegates to ECMA-262
            // #sec-numeric-types-number-tostring (e28783d5, 2026-09-06).
            if n == 0.0 {
                return "0".into();
            }
            if !(1e-6..1e21).contains(&n.abs()) {
                let s = format!("{n:e}");
                let (mantissa, exponent) = s.split_once('e').unwrap();
                return if exponent.starts_with('-') {
                    s
                } else {
                    format!("{mantissa}e+{exponent}")
                };
            }
            return n.to_string();
        }
        if self == Self::Month {
            if n.abs() > 1e12 {
                return String::new();
            }
            let n = n.floor() as i64;
            let y = 1970 + n.div_euclid(12);
            return if y > 0 {
                format!("{y:04}-{:02}", n.rem_euclid(12) + 1)
            } else {
                String::new()
            };
        }
        // HTML #time-state-(type=time) has a periodic domain. Reduce
        // any finite millisecond offset before integer conversion.
        if self == Self::Time {
            return format_time(n);
        }
        // Guard integer arithmetic, keeping the entire ECMAScript Date range.
        if n.abs() > 8.64e15 {
            return String::new();
        }
        let days = (n / DAY).floor() as i64;
        let (mut y, m, d) = civil_from_days(days);
        if self == Self::Week {
            y = civil_from_days(days + 3 - (days + 3).rem_euclid(7)).0;
            return if y > 0 {
                format!("{y:04}-W{:02}", (days - week_start(y)).div_euclid(7) + 1)
            } else {
                String::new()
            };
        }
        if y <= 0 {
            return String::new();
        }
        let date = format!("{y:04}-{m:02}-{d:02}");
        if self == Self::DateTime {
            format!("{date}T{}", format_time(n))
        } else {
            date
        }
    }
}

fn digits(s: &str) -> Option<i64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}
fn two_digits(s: &str) -> Option<i64> {
    (s.len() == 2).then(|| digits(s)).flatten()
}
fn year(s: &str) -> Option<i64> {
    (s.len() >= 4)
        .then(|| digits(s))
        .flatten()
        .filter(|y| (1..=1_000_000).contains(y))
}
fn month(s: &str) -> Option<(i64, i64)> {
    let (y, m) = s.split_once('-')?;
    Some((year(y)?, two_digits(m).filter(|m| (1..=12).contains(m))?))
}
fn date(s: &str) -> Option<i64> {
    let (ym, d) = s.rsplit_once('-')?;
    let (y, m) = month(ym)?;
    let d = two_digits(d)?;
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let max = match m {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (d >= 1 && d <= max).then_some(days_from_civil(y, m, d))
}
// Gregorian 400-year eras; no locale, time-zone or DST conversions.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yo = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    era * 146097 + yo * 365 + yo / 4 - yo / 100 + (153 * mp + 2) / 5 + d - 1 - 719468
}
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yo = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yo + yo / 4 - yo / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (yo + era * 400 + i64::from(m <= 2), m, d)
}
fn week_start(y: i64) -> i64 {
    let jan4 = days_from_civil(y, 1, 4);
    jan4 - (jan4 + 3).rem_euclid(7)
}
fn time(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let h = two_digits(parts.next()?)?;
    let m = two_digits(parts.next()?)?;
    let seconds = parts.next();
    if h > 23 || m > 59 || parts.next().is_some() {
        return None;
    }
    let mut ms = 0;
    if let Some(seconds) = seconds {
        let (s, fraction) = seconds
            .split_once('.')
            .map_or((seconds, None), |(s, f)| (s, Some(f)));
        let s = two_digits(s)?;
        if s > 59 {
            return None;
        }
        ms = s * 1000;
        if let Some(f) = fraction {
            if !(1..=3).contains(&f.len()) {
                return None;
            }
            ms += digits(f)? * 10i64.pow(3 - f.len() as u32);
        }
    }
    Some(((h * 60 + m) * 60 * 1000 + ms) as f64)
}
fn format_time(n: f64) -> String {
    let ms = n.floor().rem_euclid(DAY) as i64;
    let mut s = format!("{:02}:{:02}", ms / 3_600_000, ms / 60_000 % 60);
    if ms % 60_000 != 0 {
        s.push_str(&format!(":{:02}", ms / 1000 % 60));
        if ms % 1000 != 0 {
            s.push_str(format!(".{:03}", ms % 1000).trim_end_matches('0'));
        }
    }
    s
}

/// HTML #attr-input-step asks whether the *difference* is an integral
/// multiple. Subtraction can swallow a small base, and division can
/// round an enormous non-integer quotient to an integer (or infinity).
/// Use the shortest decimal representation of each parsed number and
/// compare residues on the common decimal grid. Binary64 contributes at
/// most 17 significant decimal digits; residue products fit in i128 even
/// when the exponents are hundreds of places apart.
fn decimal_step_mismatch(value: f64, base: f64, step: f64) -> bool {
    if value == base {
        return false;
    }
    // Ordinary integer controls need neither formatting nor division.
    const EXACT: f64 = 9_007_199_254_740_992.;
    if value.fract() == 0.
        && base.fract() == 0.
        && step.fract() == 0.
        && value.abs() <= EXACT
        && base.abs() <= EXACT
        && step <= EXACT
    {
        return (value as i128 - base as i128) % step as i128 != 0;
    }
    fn decimal(n: f64) -> (i128, i32) {
        if n == 0. {
            return (0, 0);
        }
        let source = format!("{:e}", n.abs());
        let (digits, exponent) = source.split_once('e').unwrap();
        let mut power: i32 = exponent.parse().unwrap();
        let mut mantissa = 0i128;
        for digit in digits.bytes().filter(u8::is_ascii_digit) {
            mantissa = mantissa * 10 + i128::from(digit - b'0');
        }
        power -= digits
            .split_once('.')
            .map_or(0, |(_, rest)| rest.len() as i32);
        (if n < 0. { -mantissa } else { mantissa }, power)
    }
    let (mut a, mut ae) = decimal(value);
    let (mut b, mut be) = decimal(base);
    let (modulus, exp) = decimal(step);
    // A coarser step can only divide a difference at a finer scale
    // when the trailing digits cancel. Shortest nonzero significands
    // have no trailing zero, so cancellation requires equal scales.
    if a == 0 {
        ae = be;
    }
    if b == 0 {
        be = ae;
    }
    if ae.min(be) < exp {
        if ae != be {
            return true;
        }
        a -= b;
        b = 0;
        while ae < exp {
            if a % 10 != 0 {
                return true;
            }
            a /= 10;
            ae += 1;
        }
        be = ae;
    }
    if modulus == 1 {
        return false;
    }
    let residue = |mantissa: i128, power: i32| {
        let mut shift = power - exp;
        let mut result = mantissa.rem_euclid(modulus);
        let mut factor = 10;
        while shift > 0 && result != 0 {
            if shift & 1 != 0 {
                result = result * factor % modulus;
            }
            factor = factor * factor % modulus;
            shift >>= 1;
        }
        result
    };
    residue(a, ae) != residue(b, be)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct NumericInput {
    pub kind: NumericType,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
    pub base: f64,
}

impl NumericInput {
    pub(crate) fn new(
        kind: NumericType,
        min: Option<&str>,
        max: Option<&str>,
        step: Option<&str>,
        value: Option<&str>,
    ) -> Self {
        let parsed_min = min.and_then(|s| kind.parse(s));
        let min = parsed_min.or((kind == NumericType::Range).then_some(0.0));
        let max = max
            .and_then(|s| kind.parse(s))
            .or((kind == NumericType::Range).then_some(100.0));
        let base = parsed_min
            .or_else(|| value.and_then(|s| kind.parse(s)))
            .unwrap_or(if kind == NumericType::Week {
                -259_200_000.0
            } else {
                0.0
            });
        let scale = match kind {
            NumericType::Date => DAY,
            NumericType::Week => 7.0 * DAY,
            NumericType::Time | NumericType::DateTime => 1000.0,
            _ => 1.0,
        };
        let default = if matches!(kind, NumericType::Time | NumericType::DateTime) {
            60.0
        } else {
            1.0
        };
        let step = if step.is_some_and(|s| s.eq_ignore_ascii_case("any")) {
            None
        } else {
            Some(
                step.and_then(parse_number)
                    .filter(|s| *s > 0.0)
                    .unwrap_or(default)
                    * scale,
            )
        };
        Self {
            kind,
            min,
            max,
            step,
            base,
        }
    }

    pub(crate) fn sanitize(self, value: &str) -> String {
        let valid = if matches!(self.kind, NumericType::Number | NumericType::Range) {
            valid_number(value)
        } else {
            self.kind.parse(value).is_some()
        };
        if self.kind == NumericType::Range {
            let min = self.min.unwrap();
            let max = self.max.unwrap();
            let mut n = if valid {
                parse_number(value).unwrap()
            } else if max < min {
                min
            } else {
                min / 2.0 + max / 2.0
            };
            let original = n;
            n = n.max(min);
            // Range overflow correction is explicitly disabled for reversed
            // bounds; min still applies and stepping APIs remain a no-op.
            let upper_bound = if max < min { f64::INFINITY } else { max };
            n = n.min(upper_bound);
            if let Some(step) = self.step
                && self.mismatch(n)
            {
                let q = self.quotient(n, step);
                let lower = self.grid(q.floor(), step);
                let upper = self.grid(q.ceil(), step);
                // Compare positions on the same grid used for mismatch.
                // Decimal halfway cases such as 0.3 on a 0.2 grid can end
                // up one binary64 ULP short of the midpoint.
                let nearer_lower = q - q.floor() < 0.5 - Self::grid_tolerance(q);
                if lower >= min && (upper > upper_bound || nearer_lower) {
                    n = lower;
                } else if upper <= upper_bound {
                    n = upper;
                }
            }
            if valid && n == original {
                value.into()
            } else {
                self.kind.format(n)
            }
        } else if !valid {
            String::new()
        } else if self.kind == NumericType::DateTime {
            self.kind.format(self.kind.parse(value).unwrap())
        } else {
            value.into()
        }
    }

    // Round only within a few floating-point ULPs, never an absolute epsilon:
    // a 1e-12 step is just as real as a unit step.
    fn grid_tolerance(q: f64) -> f64 {
        (q.abs().max(1.0) * f64::EPSILON * 4.0).min(1e-7)
    }

    fn quotient(self, n: f64, step: f64) -> f64 {
        let delta = n - self.base;
        let q = if delta.is_finite() {
            delta / step
        } else {
            n / step - self.base / step
        };
        let rounded = q.round();
        if rounded != 0.0 && (q - rounded).abs() <= Self::grid_tolerance(q) {
            rounded
        } else {
            q
        }
    }
    fn grid(self, q: f64, step: f64) -> f64 {
        // Work in decimal units when they fit exactly in binary64. This keeps
        // ordinary decimal steps (0.1, 0.01, ...) from accumulating drift.
        let exponent = |n: f64| {
            let s = n.to_string();
            let (mantissa, exp) = s
                .split_once(['e', 'E'])
                .map_or((s.as_str(), 0), |(m, e)| (m, e.parse::<i32>().unwrap_or(0)));
            exp - mantissa.split_once('.').map_or(0, |(_, f)| f.len() as i32)
        };
        let exp = exponent(step).min(exponent(self.base));
        let scale = 10f64.powi(-exp.clamp(-308, 308));
        let b = self.base * scale;
        let s = step * scale;
        let n = b.round() + q * s.round();
        if s >= 1.0 && b.abs() < 4.5e15 && n.abs() < 4.5e15 && n.is_finite() {
            n / scale
        } else {
            q.mul_add(step, self.base)
        }
    }
    /// HTML #has-a-reversed-range. A time interval can straddle midnight.
    pub(crate) fn range_errors(self, n: f64) -> (bool, bool) {
        let low = self.min.is_some_and(|min| n < min);
        let high = self.max.is_some_and(|max| n > max);
        if self.kind == NumericType::Time && self.min.zip(self.max).is_some_and(|(a, b)| a > b) {
            (low && high, low && high)
        } else {
            (low, high)
        }
    }

    fn outside(self, n: f64) -> bool {
        self.range_errors(n) != (false, false)
    }

    pub(crate) fn mismatch(self, n: f64) -> bool {
        self.step.is_some_and(|step| {
            if self.kind == NumericType::Number && n.is_finite() && step.is_finite() && step > 0. {
                return decimal_step_mismatch(n, self.base, step);
            }
            let q = self.quotient(n, step);
            q.is_finite() && q.fract() != 0.0
        })
    }

    /// HTML #range-state-(type=range): apply the same bounds and step grid to
    /// native manipulation as to an assignment. `step=any` enables arbitrary
    /// pointer positions and uses one percent of the span for an arrow key.
    pub(crate) fn edit_range(self, current: &str, edit: crate::doc::RangeEdit) -> Option<String> {
        use crate::doc::RangeEdit;

        debug_assert_eq!(self.kind, NumericType::Range);
        let min = self.min.unwrap();
        let max = self.max.unwrap();
        if max <= min {
            return None;
        }
        let before = self.kind.parse(current)?;
        let candidate = match edit {
            RangeEdit::SetFraction(fraction) if fraction.is_finite() => {
                if fraction <= 0.0 {
                    min
                } else if fraction >= 1.0 {
                    max
                } else {
                    let width = max - min;
                    if width.is_finite() {
                        width.mul_add(fraction, min)
                    } else {
                        min * (1.0 - fraction) + max * fraction
                    }
                }
            }
            RangeEdit::SetValue(value) if value.is_finite() => value,
            RangeEdit::SetEndpoint { high } => {
                if high {
                    max
                } else {
                    min
                }
            }
            RangeEdit::Step(direction) if direction != 0 => {
                if self.step.is_some() {
                    let value = self
                        .stepped(current, direction < 0, direction.saturating_abs())
                        .ok()??;
                    return (self.kind.parse(&value)? != before).then_some(value);
                }
                let width = max - min;
                let step = if width.is_finite() {
                    width / 100.0
                } else {
                    max / 100.0 - min / 100.0
                };
                let next = step.mul_add(f64::from(direction), before);
                if next != before {
                    next
                } else if direction > 0 {
                    before.next_up()
                } else {
                    before.next_down()
                }
            }
            _ => return None,
        };
        let value = self.sanitize(&self.kind.format(candidate.clamp(min, max)));
        (self.kind.parse(&value)? != before).then_some(value)
    }

    /// HTML #dom-input-stepup: method direction is distinct from the signed
    /// Web IDL count, including during alignment and the direction guard.
    pub(crate) fn stepped(
        self,
        current: &str,
        down: bool,
        count: i32,
    ) -> Result<Option<String>, ()> {
        let step = self.step.ok_or(())?;
        if !step.is_finite() || self.min.zip(self.max).is_some_and(|(a, b)| a > b) {
            return Ok(None);
        }
        let low = self
            .min
            .map(|n| self.grid(self.quotient(n, step).ceil(), step));
        let high = self
            .max
            .map(|n| self.grid(self.quotient(n, step).floor(), step));
        if low.zip(high).is_some_and(|(a, b)| a > b) {
            return Ok(None);
        }
        let before = self.kind.parse(current).unwrap_or(0.0);
        let q = self.quotient(before, step);
        if !q.is_finite() {
            return Ok(None);
        }
        let q = if q.fract() != 0.0 {
            if down { q.floor() } else { q.ceil() }
        } else {
            q + if down {
                -f64::from(count)
            } else {
                f64::from(count)
            }
        };
        let mut n = self.grid(q, step);
        if let Some(low) = low {
            n = n.max(low);
        }
        if let Some(high) = high {
            n = n.min(high);
        }
        if !n.is_finite() || (down && n > before) || (!down && n < before) {
            return Ok(None);
        }
        Ok(Some(self.kind.format(n)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step_mismatch_preserves_large_quotients_tiny_offsets_and_decimal_multiples() {
        let check = |base: Option<&str>, step: &str, value: f64, expected: bool| {
            let input = NumericInput::new(NumericType::Number, base, None, Some(step), None);
            assert_eq!(
                input.mismatch(value),
                expected,
                "{value} base {base:?}, step {step}"
            );
        };
        check(None, "3e-15", 17., true);
        check(None, "3e-15", -18., false);
        check(Some("2"), "3e-15", 17., false);
        check(Some("1"), "3e-15", 17., true);
        check(Some("1e-30"), "1", 17., true);
        check(None, "1e-12", -12345678.9, false);
        check(None, "any", 17., false);
        check(None, "0.003", 3.6, false);
        check(Some("0.1"), "1", 1.1, false);
        check(Some("-0.1"), "1", 0.9, false);
        check(Some("1e308"), "3e-308", -1e308, true);
        check(Some("-2e307"), "7e-308", 1e308, true);
        check(None, "3e-308", 1.5e308, false);
        check(None, "1e308", 1e-308, true);
        check(None, "0.1", 0.3, false);
        check(None, "0.1", 0.3f64.next_up(), true);
        check(None, "0.1", 0.3f64.next_down(), true);
        check(None, "10", 19., true);
        check(Some("100"), "10", 90., false);
        check(Some("101"), "10", 91., false);
        let from_value =
            NumericInput::new(NumericType::Number, None, None, Some("3e-15"), Some("2"));
        assert!(!from_value.mismatch(17.));
        assert!(from_value.mismatch(18.));
    }

    #[test]
    fn time_of_day_wraps_before_clipping_calendar_values() {
        for (value, expected) in [
            (2.734_333_707_189_448e26, "10:54:10.944"),
            (-3_600_000., "23:00"),
            (-1., "23:59:59.999"),
            (DAY, "00:00"),
            (f64::INFINITY, ""),
        ] {
            assert_eq!(NumericType::Time.format(value), expected);
        }
        assert!(
            NumericType::Date
                .format(2.734_333_707_189_448e26)
                .is_empty()
        );
    }

    #[test]
    fn numeric_input_grammar_and_decimal_stepping() {
        for s in ["+1", " 1", "1.", "1e", "0x10", "NaN", "Infinity", "1e309"] {
            assert!(!valid_number(s), "{s}");
        }
        for s in [".5", "-.5", "1e+2", "-0", "1e-12"] {
            assert!(valid_number(s), "{s}");
        }
        assert_eq!(parse_number(" \t+1.5oops"), Some(1.5));
        let c = NumericInput::new(NumericType::Number, None, None, Some("0.1"), None);
        let mut value = "0".to_string();
        for _ in 0..10 {
            value = c.stepped(&value, false, 1).unwrap().unwrap();
        }
        assert_eq!(value, "1");
        assert_eq!(c.stepped("0.25", false, 5).unwrap().as_deref(), Some("0.3"));
        assert_eq!(c.stepped("1", false, -1).unwrap(), None);
        let tiny = NumericInput::new(NumericType::Number, None, None, Some("1e-12"), None);
        assert_eq!(
            tiny.stepped("0", false, 1).unwrap().as_deref(),
            Some("1e-12")
        );
        for (n, expected) in [
            (-0.0, "0"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (-1.25e21, "-1.25e+21"),
            (f64::from_bits(1), "5e-324"),
        ] {
            assert_eq!(NumericType::Number.format(n), expected);
        }
        let range = NumericInput::new(NumericType::Range, None, None, None, None);
        assert_eq!(range.sanitize("0050.0"), "0050.0");
        let reversed =
            NumericInput::new(NumericType::Range, Some("10"), Some("5"), Some("3"), None);
        assert_eq!(reversed.sanitize("4"), "10");
        assert_eq!(reversed.sanitize("20"), "19");
        assert_eq!(reversed.stepped("19", false, 1), Ok(None));
    }

    #[test]
    fn native_range_actions_share_the_sanitized_step_grid() {
        use crate::doc::RangeEdit::{self, *};

        // HTML c4aab9e #range-state-(type=range) and #concept-input-min-zero.
        let range = NumericInput::new(NumericType::Range, Some("0"), Some("93"), Some("20"), None);
        assert_eq!(
            range.edit_range("40", SetValue(50.0)).as_deref(),
            Some("60")
        );
        assert_eq!(
            range.edit_range("40", SetFraction(1.0)).as_deref(),
            Some("80")
        );
        assert_eq!(range.edit_range("60", SetFraction(0.63)), None);
        assert_eq!(range.edit_range("80", Step(10)), None);
        assert_eq!(range.edit_range("60", SetFraction(f64::NAN)), None);
        let decimal =
            NumericInput::new(NumericType::Range, Some("0"), Some("1"), Some("0.2"), None);
        assert_eq!(decimal.sanitize("0.3"), "0.4");

        let range = NumericInput::new(
            NumericType::Range,
            None,
            Some("1.5"),
            Some("0.5"),
            Some("0.25"),
        );
        assert_eq!(
            range
                .edit_range("0.75", SetEndpoint { high: false })
                .as_deref(),
            Some("0.25")
        );
        assert_eq!(
            range
                .edit_range("0.75", SetEndpoint { high: true })
                .as_deref(),
            Some("1.25")
        );
        let range = NumericInput::new(
            NumericType::Range,
            Some("-1e308"),
            Some("1e308"),
            Some("any"),
            None,
        );
        assert_eq!(
            range.edit_range("0", SetFraction(0.25)).as_deref(),
            Some("-5e+307")
        );
        assert_eq!(range.stepped("0", false, 1), Err(()));
        assert!(parse_number(&range.edit_range("0", Step(1)).unwrap()).unwrap() > 0.0);
        let range = NumericInput::new(
            NumericType::Range,
            Some("-1e308"),
            Some("1.5e308"),
            Some("1e308"),
            None,
        );
        assert_eq!(
            range.edit_range("0", SetFraction(1.0)).as_deref(),
            Some("1e+308")
        );
        let range = NumericInput::new(
            NumericType::Range,
            Some("-1e308"),
            Some("1"),
            Some("any"),
            None,
        );
        assert_eq!(
            range.edit_range("0", SetFraction(1.0)).as_deref(),
            Some("1")
        );
        let range = NumericInput::new(
            NumericType::Range,
            Some("0"),
            Some("5e-324"),
            Some("any"),
            None,
        );
        assert_eq!(range.edit_range("0", Step(1)).as_deref(), Some("5e-324"));

        assert_eq!(
            RangeEdit::for_key("ArrowRight", false, true),
            Some(Step(-1))
        );
        assert_eq!(RangeEdit::for_key("ArrowUp", true, false), Some(Step(-1)));
        assert_eq!(RangeEdit::for_key("ArrowDown", true, true), Some(Step(-1)));
        assert_eq!(RangeEdit::for_key("Enter", false, false), None);
    }

    #[test]
    fn numeric_input_calendar_domains() {
        for (kind, value, number) in [
            (NumericType::Date, "1970-01-01", 0.0),
            (NumericType::Date, "1969-12-31", -DAY),
            (NumericType::Date, "2024-02-29", 1709164800000.0),
            (NumericType::Month, "1969-12", -1.0),
            (NumericType::Week, "1970-W01", -3.0 * DAY),
            (NumericType::Week, "2020-W53", 1609113600000.0),
            (NumericType::Time, "12:34:56.789", 45296789.0),
            (NumericType::DateTime, "1970-01-01T00:01", 60000.0),
        ] {
            assert_eq!(kind.parse(value), Some(number), "{value}");
            assert_eq!(kind.format(number), value);
        }
        assert_eq!(NumericType::Date.parse("1900-02-29"), None);
        assert_eq!(NumericType::Week.parse("2021-W53"), None);
        assert_eq!(NumericType::Time.parse("24:00"), None);
        assert_eq!(NumericType::Time.parse("12:00:00.0001"), None);
    }
}
