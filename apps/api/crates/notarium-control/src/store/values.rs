//! Primitive decoding shared by persisted admission and runtime projection.
use crate::error::invalid;
use notarium_core::{
    error::{PortError, ValidationReason},
    value::Timestamp,
};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::fmt;

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictValue;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value without duplicate object keys")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::from(v)))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictValue(Value::Number(n)))
                    .ok_or_else(|| de::Error::custom("non-finite JSON number"))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v)))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(elem) = seq.next_element::<StrictValue>()? {
                    out.push(elem.0);
                }
                Ok(StrictValue(Value::Array(out)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Map::new();
                while let Some((k, v)) = map.next_entry::<String, StrictValue>()? {
                    if out.insert(k, v.0).is_some() {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                }
                Ok(StrictValue(Value::Object(out)))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}

fn parse_strict_json(source: &str) -> Result<Value, PortError> {
    let mut de = serde_json::Deserializer::from_str(source);
    let StrictValue(val) =
        StrictValue::deserialize(&mut de).map_err(|_| invalid(ValidationReason::InvalidState))?;
    de.end()
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    Ok(val)
}

fn is_exact_json(original: &Value, typed: &Value) -> bool {
    match (original, typed) {
        (Value::Object(orig), Value::Object(typ)) => {
            orig.len() == typ.len()
                && orig
                    .iter()
                    .all(|(key, val)| typ.get(key).is_some_and(|tval| is_exact_json(val, tval)))
        }
        (Value::Array(orig), Value::Array(typ)) => {
            orig.len() == typ.len()
                && orig
                    .iter()
                    .zip(typ)
                    .all(|(oval, tval)| is_exact_json(oval, tval))
        }
        (orig, typ) => orig == typ,
    }
}

/// Preserve the complete typed structure via a single strict text parse that
/// rejects duplicate JSON object keys, unknown fields, and omitted fields in
/// persisted JSON.
pub(crate) fn closed_json<T: DeserializeOwned + Serialize>(source: &str) -> Result<T, PortError> {
    if source.len() > 65536 {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let original = parse_strict_json(source)?;
    let value = T::deserialize(&original).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let typed =
        serde_json::to_value(&value).map_err(|_| invalid(ValidationReason::InvalidState))?;
    if !is_exact_json(&original, &typed) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(value)
}

/// Cron slots are whole UTC seconds representable by the core Timestamp type.
/// Chrono alone accepts a wider year range, and an SQL i64 is wider still.
pub(crate) fn schedule_timestamp(milliseconds: i64) -> Result<Timestamp, PortError> {
    if milliseconds % 1000 != 0 {
        return Err(invalid(ValidationReason::InvalidTimestamp));
    }
    let date = chrono::DateTime::from_timestamp_millis(milliseconds)
        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
    Ok(Timestamp::parse(
        &date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )?)
}
