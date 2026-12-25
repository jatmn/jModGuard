//! Discord snowflake ID serde helpers.
//!
//! JavaScript `Number` / JSON numbers cannot represent snowflakes above
//! `Number.MAX_SAFE_INTEGER` (2^53−1). Wire format for WebUI I/O is **strings**;
//! historical DB JSON may still store bare integers — accept both.

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Deserialize a single Discord snowflake from a JSON string or integer.
pub fn de_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    struct U64Visitor;
    impl<'de> Visitor<'de> for U64Visitor {
        type Value = u64;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a Discord snowflake as a string or integer")
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<u64, E> {
            Ok(v)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<u64, E> {
            u64::try_from(v).map_err(E::custom)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<u64, E> {
            v.trim().parse().map_err(E::custom)
        }
    }
    deserializer.deserialize_any(U64Visitor)
}

/// Deserialize an `i64` snowflake (channel IDs in DB) from string or integer.
pub fn de_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    struct I64Visitor;
    impl<'de> Visitor<'de> for I64Visitor {
        type Value = i64;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a Discord snowflake as a string or integer")
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<i64, E> {
            i64::try_from(v).map_err(E::custom)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<i64, E> {
            Ok(v)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<i64, E> {
            v.trim().parse().map_err(E::custom)
        }
    }
    deserializer.deserialize_any(I64Visitor)
}

/// Serialize a snowflake as a decimal string (safe for JS `JSON.parse`).
pub fn ser_u64_str<S>(v: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(itoa::Buffer::new().format(*v))
}

/// Serialize an `i64` snowflake as a decimal string.
pub fn ser_i64_str<S>(v: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(itoa::Buffer::new().format(*v))
}

/// Serialize `Option<i64>` snowflakes as string or JSON null.
pub fn ser_opt_i64_str<S>(v: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match v {
        Some(id) => serializer.serialize_some(itoa::Buffer::new().format(*id)),
        None => serializer.serialize_none(),
    }
}

/// Deserialize `Option<i64>` from null, string, or integer.
pub fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptVisitor;
    impl<'de> Visitor<'de> for OptVisitor {
        type Value = Option<i64>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("null or a Discord snowflake as a string or integer")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Option<i64>, E> {
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> Result<Option<i64>, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Option<i64>, D2::Error> {
            de_i64(deserializer).map(Some)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Option<i64>, E> {
            i64::try_from(v).map(Some).map_err(E::custom)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Option<i64>, E> {
            Ok(Some(v))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Option<i64>, E> {
            v.trim().parse().map(Some).map_err(E::custom)
        }
    }
    deserializer.deserialize_any(OptVisitor)
}

/// Deserialize `Option<u64>` from null, string, or integer (query/JSON).
pub fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptVisitor;
    impl<'de> Visitor<'de> for OptVisitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("null or a Discord snowflake as a string or integer")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Option<u64>, E> {
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> Result<Option<u64>, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Option<u64>, D2::Error> {
            de_u64(deserializer).map(Some)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Option<u64>, E> {
            Ok(Some(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Option<u64>, E> {
            u64::try_from(v).map(Some).map_err(E::custom)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Option<u64>, E> {
            let t = v.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse().map(Some).map_err(E::custom)
        }
    }
    deserializer.deserialize_any(OptVisitor)
}

/// Deserialize `Vec<u64>` where each element may be a string or integer.
pub fn de_u64_vec<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct VecVisitor;
    impl<'de> Visitor<'de> for VecVisitor {
        type Value = Vec<u64>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an array of Discord snowflakes (string or integer)")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u64>, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(v) = seq.next_element::<Snowflake>()? {
                out.push(v.0);
            }
            Ok(out)
        }
    }
    deserializer.deserialize_seq(VecVisitor)
}

/// Serialize `Vec<u64>` as an array of decimal strings.
pub fn ser_u64_vec_str<S>(v: &[u64], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut seq = serializer.serialize_seq(Some(v.len()))?;
    for id in v {
        seq.serialize_element(&Snowflake(*id))?;
    }
    seq.end()
}

/// Transparent u64 that serializes as a string and deserializes from string|int.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Snowflake(pub u64);

impl Serialize for Snowflake {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ser_u64_str(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Snowflake {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(de_u64(deserializer)?))
    }
}

impl From<u64> for Snowflake {
    fn from(v: u64) -> Self {
        Self(v)
    }
}

impl From<Snowflake> for u64 {
    fn from(v: Snowflake) -> Self {
        v.0
    }
}

/// JavaScript `Number.MAX_SAFE_INTEGER` (2^53−1). Integers above this lose
/// precision when `JSON.parse`d in the browser.
pub const JS_MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;

/// Recursively rewrite JSON integers that exceed JS safe integer range as
/// decimal strings. Used for audit-event `data` blobs so the WebUI can
/// `JSON.parse` without corrupting Discord snowflakes (`channel_id`,
/// `message_id`, …). Values already strings / small numbers are unchanged.
pub fn stringify_js_unsafe_integers(value: &serde_json::Value) -> serde_json::Value {
    let mut result = value.clone();
    stringify_in_place(&mut result);
    result
}

fn stringify_in_place(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Object(map) => map.values_mut().for_each(stringify_in_place),
        Value::Array(items) => items.iter_mut().for_each(stringify_in_place),
        Value::Number(n)
            if n.as_u64().is_some_and(|v| v > JS_MAX_SAFE_INTEGER)
                || n.as_i64()
                    .is_some_and(|v| v.unsigned_abs() > JS_MAX_SAFE_INTEGER) =>
        {
            *value = Value::String(n.to_string());
        }
        _ => {}
    }
}

/// Parse a stored event-data JSON string and rewrite unsafe integers for the
/// WebUI wire. Non-JSON blobs are returned unchanged.
pub fn wire_safe_event_data_json(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(mut value) => {
            stringify_in_place(&mut value);
            value.to_string()
        }
        Err(_) => raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stringify_js_unsafe_integers_rewrites_snowflakes_only() {
        let v = json!({
            "channel_id": 9007199254740993u64,
            "message_id": 99,
            "nested": { "id": 9007199254740994u64 },
            "list": [1, 9007199254740995u64],
            "name": "ok",
            "flag": true,
        });
        let out = stringify_js_unsafe_integers(&v);
        assert_eq!(out["channel_id"], "9007199254740993");
        assert_eq!(out["message_id"], 99);
        assert_eq!(out["nested"]["id"], "9007199254740994");
        assert_eq!(out["list"][0], 1);
        assert_eq!(out["list"][1], "9007199254740995");
        assert_eq!(out["name"], "ok");
        assert_eq!(out["flag"], true);
    }
}
