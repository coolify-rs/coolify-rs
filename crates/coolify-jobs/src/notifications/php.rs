//! Small PHP helpers the notification classes and views use.

use serde_json::Value;

/// `e()`: `htmlspecialchars($v, ENT_QUOTES | ENT_SUBSTITUTE, 'UTF-8', true)`.
pub fn e(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#039;"),
            c => out.push(c),
        }
    }
    out
}

/// A PHP value in a boolean context: `null`, `""` and `"0"` are false.
pub fn truthy(s: Option<&str>) -> bool {
    s.is_some_and(|s| !s.is_empty() && s != "0")
}

/// `ucfirst()`: only an ASCII first byte changes.
pub fn ucfirst(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {
            let mut out = c.to_ascii_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        _ => s.to_owned(),
    }
}

/// `trim()` with PHP's default character list.
pub fn php_trim(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0B'])
}

/// A JSON value interpolated into a PHP string.
pub fn php_string(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(false) => String::new(),
        Value::Bool(true) => "1".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) => "Array".to_owned(),
        Value::Object(_) => "Array".to_owned(),
    }
}

/// `$v ?? false` in a boolean context.
pub fn value_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) => truthy(Some(s)),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `filled()`.
pub fn filled(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !php_trim(s).is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    }
}

/// East Asian Wide and Fullwidth code points (Unicode 16) count double in `mb_strwidth`.
fn char_width(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x231A..=0x231B
        | 0x2329..=0x232A
        | 0x23E9..=0x23EC
        | 0x23F0..=0x23F0
        | 0x23F3..=0x23F3
        | 0x25FD..=0x25FE
        | 0x2614..=0x2615
        | 0x2630..=0x2637
        | 0x2648..=0x2653
        | 0x267F..=0x267F
        | 0x268A..=0x268F
        | 0x2693..=0x2693
        | 0x26A1..=0x26A1
        | 0x26AA..=0x26AB
        | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5
        | 0x26CE..=0x26CE
        | 0x26D4..=0x26D4
        | 0x26EA..=0x26EA
        | 0x26F2..=0x26F3
        | 0x26F5..=0x26F5
        | 0x26FA..=0x26FA
        | 0x26FD..=0x26FD
        | 0x2705..=0x2705
        | 0x270A..=0x270B
        | 0x2728..=0x2728
        | 0x274C..=0x274C
        | 0x274E..=0x274E
        | 0x2753..=0x2755
        | 0x2757..=0x2757
        | 0x2795..=0x2797
        | 0x27B0..=0x27B0
        | 0x27BF..=0x27BF
        | 0x2B1B..=0x2B1C
        | 0x2B50..=0x2B50
        | 0x2B55..=0x2B55
        | 0x2E80..=0x2E99
        | 0x2E9B..=0x2EF3
        | 0x2F00..=0x2FD5
        | 0x2FF0..=0x303E
        | 0x3041..=0x3096
        | 0x3099..=0x30FF
        | 0x3105..=0x312F
        | 0x3131..=0x318E
        | 0x3190..=0x31E5
        | 0x31EF..=0x321E
        | 0x3220..=0x3247
        | 0x3250..=0xA48C
        | 0xA490..=0xA4C6
        | 0xA960..=0xA97C
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE52
        | 0xFE54..=0xFE66
        | 0xFE68..=0xFE6B
        | 0xFF01..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x16FE0..=0x16FE4
        | 0x16FF0..=0x16FF1
        | 0x17000..=0x187F7
        | 0x18800..=0x18CD5
        | 0x18CFF..=0x18D08
        | 0x1AFF0..=0x1AFF3
        | 0x1AFF5..=0x1AFFB
        | 0x1AFFD..=0x1AFFE
        | 0x1B000..=0x1B122
        | 0x1B132..=0x1B132
        | 0x1B150..=0x1B152
        | 0x1B155..=0x1B155
        | 0x1B164..=0x1B167
        | 0x1B170..=0x1B2FB
        | 0x1D300..=0x1D356
        | 0x1D360..=0x1D376
        | 0x1F004..=0x1F004
        | 0x1F0CF..=0x1F0CF
        | 0x1F18E..=0x1F18E
        | 0x1F191..=0x1F19A
        | 0x1F200..=0x1F202
        | 0x1F210..=0x1F23B
        | 0x1F240..=0x1F248
        | 0x1F250..=0x1F251
        | 0x1F260..=0x1F265
        | 0x1F300..=0x1F320
        | 0x1F32D..=0x1F335
        | 0x1F337..=0x1F37C
        | 0x1F37E..=0x1F393
        | 0x1F3A0..=0x1F3CA
        | 0x1F3CF..=0x1F3D3
        | 0x1F3E0..=0x1F3F0
        | 0x1F3F4..=0x1F3F4
        | 0x1F3F8..=0x1F43E
        | 0x1F440..=0x1F440
        | 0x1F442..=0x1F4FC
        | 0x1F4FF..=0x1F53D
        | 0x1F54B..=0x1F54E
        | 0x1F550..=0x1F567
        | 0x1F57A..=0x1F57A
        | 0x1F595..=0x1F596
        | 0x1F5A4..=0x1F5A4
        | 0x1F5FB..=0x1F64F
        | 0x1F680..=0x1F6C5
        | 0x1F6CC..=0x1F6CC
        | 0x1F6D0..=0x1F6D2
        | 0x1F6D5..=0x1F6D7
        | 0x1F6DC..=0x1F6DF
        | 0x1F6EB..=0x1F6EC
        | 0x1F6F4..=0x1F6FC
        | 0x1F7E0..=0x1F7EB
        | 0x1F7F0..=0x1F7F0
        | 0x1F90C..=0x1F93A
        | 0x1F93C..=0x1F945
        | 0x1F947..=0x1F9FF
        | 0x1FA70..=0x1FA7C
        | 0x1FA80..=0x1FA89
        | 0x1FA8F..=0x1FAC6
        | 0x1FACE..=0x1FADC
        | 0x1FADF..=0x1FAE9
        | 0x1FAF0..=0x1FAF8
        | 0x20000..=0x2FFFD
        | 0x30000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// `Str::limit($value, $limit)`.
pub fn str_limit(s: &str, limit: usize) -> String {
    str_limit_end(s, limit, "...")
}

/// `Str::limit($value, $limit, $end)`.
pub fn str_limit_end(s: &str, limit: usize, end: &str) -> String {
    if s.chars().map(char_width).sum::<usize>() <= limit {
        return s.to_owned();
    }
    let mut width = 0;
    let mut cut = 0;
    for (i, c) in s.char_indices() {
        width += char_width(c);
        if width > limit {
            cut = i;
            break;
        }
    }
    format!(
        "{}{end}",
        s[..cut].trim_end_matches([' ', '\t', '\n', '\r', '\0', '\x0B'])
    )
}

/// `clone_resource_name($name, $uuid)`: the source name without the `-clone-<id>` suffixes of
/// earlier clones, then a new suffix, so the name stays within the 255 characters of the column.
pub fn clone_resource_name(name: &str, uuid: &str) -> String {
    static EARLIER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(-clone-[a-z0-9]{7,})+$").unwrap_or_else(|_| unreachable!())
    });
    let suffix = format!("-clone-{uuid}");
    let base = EARLIER.replace(name, "");
    format!(
        "{}{suffix}",
        str_limit_end(&base, 255usize.saturating_sub(suffix.len()), "")
    )
}

/// `Symfony\Component\HttpFoundation\Response::$statusTexts`, 4xx part.
pub fn client_status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        _ => "Client Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_names_replace_earlier_suffixes() {
        let uuid = "abcdefghijklmnopqrstuvwx";
        assert_eq!(
            clone_resource_name("db", uuid),
            "db-clone-abcdefghijklmnopqrstuvwx"
        );
        assert_eq!(
            clone_resource_name("db-clone-q1w2e3r4t5y6u7i8o9p0a1s2-clone-zzzzzzz", uuid),
            "db-clone-abcdefghijklmnopqrstuvwx"
        );
        // A short `-clone-x` is part of the name.
        assert_eq!(
            clone_resource_name("my-clone-x", uuid),
            "my-clone-x-clone-abcdefghijklmnopqrstuvwx"
        );
        let long = "a".repeat(300);
        let name = clone_resource_name(&long, uuid);
        assert_eq!(name.len(), 255);
        assert!(name.ends_with("-clone-abcdefghijklmnopqrstuvwx"));
    }

    #[test]
    fn escapes_like_blade() {
        assert_eq!(e(r#"a&b<c>"d'"#), "a&amp;b&lt;c&gt;&quot;d&#039;");
    }

    #[test]
    fn limit_counts_wide_characters_double() {
        assert_eq!(str_limit("abc", 3), "abc");
        assert_eq!(str_limit("abc d", 4), "abc...");
        assert_eq!(str_limit("日本語", 4), "日本...");
        // East Asian Wide symbols and emoji count two columns, like PHP `mb_strwidth`.
        assert_eq!(str_limit("😀😀", 2), "😀...");
        assert_eq!(str_limit("⏰x", 2), "⏰...");
    }

    #[test]
    fn ucfirst_ascii_only() {
        assert_eq!(ucfirst("ubuntu"), "Ubuntu");
        assert_eq!(ucfirst("éa"), "éa");
    }
}
