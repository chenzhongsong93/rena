use rena_world_spi::{ActionArgValue, GroundedAction, SpiError, SpiResult};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Self-contained deterministic SHA-256 signature of a grounded action (zero lateral dependency on `rena-world-policy`).
pub fn canonical_action_signature(action: &GroundedAction) -> SpiResult<String> {
    #[derive(Serialize)]
    struct CanonicalArg<'a> {
        name: &'a str,
        value: &'a ActionArgValue,
    }
    #[derive(Serialize)]
    struct CanonicalAction<'a> {
        schema_id: &'a str,
        args: Vec<CanonicalArg<'a>>,
    }
    let args = action
        .args
        .iter()
        .map(|(k, v)| CanonicalArg {
            name: k.as_str(),
            value: v,
        })
        .collect();
    let payload = serde_json::to_vec(&CanonicalAction {
        schema_id: action.schema_id.as_str(),
        args,
    })
    .map_err(|e| SpiError::PolicyError(format!("canonical action serialization failed: {e}")))?;
    let digest = Sha256::digest(&payload);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    Ok(s)
}
