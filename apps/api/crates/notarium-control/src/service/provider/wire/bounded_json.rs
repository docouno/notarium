//! Bound the parsed tree before allocating it, including ignored extensions.
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;

#[derive(Clone, Copy)]
pub(super) struct JsonLimits {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub max_string_bytes: usize,
    pub max_key_bytes: usize,
}

pub(super) fn parse(bytes: &[u8], nodes: usize) -> Result<Value, serde_json::Error> {
    parse_with_limits(
        bytes,
        JsonLimits {
            max_nodes: nodes,
            max_depth: 16,
            max_string_bytes: 65_536,
            max_key_bytes: 256,
        },
    )
}

pub(super) fn parse_with_limits(
    bytes: &[u8],
    limits: JsonLimits,
) -> Result<Value, serde_json::Error> {
    let mut nodes = limits.max_nodes;
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = Seed {
        nodes: &mut nodes,
        depth: 0,
        limits,
    }
    .deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(value)
}
struct Seed<'a> {
    nodes: &'a mut usize,
    depth: usize,
    limits: JsonLimits,
}
impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, decoder: D) -> Result<Value, D::Error> {
        if *self.nodes == 0 || self.depth > self.limits.max_depth {
            return Err(de::Error::custom("provider JSON budget exceeded"));
        }
        *self.nodes -= 1;
        decoder.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Seed<'_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bounded provider JSON")
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite provider number"))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        if value.len() > self.limits.max_string_bytes {
            return Err(de::Error::custom("provider string budget exceeded"));
        }
        Ok(Value::String(value.into()))
    }
    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        if value.len() > self.limits.max_string_bytes {
            return Err(de::Error::custom("provider string budget exceeded"));
        }
        Ok(Value::String(value))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(Seed {
            nodes: self.nodes,
            depth: self.depth + 1,
            limits: self.limits,
        })? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if key.len() > self.limits.max_key_bytes || values.contains_key(&key) {
                return Err(de::Error::custom("invalid provider field"));
            }
            values.insert(
                key,
                map.next_value_seed(Seed {
                    nodes: self.nodes,
                    depth: self.depth + 1,
                    limits: self.limits,
                })?,
            );
        }
        Ok(Value::Object(values))
    }
}
