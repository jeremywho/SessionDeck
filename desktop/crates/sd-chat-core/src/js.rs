//! JavaScript-compatible readings of loosely typed JSON, and string lengths counted the way `chat.js` counts them.

use serde_json::Value;

pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub(crate) fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `typeof v[key] === 'string' ? v[key] : ''`
pub(crate) fn string_of(v: &Value, key: &str) -> String {
    str_of(v, key).unwrap_or_default().to_string()
}

pub(crate) fn num_of(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

pub(crate) fn is_true(v: &Value, key: &str) -> bool {
    matches!(v.get(key), Some(Value::Bool(true)))
}

pub(crate) fn js_number(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// `String(x || '')`.
pub(crate) fn js_text(v: Option<&Value>) -> String {
    if !truthy(v) {
        return String::new();
    }
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(true)) => "true".into(),
        Some(Value::Array(a)) => a.iter().map(|x| js_text(Some(x))).collect::<Vec<_>>().join(","),
        Some(_) => "[object Object]".into(),
        None => String::new(),
    }
}

/// `String(x)` for a value that is present (numbers keep their JavaScript spelling).
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => js_number(n.as_f64().unwrap_or(0.0)),
        Value::Array(_) | Value::Object(_) => js_text(Some(v)),
    }
}

pub(crate) fn is_obj(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_)))
}

/// Length in UTF-16 code units, as a JavaScript string counts it.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest prefix whose UTF-16 length is at most `units`, never cutting through a character.
pub fn utf16_prefix(s: &str, units: usize) -> &str {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if used + w > units {
            return &s[..i];
        }
        used += w;
    }
    s
}

/// The shortest suffix holding at most `units` UTF-16 units, never cutting through a character.
pub fn utf16_suffix(s: &str, units: usize) -> &str {
    let total = utf16_len(s);
    if total <= units {
        return s;
    }
    let mut skip = total - units;
    for (i, c) in s.char_indices() {
        if skip == 0 {
            return &s[i..];
        }
        skip = skip.saturating_sub(c.len_utf16());
    }
    ""
}

/// `s.length > max ? s.slice(0, keep) + '…' : s`, counted in UTF-16 units.
pub(crate) fn ellipsize(s: &str, max: usize, keep: usize) -> String {
    if utf16_len(s) > max {
        format!("{}…", utf16_prefix(s, keep))
    } else {
        s.to_string()
    }
}

/// `chat.js` `clip`: past `max` units the rest is counted, not shown.
pub fn clip(s: &str, max: usize) -> String {
    let len = utf16_len(s);
    if len > max {
        format!("{}\n… {} more characters", utf16_prefix(s, max), len - max)
    } else {
        s.to_string()
    }
}

/// `s.replace(/\s+/g, ' ')`
pub(crate) fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

/// When a line was said, in ms since the epoch: `timestamp` as ISO 8601 text or a number.
pub fn stamp_of(line: &Value) -> Option<i64> {
    match line.get("timestamp") {
        Some(Value::String(s)) => parse_iso8601(s),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64),
        _ => None,
    }
}

pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn digits(b: &[u8], at: usize, n: usize) -> Option<i64> {
    let part = b.get(at..at + n)?;
    let mut v = 0i64;
    for &c in part {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some(v)
}

/// RFC 3339 / ISO 8601 date-times as `Date.parse` reads them. A time with no zone is taken as UTC.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let year = digits(b, 0, 4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let month = digits(b, 5, 2)?;
    let day = digits(b, 8, 2)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut ms = days_from_civil(year, month, day) * 86_400_000;
    if b.len() == 10 {
        return Some(ms);
    }
    if !matches!(b.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour = digits(b, 11, 2)?;
    if b.get(13) != Some(&b':') {
        return None;
    }
    let minute = digits(b, 14, 2)?;
    let mut at = 16;
    let mut second = 0;
    let mut frac_ms = 0i64;
    if b.get(at) == Some(&b':') {
        second = digits(b, at + 1, 2)?;
        at += 3;
        if b.get(at) == Some(&b'.') || b.get(at) == Some(&b',') {
            at += 1;
            let start = at;
            let mut scale = 100;
            while let Some(c) = b.get(at).filter(|c| c.is_ascii_digit()) {
                frac_ms += i64::from(c - b'0') * scale;
                scale /= 10;
                at += 1;
            }
            if at == start {
                return None;
            }
        }
    }
    if hour > 24 || minute > 59 || second > 60 {
        return None;
    }
    ms += ((hour * 60 + minute) * 60 + second) * 1000 + frac_ms;
    match b.get(at) {
        None => Some(ms),
        Some(b'Z' | b'z') if at + 1 == b.len() => Some(ms),
        Some(&sign @ (b'+' | b'-')) => {
            let oh = digits(b, at + 1, 2)?;
            let rest = &b[at + 3..];
            let om = match rest {
                [] => 0,
                [b':', ..] if rest.len() == 3 => digits(rest, 1, 2)?,
                _ if rest.len() == 2 => digits(rest, 0, 2)?,
                _ => return None,
            };
            let offset = (oh * 60 + om) * 60_000;
            Some(if sign == b'+' { ms - offset } else { ms + offset })
        }
        _ => None,
    }
}

pub(crate) fn base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf16_cuts_never_split_a_character() {
        assert_eq!(utf16_len("a😀"), 3);
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(utf16_suffix("a😀b", 2), "b");
        assert_eq!(utf16_suffix("a😀b", 3), "😀b");
        assert_eq!(clip("abcdef", 4), "abcd\n… 2 more characters");
        assert_eq!(clip("abc", 4), "abc");
    }

    #[test]
    fn iso_times_parse_as_date_parse_does() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso8601("2026-03-04T10:05:00.000Z"), Some(1_772_618_700_000));
        assert_eq!(parse_iso8601("2026-03-04T10:05:00Z"), Some(1_772_618_700_000));
        assert_eq!(parse_iso8601("2026-03-04T12:05:00+02:00"), Some(1_772_618_700_000));
        assert_eq!(parse_iso8601("2026-03-04T10:05:00.5Z"), Some(1_772_618_700_500));
        assert_eq!(parse_iso8601("2026-03-04"), Some(1_772_582_400_000));
        assert_eq!(parse_iso8601("not a time"), None);
        assert_eq!(stamp_of(&json!({ "timestamp": 1234 })), Some(1234));
        assert_eq!(stamp_of(&json!({ "timestamp": "nope" })), None);
        assert_eq!(stamp_of(&json!({})), None);
    }

    #[test]
    fn truthiness_and_text_follow_javascript() {
        assert!(!truthy(Some(&json!(""))));
        assert!(!truthy(Some(&json!(0))));
        assert!(truthy(Some(&json!("x"))));
        assert!(truthy(Some(&json!({}))));
        assert_eq!(js_text(Some(&json!(5))), "5");
        assert_eq!(js_text(Some(&json!(null))), "");
        assert_eq!(js_string(&json!(2.5)), "2.5");
        assert_eq!(base36(35), "z");
        assert_eq!(collapse_ws(" a \n\t b "), " a b ");
    }
}
