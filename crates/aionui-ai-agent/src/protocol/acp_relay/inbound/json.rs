//! Read peer JSON without normalizing duplicate names or serde_json's private value tokens.
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

const WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// Read a syntactic JSON value without interpreting opaque data or requiring
/// its numbers to fit serde_json::Number. RawValue capture changed in 1.0.157.
fn split(input: &str) -> Option<(&str, &str)> {
    let mut values = serde_json::Deserializer::from_str(input).into_iter::<de::IgnoredAny>();
    values.next()?.ok()?;
    let (raw, tail) = input.split_at(values.byte_offset());
    Some((raw, tail.trim_start_matches(WHITESPACE)))
}

/// The members of a JSON object, or `None` if it repeats a name or uses a
/// serde_json private name.
pub(in crate::protocol) fn fields(raw: &str) -> Option<BTreeMap<String, &str>> {
    let mut input = raw
        .trim_matches(WHITESPACE)
        .strip_prefix('{')?
        .trim_start_matches(WHITESPACE);
    let mut fields = BTreeMap::new();
    if input == "}" {
        return Some(fields);
    }
    loop {
        let (name, tail) = split(input)?;
        let name: String = serde_json::from_str(name).ok()?;
        let (value, tail) = split(tail.strip_prefix(':')?.trim_start_matches(WHITESPACE))?;
        if name.starts_with("$serde_json::private::") || fields.insert(name, value).is_some() {
            return None;
        }
        match tail.strip_prefix(',') {
            Some(next) => input = next.trim_start_matches(WHITESPACE),
            None => return (tail == "}").then_some(fields),
        }
    }
}

/// The raw text of each member of a JSON array.
pub(in crate::protocol) fn batch(raw: &str) -> Option<Vec<&str>> {
    let mut input = raw
        .trim_matches(WHITESPACE)
        .strip_prefix('[')?
        .trim_start_matches(WHITESPACE);
    let mut entries = Vec::new();
    if input == "]" {
        return Some(entries);
    }
    loop {
        let (member, tail) = split(input)?;
        entries.push(member);
        match tail.strip_prefix(',') {
            Some(next) => input = next.trim_start_matches(WHITESPACE),
            None => return (tail == "]").then_some(entries),
        }
    }
}

pub(in crate::protocol) fn value(raw: &str) -> Option<Value> {
    serde_json::from_str::<UniqueValue>(raw).ok().map(|v| v.0)
}

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Json;
        impl<'de> Visitor<'de> for Json {
            type Value = UniqueValue;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value with unique object members")
            }
            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(value)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|n| UniqueValue(Value::Number(n)))
                    .ok_or_else(|| de::Error::custom("nonfinite number"))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<UniqueValue>()? {
                    values.push(value.0);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.starts_with("$serde_json::private::") || values.contains_key(&key) {
                        return Err(de::Error::custom("invalid object member"));
                    }
                    values.insert(key, map.next_value::<UniqueValue>()?.0);
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        d.deserialize_any(Json)
    }
}
