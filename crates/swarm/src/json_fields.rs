//! Validate JSON keys and read Go-compatible fields without changing raw value bytes.
use serde::de::{DeserializeOwned, IgnoredAny};
use std::{collections::BTreeMap, io};

fn json_space(text: &str) -> &str {
    text.trim_start_matches([' ', '\n', '\r', '\t'])
}

fn next_json<T: DeserializeOwned>(input: &str) -> io::Result<(T, &str, &str)> {
    let mut stream = serde_json::Deserializer::from_str(input).into_iter::<T>();
    let value = stream
        .next()
        .ok_or_else(|| io::Error::other("missing Go JSON value"))??;
    let (raw, rest) = input.split_at(stream.byte_offset());
    Ok((value, raw, json_space(rest)))
}

pub(crate) fn object_fields(text: &str) -> io::Result<BTreeMap<String, &str>> {
    let mut rest = json_space(text)
        .strip_prefix('{')
        .map(json_space)
        .ok_or_else(|| io::Error::other("Go metadata must be a JSON object"))?;
    let mut fields = BTreeMap::new();
    if !rest.starts_with('}') {
        loop {
            let (key, _, after_key) = next_json::<String>(rest)?;
            let after_colon = after_key
                .strip_prefix(':')
                .map(json_space)
                .ok_or_else(|| io::Error::other("missing Go metadata field separator"))?;
            let (_, raw, after_value) = next_json::<IgnoredAny>(after_colon)?;
            if fields.insert(key, raw).is_some() {
                return Err(io::Error::other("duplicate Go metadata field"));
            }
            if let Some(after_comma) = after_value.strip_prefix(',') {
                rest = json_space(after_comma);
            } else {
                rest = after_value;
                break;
            }
        }
    }
    if rest.strip_prefix('}').map(json_space) != Some("") {
        return Err(io::Error::other("invalid Go metadata object boundary"));
    }
    Ok(fields)
}

/// serde_json::Value alone would overwrite duplicate fields before checking the contract.
pub(crate) fn unique_keys(raw: &str) -> bool {
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    struct Unique;
    impl<'de> serde::Deserialize<'de> for Unique {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct Scan;
            impl<'de> Visitor<'de> for Scan {
                type Value = Unique;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a unique-key JSON value")
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
                    Ok(Unique)
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
                    while seq.next_element::<Unique>()?.is_some() {}
                    Ok(Unique)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
                    let mut keys = std::collections::BTreeSet::new();
                    while let Some((key, _)) = map.next_entry::<String, Unique>()? {
                        if !keys.insert(key) {
                            return Err(de::Error::custom("duplicate field"));
                        }
                    }
                    Ok(Unique)
                }
            }
            d.deserialize_any(Scan)
        }
    }
    serde_json::from_str::<Unique>(raw).is_ok()
}
