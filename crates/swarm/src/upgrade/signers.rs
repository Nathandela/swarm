//! The installed root can sign releases directly or authorize release signers.
use super::invalid;
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::BTreeSet,
    io,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const FILE: &str = "release-signers.json";
pub(super) const LIMIT: usize = 8192;
const CONTEXT: &[u8] = b"swarm-release-signers-v1\n";
const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    authorization: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authorization {
    format: u8,
    expires: i64,
    keys: Vec<String>,
}

fn root_key(pem: &str) -> io::Result<[u8; 32]> {
    let body = pem
        .trim()
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|s| s.strip_suffix("-----END PUBLIC KEY-----"))
        .ok_or_else(|| invalid("expected a pinned Ed25519 public key"))?;
    let der = STANDARD
        .decode(body.split_whitespace().collect::<String>())
        .map_err(io::Error::other)?;
    der.strip_prefix(ED25519_SPKI)
        .and_then(|raw| raw.try_into().ok())
        .ok_or_else(|| invalid("expected a pinned Ed25519 public key"))
}

fn verifies(key: &[u8; 32], bytes: &[u8], signature: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(bytes, signature)
        .is_ok()
}

fn object<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid(
            "release signer authorization must be a JSON object",
        ));
    }
    Ok(serde_json::from_slice(bytes)?)
}

fn authorized_keys(root: &[u8; 32], document: &[u8], now: u64) -> io::Result<BTreeSet<[u8; 32]>> {
    let envelope: Envelope = object(document)?;
    let authorization = STANDARD
        .decode(envelope.authorization)
        .map_err(|_| invalid("invalid release signer authorization encoding"))?;
    let signature = STANDARD
        .decode(envelope.signature)
        .map_err(|_| invalid("invalid release signer authorization signature encoding"))?;
    if !verifies(root, &[CONTEXT, &authorization].concat(), &signature) {
        return Err(invalid(
            "release signer authorization did not verify with the pinned key",
        ));
    }

    let policy: Authorization = object(&authorization)?;
    if policy.format != 1 || !(1..=8).contains(&policy.keys.len()) {
        return Err(invalid(
            "invalid release signer authorization format or key count",
        ));
    }
    if policy.expires <= 0 || now >= policy.expires as u64 {
        return Err(invalid("release signer authorization has expired"));
    }
    let mut keys = BTreeSet::new();
    for encoded in policy.keys {
        let key = STANDARD
            .decode(encoded)
            .ok()
            .and_then(|raw| raw.try_into().ok())
            .ok_or_else(|| invalid("expected a raw Ed25519 release signer public key"))?;
        if !keys.insert(key) {
            return Err(invalid("duplicate authorized release signer"));
        }
    }
    Ok(keys)
}

pub(super) fn verify_checksums(
    pem: &str,
    bytes: &[u8],
    signature: &str,
    accepted_at: Option<u64>,
    authorization: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Option<u64>> {
    let root = root_key(pem)?;
    let signature = STANDARD
        .decode(signature.trim())
        .map_err(|_| invalid("invalid release checksum signature encoding"))?;
    if signature.len() != 64 {
        return Err(invalid("invalid Ed25519 release checksum signature"));
    }
    if verifies(&root, bytes, &signature) {
        return Ok(None);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let document = authorization().map_err(|error| {
        invalid(&format!(
            "release signature does not match the pinned key and signer authorization is unavailable: {error}"
        ))
    })?;
    // A cold switch rechecks an already accepted signature at the recorded admission time.
    let at = accepted_at.unwrap_or(now);
    if at == 0 || at > now {
        return Err(invalid("invalid release acceptance time"));
    }
    if authorized_keys(&root, &document, at)?
        .iter()
        .any(|key| verifies(key, bytes, &signature))
    {
        return Ok(Some(at));
    }
    Err(invalid(
        "release checksum signature is from an unauthorized signer",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;

    fn pair() -> Ed25519KeyPair {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    fn pem(pair: &Ed25519KeyPair) -> String {
        let der = [ED25519_SPKI, pair.public_key().as_ref()].concat();
        format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----",
            STANDARD.encode(der)
        )
    }

    fn envelope(root: &Ed25519KeyPair, authorization: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "authorization": STANDARD.encode(authorization),
            "signature": STANDARD.encode(root.sign(&[CONTEXT, authorization].concat()).as_ref()),
        }))
        .unwrap()
    }

    #[test]
    fn root_signed_legacy_manifest_needs_no_authorization() {
        let root = pair();
        let manifest = b"original checksums";
        let signature = STANDARD.encode(root.sign(manifest).as_ref());
        assert!(
            verify_checksums(&pem(&root), manifest, &signature, None, || unreachable!()).is_ok()
        );
        assert!(
            verify_checksums(&pem(&root), b"changed", &signature, None, || {
                Err(io::ErrorKind::NotFound.into())
            })
            .is_err()
        );
    }

    #[test]
    fn either_authorized_key_can_sign_but_unknown_keys_and_modified_checksums_fail() {
        let root = pair();
        let first = pair();
        let second = pair();
        let authorization = json!({
            "format": 1,
            "expires": 4_102_444_800_i64,
            "keys": [STANDARD.encode(first.public_key()), STANDARD.encode(second.public_key())],
        });
        let authorization = envelope(&root, &serde_json::to_vec(&authorization).unwrap());
        let manifest = b"original checksums";
        for signer in [&first, &second] {
            let signature = STANDARD.encode(signer.sign(manifest).as_ref());
            assert!(
                verify_checksums(&pem(&root), manifest, &signature, None, || Ok(
                    authorization.clone()
                ))
                .is_ok()
            );
            assert!(
                verify_checksums(&pem(&root), b"changed", &signature, None, || Ok(
                    authorization.clone()
                ))
                .is_err()
            );
        }
        let signature = STANDARD.encode(pair().sign(manifest).as_ref());
        let error = verify_checksums(&pem(&root), manifest, &signature, None, || {
            Ok(authorization)
        })
        .unwrap_err();
        assert!(error.to_string().contains("unauthorized signer"));
    }

    #[test]
    fn authorization_expiry_allows_only_previously_accepted_cold_use() {
        let root = pair();
        let delegate = pair();
        let key = pem(&root);
        let bytes = b"checksums";
        let signature = STANDARD.encode(delegate.sign(bytes).as_ref());
        let policy =
            json!({"format":1,"expires":100,"keys":[STANDARD.encode(delegate.public_key())]});
        let auth = envelope(&root, &serde_json::to_vec(&policy).unwrap());
        let check =
            |body: &[u8], at| verify_checksums(&key, body, &signature, at, || Ok(auth.clone()));
        assert_eq!(check(bytes, Some(99)).unwrap(), Some(99));
        assert!(check(b"other bytes", Some(99)).is_err());
        for at in [None, Some(0), Some(100), Some(u64::MAX)] {
            assert!(check(bytes, at).is_err());
        }
    }

    #[test]
    fn authorization_rejects_wrong_root_expiry_and_duplicate_fields_or_keys() {
        let root = pair();
        let signer = pair();
        let key = STANDARD.encode(signer.public_key());
        let root_bytes = root_key(&pem(&root)).unwrap();
        let json = format!(r#"{{"format":1,"expires":100,"keys":["{key}"]}}"#);
        let valid = envelope(&root, json.as_bytes());
        assert!(authorized_keys(&root_bytes, &valid, 99).is_ok());
        assert!(authorized_keys(&root_bytes, &valid, 100).is_err());
        assert!(authorized_keys(&root_key(&pem(&pair())).unwrap(), &valid, 99).is_err());
        assert!(authorized_keys(&root_bytes, &envelope(&signer, json.as_bytes()), 99).is_err());

        let tampered = serde_json::to_vec(&serde_json::json!({
            "authorization": STANDARD.encode(json.replace("100", "200")),
            "signature": serde_json::from_slice::<serde_json::Value>(&valid).unwrap()["signature"],
        }))
        .unwrap();
        assert!(authorized_keys(&root_bytes, &tampered, 99).is_err());

        for invalid in [
            format!(r#"{{"format":1,"expires":100,"keys":["{key}","{key}"]}}"#),
            format!(r#"{{"format":1,"expires":100,"expires":200,"keys":["{key}"]}}"#),
            format!(r#"{{"format":1,"expires":100,"keys":["{key}"],"other":"field"}}"#),
            format!(r#"[1,100,["{key}"]]"#),
        ] {
            assert!(
                authorized_keys(&root_bytes, &envelope(&root, invalid.as_bytes()), 99).is_err()
            );
        }
    }
}
