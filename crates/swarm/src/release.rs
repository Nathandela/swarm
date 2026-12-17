use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) const MEDIA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/release-media.json"));
pub(crate) const LIVE_ADOPTION_VERSION: u64 = 1;

pub(crate) fn info() -> Value {
    json!({
        "format": 1,
        "managed_format": 1,
        "upgrade_runtime": 2,
        "state_abi": 1,
        "live_adoption": LIVE_ADOPTION_VERSION,
        "forward_adoption_sources": serde_json::from_str::<Vec<String>>(include_str!(concat!(
            env!("OUT_DIR"),
            "/forward-adoption-sources.json"
        ))).expect("qualified forward adoption sources"),
        "rollback_sources": serde_json::from_str::<Vec<String>>(include_str!(
            "../assets/qualified-rollback-sources.json"
        )).expect("qualified rollback sources"),
        "channel": "rust-native-preview",
        "version": option_env!("SWARM_BUILD_VERSION").unwrap_or("dev"),
        "source": option_env!("SWARM_BUILD_COMMIT").unwrap_or("dev"),
        "protocol": crate::ipc::VERSION,
        "shimwire": crate::supervisor::runtime::SHIM_VERSION,
        "media_protocol": crate::discord::MEDIA_PROTOCOL,
        "media_pins_sha256": format!("{:x}", Sha256::digest(MEDIA)),
    })
}
