//! Text normalisation, hashing, URL encoding and timestamp parsing shared by all adapters.

use std::sync::LazyLock;

use at_core::Timestamp;
use chrono::{DateTime, TimeZone, Utc};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum characters kept from an item title.
pub const MAX_TITLE_CHARS: usize = 300;

// The patterns are compile-time constants, so `expect` cannot fail on external input.
static SCRIPT_STYLE_COMMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<script\b.*?</script\s*>|<style\b.*?</style\s*>|<!--.*?-->")
        .expect("static regex")
});
static BLOCK_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?(?:br|p|div|li|ul|ol|tr|td|th|h[1-6]|blockquote|table|section|article|hr|pre)\b[^>]*>")
        .expect("static regex")
});
static ANY_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?[A-Za-z!][^>]*>").expect("static regex"));
static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[A-Za-z][A-Za-z0-9]{1,31});")
        .expect("static regex")
});

const NAMED_ENTITIES: &[(&str, char)] = &[
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", ' '),
    ("ndash", '–'),
    ("mdash", '—'),
    ("hellip", '…'),
    ("lsquo", '‘'),
    ("rsquo", '’'),
    ("ldquo", '“'),
    ("rdquo", '”'),
    ("laquo", '«'),
    ("raquo", '»'),
    ("copy", '©'),
    ("reg", '®'),
    ("euro", '€'),
    ("pound", '£'),
    ("middot", '·'),
    ("bull", '•'),
    ("ccedil", 'ç'),
    ("Ccedil", 'Ç'),
    ("ouml", 'ö'),
    ("Ouml", 'Ö'),
    ("uuml", 'ü'),
    ("Uuml", 'Ü'),
];

fn decode_entities(s: &str) -> String {
    ENTITY
        .replace_all(s, |caps: &Captures| {
            let body = &caps[1];
            let decoded =
                if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = body.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    NAMED_ENTITIES
                        .iter()
                        .find(|(n, _)| *n == body)
                        .map(|(_, c)| *c)
                };
            match decoded {
                Some(c) => c.to_string(),
                None => caps[0].to_string(),
            }
        })
        .into_owned()
}

/// Strip HTML (tags, scripts, styles, comments), decode entities once, drop control and
/// zero-width characters, collapse whitespace, and cap at `max_chars` characters.
/// Non-ASCII text (Turkish `ığüşöçİĞÜŞÖÇ` included) is preserved untouched.
pub fn clean(input: &str, max_chars: usize) -> String {
    let s = SCRIPT_STYLE_COMMENT.replace_all(input, " ");
    let s = BLOCK_TAG.replace_all(&s, " ");
    let s = ANY_TAG.replace_all(&s, "");
    let s = decode_entities(&s);
    let filtered: String = s
        .chars()
        .filter(|c| {
            c.is_whitespace()
                || !(c.is_control() || matches!(c, '\u{200b}' | '\u{feff}' | '\u{2060}'))
        })
        .collect();
    let collapsed = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars).trim_end().to_string()
}

/// Longest prefix of `s` with at most `max` characters (never splits a code point).
pub fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// FNV-1a 64-bit hash. Stable across platforms and runs (unlike `DefaultHasher`).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Dedup key derived from content, for items that carry no id or url.
pub fn content_key(title: &str, body: &str) -> String {
    let mut buf = Vec::with_capacity(title.len() + body.len() + 1);
    buf.extend_from_slice(title.as_bytes());
    buf.push(0);
    buf.extend_from_slice(body.as_bytes());
    format!("h:{:016x}", fnv1a64(&buf))
}

/// Percent-encode a query-string component (RFC 3986 unreserved characters kept).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Replace every occurrence of each secret in `text` with `***`.
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(s, "***");
    }
    out
}

/// How a JSON timestamp field is encoded.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimeFormat {
    /// ISO 8601 / RFC 3339 string.
    #[default]
    Rfc3339,
    /// Seconds since the Unix epoch (integer, float or numeric string).
    UnixSeconds,
    /// Milliseconds since the Unix epoch (integer, float or numeric string).
    UnixMillis,
}

impl TimeFormat {
    /// Parse a JSON value. `None` when absent, malformed or out of range.
    pub fn parse(self, v: &Value) -> Option<Timestamp> {
        match self {
            TimeFormat::Rfc3339 => {
                let s = v.as_str()?;
                DateTime::parse_from_rfc3339(s.trim())
                    .ok()
                    .map(|d| d.with_timezone(&Utc))
            }
            TimeFormat::UnixSeconds => unix_to_ts(number_of(v)?, 1_000.0),
            TimeFormat::UnixMillis => unix_to_ts(number_of(v)?, 1.0),
        }
    }
}

fn number_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|f| f.is_finite())
}

/// `value * unit_ms` milliseconds since the epoch.
fn unix_to_ts(value: f64, unit_ms: f64) -> Option<Timestamp> {
    let ms = value * unit_ms;
    if !(-8.0e15..=8.0e15).contains(&ms) {
        return None;
    }
    Utc.timestamp_millis_opt(ms.round() as i64).single()
}

/// Seconds since the epoch as a timestamp (used by Telegram and Reddit).
pub fn from_unix_seconds(secs: f64) -> Option<Timestamp> {
    unix_to_ts(secs, 1_000.0)
}

/// Resolve a JSON pointer (`""` = root) against `v`.
pub fn pointer<'a>(v: &'a Value, ptr: &str) -> Option<&'a Value> {
    v.pointer(ptr)
}

/// Scalar JSON value as a trimmed, non-empty string (strings, numbers, booleans).
pub fn scalar_string(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Finite number from a JSON number or numeric string (exchanges often quote prices).
pub fn scalar_f64(v: &Value) -> Option<f64> {
    number_of(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_tags_scripts_and_decodes_entities_once() {
        let html = "<p>Rates &amp; <b>bonds</b></p><script>alert(1)</script><style>p{}</style><!-- c -->done&nbsp;now";
        assert_eq!(clean(html, 100), "Rates & bonds done now");
        // &amp;lt; must decode to the literal text "&lt;", not to "<".
        assert_eq!(clean("a &amp;lt; b", 100), "a &lt; b");
        // Encoded markup is text, not a tag.
        assert_eq!(clean("&lt;b&gt;x&lt;/b&gt;", 100), "<b>x</b>");
    }

    #[test]
    fn numeric_entities_and_unknown_entities() {
        assert_eq!(clean("&#350;irket &#x131;", 100), "Şirket ı");
        assert_eq!(clean("&bogus; &#99999999;", 100), "&bogus; &#99999999;");
    }

    #[test]
    fn keeps_turkish_characters_and_stray_angle_brackets() {
        let s = "TCMB faiz kararı: İstanbul’da ığüşöç İĞÜŞÖÇ; 3 < 5 ve 7 > 2";
        assert_eq!(clean(s, 200), s);
    }

    #[test]
    fn collapses_whitespace_and_removes_invisibles() {
        assert_eq!(
            clean("a \n\t b\u{200b}c\u{0007}  d\u{00a0}e", 100),
            "a bc d e"
        );
    }

    #[test]
    fn caps_on_char_boundary() {
        assert_eq!(clean("şşşşş", 3), "şşş");
        assert_eq!(clean("ab cd", 3), "ab");
        assert_eq!(truncate_chars("héllo", 2), "hé");
    }

    #[test]
    fn url_encoding() {
        assert_eq!(
            url_encode("cat:cs.CR AND all:ECDSA"),
            "cat%3Acs.CR%20AND%20all%3AECDSA"
        );
        assert_eq!(url_encode("faiz kararı"), "faiz%20karar%C4%B1");
    }

    #[test]
    fn time_formats() {
        let t = TimeFormat::Rfc3339
            .parse(&json!("2026-03-11T09:00:00+03:00"))
            .unwrap();
        assert_eq!(t.to_rfc3339(), "2026-03-11T06:00:00+00:00");
        let s = TimeFormat::UnixSeconds
            .parse(&json!(1_773_219_600))
            .unwrap();
        let ms = TimeFormat::UnixMillis
            .parse(&json!("1773219600000"))
            .unwrap();
        assert_eq!(s, ms);
        assert!(TimeFormat::Rfc3339.parse(&json!("yesterday")).is_none());
        assert!(TimeFormat::UnixSeconds.parse(&json!(f64::NAN)).is_none());
        assert!(TimeFormat::UnixSeconds.parse(&json!(1.0e30)).is_none());
    }

    #[test]
    fn hashing_is_stable() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(content_key("a", "b"), content_key("a", "b"));
        assert_ne!(content_key("a", "b"), content_key("ab", ""));
    }

    #[test]
    fn redaction() {
        assert_eq!(
            redact("GET /bot123:ABC/getUpdates", &["123:ABC"]),
            "GET /bot***/getUpdates"
        );
        assert_eq!(redact("x", &[""]), "x");
    }
}
