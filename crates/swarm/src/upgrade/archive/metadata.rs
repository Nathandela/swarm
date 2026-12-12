use super::METADATA_LIMIT;
use crate::json_fields::unique_keys;
use crate::upgrade::invalid;
use serde::de::DeserializeOwned;
use std::io;

pub(in crate::upgrade) fn check_size(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > METADATA_LIMIT {
        return Err(invalid("release metadata exceeds its size limit"));
    }
    // Bound decoded fan-out before allocating maps or arrays, including many tiny entries.
    let separators = bytes
        .iter()
        .filter(|&&b| matches!(b, b':' | b',' | b'[' | b'{'))
        .count();
    if separators > super::MAX_MEMBERS * 8 {
        return Err(invalid("too many release metadata fields"));
    }
    Ok(())
}

pub(in crate::upgrade) fn parse<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    check_size(bytes)?;
    let raw = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    if !raw.trim_start().starts_with('{') || !unique_keys(raw) {
        return Err(invalid("invalid or duplicate release metadata fields"));
    }
    Ok(serde_json::from_str(raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn release_objects_require_unique_decoded_keys_at_every_depth() {
        for input in [
            r#"{"swarm":"x","swarm":"y"}"#,
            r#"{"media":{"node":1,"\u006eode":2}}"#,
            r#"{"notices":[{"file":"a","file":"b"}]}"#,
            "{} {}",
            "[]",
        ] {
            assert!(parse::<Value>(input.as_bytes()).is_err());
        }
        let dense = format!(
            r#"{{"unused":[{}0]}}"#,
            "0,".repeat(super::super::MAX_MEMBERS * 8)
        );
        assert!(parse::<Value>(dense.as_bytes()).is_err());
        let mut bytes = br#"{"x":{"hash":"a"},"y":{"hash":"b"}}"#.to_vec();
        bytes.resize(METADATA_LIMIT, b' ');
        assert_eq!(parse::<Value>(&bytes).unwrap()["y"]["hash"], "b");
        bytes.push(b' ');
        assert!(parse::<Value>(&bytes).is_err());
    }
}
