//! Build-With optional TLS 1.3 LLM decision policy adapter (`ADR-016` / `T-07`).

mod http_parse;
pub mod http_tls;
pub mod llm_client;
pub mod sig;

pub use http_tls::{sha256_hex, EncodedWireRequest, ParsedHttpsEndpoint, SafeHttpConfig};
pub use llm_client::{
    complete_raw_json_tls13, unwrap_json_fence, HttpPolicyEvidence, SafeTlsLlmPolicy,
};
pub use sig::canonical_action_signature;
