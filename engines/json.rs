//! Keep the first repeated field so callers can refuse ambiguous options and tool arguments.
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::fmt;

pub fn parse_json(input: &[u8]) -> serde_json::Result<(Value, Option<String>)> {
    serde_json::from_slice(input).map(|Parsed(value, duplicate)| (value, duplicate))
}

struct Parsed(Value, Option<String>);

impl<'de> Deserialize<'de> for Parsed {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(Fields)
    }
}

struct Fields;

impl<'de> Visitor<'de> for Fields {
    type Value = Parsed;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Parsed, A::Error> {
        let mut object = serde_json::Map::new();
        let mut duplicate = None;
        while let Some((name, Parsed(value, repeated))) = map.next_entry::<String, Parsed>()? {
            if object.contains_key(&name) {
                duplicate.get_or_insert(name);
                continue;
            }
            if let Some(field) = repeated {
                duplicate.get_or_insert_with(|| format!("{name}.{field}"));
            }
            object.insert(name, value);
        }
        Ok(Parsed(Value::Object(object), duplicate))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Parsed, A::Error> {
        let mut items = Vec::new();
        let mut duplicate = None;
        while let Some(Parsed(value, repeated)) = seq.next_element()? {
            if let Some(field) = repeated {
                duplicate.get_or_insert_with(|| format!("{}.{field}", items.len()));
            }
            items.push(value);
        }
        Ok(Parsed(Value::Array(items), duplicate))
    }

    fn visit_unit<E>(self) -> Result<Parsed, E> {
        Ok(Parsed(Value::Null, None))
    }

    fn visit_str<E>(self, v: &str) -> Result<Parsed, E> {
        Ok(Parsed(v.into(), None))
    }

    fn visit_bool<E>(self, v: bool) -> Result<Parsed, E> {
        Ok(Parsed(v.into(), None))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Parsed, E> {
        Ok(Parsed(v.into(), None))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Parsed, E> {
        Ok(Parsed(v.into(), None))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Parsed, E> {
        Ok(Parsed(v.into(), None))
    }
}
