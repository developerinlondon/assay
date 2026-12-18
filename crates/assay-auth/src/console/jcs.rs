//! RFC 8785 JSON Canonicalization Scheme. Keys sort by UTF-16 code units,
//! strings use the ECMAScript escaping serde_json already emits, and
//! numbers use the ECMAScript `Number.prototype.toString` form.

use serde_json::Value;

/// Largest integer an IEEE double holds exactly (2^53).
pub const MAX_SAFE_INTEGER: u64 = 1 << 53;

pub fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write(value, &mut out);
    out
}

fn write(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                write(&map[k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(v, out);
            }
            out.push(']');
        }
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => out.push_str(&i.to_string()),
            (_, Some(u), _) => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&es_number(f)),
            _ => out.push_str("null"),
        },
        other => out.push_str(&other.to_string()),
    }
}

/// ECMAScript number to string for a finite double.
pub fn es_number(f: f64) -> String {
    if f == 0.0 {
        return "0".to_string();
    }
    let abs = f.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{f}");
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if exp < 0 { "-" } else { "+" };
    format!("{mantissa}e{sign}{}", exp.abs())
}

/// `Err` naming the first float or out-of-range integer in `value`.
/// Audit detail must hash the same in every language, so it holds integers
/// no larger than 2^53 and no floats.
pub fn integers_only(value: &Value) -> Result<(), String> {
    match value {
        Value::Number(n) => {
            let ok = n
                .as_i64()
                .is_some_and(|i| i.unsigned_abs() <= MAX_SAFE_INTEGER)
                || n.as_u64().is_some_and(|u| u <= MAX_SAFE_INTEGER);
            if ok {
                Ok(())
            } else {
                Err(format!("number {n} is not an integer within 2^53"))
            }
        }
        Value::Array(items) => items.iter().try_for_each(integers_only),
        Value::Object(map) => map.values().try_for_each(integers_only),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// RFC 8785 appendix B number vectors (as IEEE doubles).
    #[test]
    fn numbers_match_rfc8785_appendix_b() {
        let cases: [(f64, &str); 10] = [
            (0.0, "0"),
            (-0.0, "0"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (9007199254740992.0, "9007199254740992"),
            (295147905179352830000.0, "295147905179352830000"),
            (1e21, "1e+21"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (-1e-7, "-1e-7"),
        ];
        for (f, want) in cases {
            assert_eq!(es_number(f), want, "{f:e}");
        }
    }

    #[test]
    fn rfc8785_section_3_2_2_sample_sorts_and_escapes() {
        let input = json!({
            "numbers": [333333333.3333333, 1e30, 4.5, 0.002, 1e-27],
            "string": "\u{20ac}$\u{000F}\u{000a}A'\u{0042}\u{0022}\u{005c}\\\"/",
            "literals": [null, true, false],
        });
        assert_eq!(
            canonical(&input),
            r#"{"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-27],"string":"€$\u000f\nA'B\"\\\\\"/"}"#
        );
    }

    #[test]
    fn keys_sort_by_utf16_code_units() {
        let v = json!({ "\u{20ac}": 1, "\r": 2, "\u{fb33}": 3, "1": 4, "\u{1f600}": 5, "\u{0080}": 6, "\u{00f6}": 7 });
        assert_eq!(
            canonical(&v),
            "{\"\\r\":2,\"1\":4,\"\u{0080}\":6,\"\u{00f6}\":7,\"\u{20ac}\":1,\"\u{1f600}\":5,\"\u{fb33}\":3}"
        );
    }

    #[test]
    fn audit_detail_refuses_floats_and_huge_integers() {
        assert!(integers_only(&json!({ "a": [1, -2, 9007199254740992u64] })).is_ok());
        assert!(integers_only(&json!({ "a": 1.5 })).is_err());
        assert!(integers_only(&json!({ "a": 9007199254740993u64 })).is_err());
    }
}
