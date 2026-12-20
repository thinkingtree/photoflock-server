//! JSON as the PhotoFlock apps write it.
//!
//! The apps write keys sorted and slashes unescaped, compact or pretty (two-space indent), and spell values in ways
//! serde_json doesn't: pretty output puts a space on both sides of the colon (`"a" : 1`), an empty array or object is
//! written over two lines (`[\n\n  ]`), a whole number is written without `.0`, large and small numbers use a two-digit
//! exponent (`1e+16`, `1e-07`), and control characters are escaped as `\u0001`. The golden files in
//! `conformance/format/golden` pin every one of these.

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// A JSON value. Integers are kept apart from doubles so a 64-bit integer (a file size) round-trips exactly, as the
/// apps' integers do.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    /// Keys are kept sorted by their UTF-8 bytes, which is the order the apps' sorted keys take for the ASCII keys every
    /// PhotoFlock format uses.
    Object(BTreeMap<String, Json>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError(pub String);

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JSON: {}", self.0)
    }
}
impl std::error::Error for JsonError {}

impl Json {
    pub fn object() -> Json {
        Json::Object(BTreeMap::new())
    }

    pub fn parse(bytes: &[u8]) -> Result<Json, JsonError> {
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| JsonError(e.to_string()))?;
        Ok(Self::from_serde(value))
    }

    fn from_serde(value: serde_json::Value) -> Json {
        match value {
            serde_json::Value::Null => Json::Null,
            serde_json::Value::Bool(b) => Json::Bool(b),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => Json::Int(i),
                None => Json::Number(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => Json::String(s),
            serde_json::Value::Array(a) => Json::Array(a.into_iter().map(Self::from_serde).collect()),
            serde_json::Value::Object(o) => Json::Object(o.into_iter().map(|(k, v)| (k, Self::from_serde(v))).collect()),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(map) => map.get(key),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }
    /// A number as a double, as the apps read every number.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Int(i) => Some(*i as f64),
            Json::Number(n) => Some(*n),
            _ => None,
        }
    }
    /// An integer: an `Int` value, or a double that is a whole number, as the apps read one.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Int(i) => Some(*i),
            Json::Number(n) if n.fract() == 0.0 && n.abs() < 9.3e18 => Some(*n as i64),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_object(&self) -> Option<&BTreeMap<String, Json>> {
        match self {
            Json::Object(o) => Some(o),
            _ => None,
        }
    }

    /// Compact, as row shards are written (sorted keys, slashes unescaped).
    pub fn to_compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None);
        out
    }

    /// `to_compact` onto the end of `out`: a long list written an item at a time, never whole as a tree.
    pub fn write_compact(&self, out: &mut String) {
        self.write(out, None);
    }

    /// Pretty, as the apps write it (sorted keys, two-space indent, ` : `), without the final newline some files add.
    pub fn to_pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, Some(0));
        out
    }

    fn write(&self, out: &mut String, indent: Option<usize>) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Json::Number(n) => out.push_str(&format_double(*n)),
            Json::String(s) => write_string(out, s),
            Json::Array(items) => {
                out.push('[');
                match indent {
                    None => {
                        for (index, item) in items.iter().enumerate() {
                            if index > 0 {
                                out.push(',');
                            }
                            item.write(out, None);
                        }
                    }
                    Some(level) => {
                        out.push('\n');
                        for (index, item) in items.iter().enumerate() {
                            if index > 0 {
                                out.push_str(",\n");
                            }
                            push_indent(out, level + 1);
                            item.write(out, Some(level + 1));
                        }
                        out.push('\n');
                        push_indent(out, level);
                    }
                }
                out.push(']');
            }
            Json::Object(map) => {
                out.push('{');
                match indent {
                    None => {
                        for (index, (key, value)) in map.iter().enumerate() {
                            if index > 0 {
                                out.push(',');
                            }
                            write_string(out, key);
                            out.push(':');
                            value.write(out, None);
                        }
                    }
                    Some(level) => {
                        out.push('\n');
                        for (index, (key, value)) in map.iter().enumerate() {
                            if index > 0 {
                                out.push_str(",\n");
                            }
                            push_indent(out, level + 1);
                            write_string(out, key);
                            out.push_str(" : ");
                            value.write(out, Some(level + 1));
                        }
                        out.push('\n');
                        push_indent(out, level);
                    }
                }
                out.push('}');
            }
        }
    }
}

fn push_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A double as the apps write it: the shortest digits that read back as the same double, in plain decimal
/// for magnitudes from 0.0001 up to 2^53 (a whole number without `.0`), else with an exponent of at least two digits.
pub fn format_double(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let magnitude = value.abs();
    // Rust's `{:e}` gives the shortest round-trip digits: `1.2345678901234568e20`.
    let scientific = format!("{magnitude:e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("{:e} has an exponent");
    let exponent: i32 = exponent.parse().expect("an integer exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if value < 0.0 { "-" } else { "" };
    if (0.0001..=9_007_199_254_740_992.0).contains(&magnitude) {
        // Plain decimal: place the point `exponent + 1` digits in.
        let point = exponent + 1;
        let text = if point <= 0 {
            format!("0.{}{}", "0".repeat((-point) as usize), digits)
        } else if (point as usize) >= digits.len() {
            format!("{}{}", digits, "0".repeat(point as usize - digits.len()))
        } else {
            format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
        };
        return format!("{sign}{text}");
    }
    let mantissa = if digits.len() == 1 { digits } else { format!("{}.{}", &digits[..1], &digits[1..]) };
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs())
}

/// Builds an object from key and value pairs, skipping `None`s, as the apps leave out absent values.
#[derive(Default)]
pub struct ObjectBuilder(BTreeMap<String, Json>);

impl ObjectBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set(mut self, key: &str, value: impl Into<Json>) -> Self {
        self.0.insert(key.to_string(), value.into());
        self
    }
    pub fn maybe(mut self, key: &str, value: Option<impl Into<Json>>) -> Self {
        if let Some(value) = value {
            self.0.insert(key.to_string(), value.into());
        }
        self
    }
    pub fn build(self) -> Json {
        Json::Object(self.0)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Json::String(value.to_string())
    }
}
impl From<String> for Json {
    fn from(value: String) -> Self {
        Json::String(value)
    }
}
impl From<&String> for Json {
    fn from(value: &String) -> Self {
        Json::String(value.clone())
    }
}
impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Json::Int(value)
    }
}
impl From<i32> for Json {
    fn from(value: i32) -> Self {
        Json::Int(value as i64)
    }
}
impl From<f64> for Json {
    fn from(value: f64) -> Self {
        Json::Number(value)
    }
}
impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Json::Bool(value)
    }
}
impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(value: Vec<T>) -> Self {
        Json::Array(value.into_iter().map(Into::into).collect())
    }
}
impl From<BTreeMap<String, Json>> for Json {
    fn from(value: BTreeMap<String, Json>) -> Self {
        Json::Object(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_are_spelled_as_swift_spells_them() {
        for (value, text) in [
            (1.0, "1"),
            (0.5, "0.5"),
            (1e-7, "1e-07"),
            (1700000000.5, "1700000000.5"),
            (9007199254740992.0, "9007199254740992"),
            (1e16, "1e+16"),
            (1.2345678901234568e20, "1.2345678901234568e+20"),
            (-0.0001, "-0.0001"),
            (2.5e-5, "2.5e-05"),
            (-28800.0, "-28800"),
        ] {
            assert_eq!(format_double(value), text);
        }
    }

    #[test]
    fn empty_containers_take_two_lines_when_pretty() {
        let value = ObjectBuilder::new().set("a", Json::Array(vec![])).set("b", Json::object()).build();
        assert_eq!(value.to_pretty(), "{\n  \"a\" : [\n\n  ],\n  \"b\" : {\n\n  }\n}");
        assert_eq!(value.to_compact(), "{\"a\":[],\"b\":{}}");
    }
}
