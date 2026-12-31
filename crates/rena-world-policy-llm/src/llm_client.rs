use crate::http_tls::{post_json_tls13, sha256_hex, SafeHttpConfig};
use crate::sig::canonical_action_signature;
use rena_world_spi::{
    ActionConsequencePreview, ActorView, DecisionPolicy, GroundedAction, PluginKind,
    PluginManifest, PolicyDecision, RenaPlugin, SpiError, SpiResult, PLUGIN_CONTRACT_V1,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Auditable evidence emitted after a successful fail-closed HTTPS/TLS 1.3 LLM call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpPolicyEvidence {
    pub chosen_signature: String,
    pub status_code: u16,
    pub finish_reason: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// Explicitly `None` when provider unit pricing is unknown; never fabricated as `Some(0.0)`.
    pub cost_usd: Option<f64>,
    pub raw_response_sha256: String,
}

/// Fail-closed TLS 1.3 OpenAI/DeepSeek-compatible policy client (`DecisionPolicy`).
#[derive(Debug)]
pub struct SafeTlsLlmPolicy {
    config: SafeHttpConfig,
    objective_hint: Option<String>,
    last_evidence: Mutex<Option<HttpPolicyEvidence>>,
}

impl RenaPlugin for SafeTlsLlmPolicy {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.policy.tls-llm".into(),
            group: "policy".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Fail-closed TLS 1.3 OpenAI/DeepSeek-compatible LLM decision policy client"
                .into(),
            capabilities: vec!["decision-policy".into(), "policy:tls-llm".into()],
            dependencies: Vec::new(),
        }
    }
}

impl SafeTlsLlmPolicy {
    pub fn new(config: SafeHttpConfig) -> Self {
        Self {
            config,
            objective_hint: None,
            last_evidence: Mutex::new(None),
        }
    }

    pub fn with_objective_hint(mut self, hint: impl Into<String>) -> Self {
        self.objective_hint = Some(hint.into());
        self
    }

    pub fn last_evidence(&self) -> Option<HttpPolicyEvidence> {
        self.last_evidence.lock().ok().and_then(|g| g.clone())
    }
}

#[derive(Serialize)]
struct PromptCandidate<'a> {
    canonical_signature: String,
    schema_id: &'a str,
    args: &'a BTreeMap<String, rena_world_spi::ActionArgValue>,
    predicted_deltas: BTreeMap<String, f64>,
    triggered_events: Vec<String>,
}

#[derive(Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    temperature: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    messages: [ChatMessage<'a>; 2],
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct ChatChoice {
    #[serde(default)]
    finish_reason: Option<String>,
    message: ChatReplyMessage,
}

#[derive(Deserialize)]
struct ChatReplyMessage {
    content: String,
}

#[derive(Deserialize)]
struct ChatUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ModelChoicePayload {
    chosen_signature: String,
    #[serde(default)]
    rationale: String,
}

/// Strips a single outer markdown code fence (` ```json ... ``` `) without altering invalid JSON.
pub fn unwrap_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body = if let Some(nl) = after_open.find('\n') {
            let tag = after_open[..nl].trim();
            if tag.is_empty() || tag.eq_ignore_ascii_case("json") {
                &after_open[nl + 1..]
            } else {
                return trimmed;
            }
        } else {
            return trimmed;
        };
        if let Some(inner) = body.strip_suffix("```") {
            return inner.trim();
        }
    }
    trimmed
}

/// Executes one fail-closed TLS 1.3 completion call returning clean JSON text and telemetry evidence.
pub fn complete_raw_json_tls13(
    config: &SafeHttpConfig,
    system_prompt: &str,
    user_prompt: &str,
) -> SpiResult<(String, HttpPolicyEvidence)> {
    let thinking = if config.disable_thinking {
        Some(ThinkingConfig { kind: "disabled" })
    } else {
        None
    };
    let req_body = serde_json::to_vec(&ChatCompletionRequest {
        model: config.model.as_str(),
        temperature: 0.0,
        max_tokens: config.max_tokens,
        thinking,
        messages: [
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: user_prompt,
            },
        ],
    })
    .map_err(|e| SpiError::PolicyError(format!("failed to encode request JSON: {e}")))?;

    let (status_code, raw_body) = post_json_tls13(config, &req_body)?;
    let raw_response_sha256 = sha256_hex(&raw_body);
    let parsed: ChatCompletionResponse = serde_json::from_slice(&raw_body)
        .map_err(|e| SpiError::PolicyError(format!("invalid LLM response JSON: {e}")))?;
    let choice = parsed
        .choices
        .first()
        .ok_or_else(|| SpiError::PolicyError("LLM response returned no choices".into()))?;
    let finish_reason = choice
        .finish_reason
        .as_deref()
        .ok_or_else(|| SpiError::PolicyError("LLM response missing finish_reason".into()))?;
    if finish_reason == "length" {
        return Err(SpiError::PolicyError(
            "LLM response rejected: finish_reason=length (provider truncated)".into(),
        ));
    }
    if finish_reason != "stop" {
        return Err(SpiError::PolicyError(format!(
            "LLM response rejected: unsupported finish_reason '{finish_reason}'"
        )));
    }

    let cleaned = unwrap_json_fence(&choice.message.content).to_string();
    let evidence = HttpPolicyEvidence {
        chosen_signature: "raw-json".into(),
        status_code,
        finish_reason: finish_reason.to_string(),
        prompt_tokens: parsed.usage.as_ref().and_then(|u| u.prompt_tokens),
        completion_tokens: parsed.usage.as_ref().and_then(|u| u.completion_tokens),
        cost_usd: None,
        raw_response_sha256,
    };
    Ok((cleaned, evidence))
}

impl DecisionPolicy for SafeTlsLlmPolicy {
    fn select(
        &self,
        actor_view: &ActorView,
        grounded: &[GroundedAction],
        lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<PolicyDecision> {
        if grounded.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot select from empty grounded actions".into(),
            ));
        }
        let mut preview_by_idx: BTreeMap<usize, &ActionConsequencePreview> = BTreeMap::new();
        for p in lookahead {
            preview_by_idx.insert(p.action_index, p);
        }

        // Canonicalize candidate ordering before building prompt so input slice order never leaks.
        let mut entries: Vec<(usize, String, PromptCandidate<'_>)> =
            Vec::with_capacity(grounded.len());
        for (idx, action) in grounded.iter().enumerate() {
            let sig = canonical_action_signature(action)?;
            let preview = preview_by_idx.get(&idx).copied();
            let mut events = preview
                .map(|p| p.triggered_events.clone())
                .unwrap_or_default();
            events.sort();
            entries.push((
                idx,
                sig.clone(),
                PromptCandidate {
                    canonical_signature: sig,
                    schema_id: action.schema_id.as_str(),
                    args: &action.args,
                    predicted_deltas: preview
                        .map(|p| p.predicted_deltas.clone())
                        .unwrap_or_default(),
                    triggered_events: events,
                },
            ));
        }
        entries.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        let candidates: Vec<&PromptCandidate<'_>> = entries.iter().map(|e| &e.2).collect();
        let mut prompt_obj = serde_json::Map::new();
        prompt_obj.insert("actor".into(), serde_json::json!(actor_view.actor));
        if let Some(ref hint) = self.objective_hint {
            prompt_obj.insert("objective".into(), serde_json::json!(hint));
        }
        prompt_obj.insert("candidates".into(), serde_json::json!(candidates));
        prompt_obj.insert(
            "claim_truths".into(),
            serde_json::json!(actor_view.claim_truths),
        );
        prompt_obj.insert(
            "output_contract".into(),
            serde_json::json!({
                "chosen_signature": "<one candidate canonical_signature>",
                "rationale": "<short string>"
            }),
        );
        let user_prompt = serde_json::to_string(&serde_json::Value::Object(prompt_obj))
            .map_err(|e| SpiError::PolicyError(format!("failed to serialize LLM prompt: {e}")))?;

        let system_prompt =
            "Select exactly one candidate by its canonical_signature and return pure JSON.";
        let (content, mut evidence) =
            complete_raw_json_tls13(&self.config, system_prompt, &user_prompt)?;

        let model_pick: ModelChoicePayload = serde_json::from_str(&content)
            .map_err(|e| SpiError::PolicyError(format!("invalid LLM choice JSON content: {e}")))?;

        let &(chosen_index, ref chosen_sig, _) = entries
            .iter()
            .find(|e| e.1 == model_pick.chosen_signature)
            .ok_or_else(|| {
                SpiError::PolicyError(format!(
                    "LLM chose action outside grounded whitelist: '{}'",
                    model_pick.chosen_signature
                ))
            })?;

        evidence.chosen_signature = chosen_sig.clone();
        if let Ok(mut guard) = self.last_evidence.lock() {
            *guard = Some(evidence);
        }

        Ok(PolicyDecision {
            chosen_index,
            rationale: if model_pick.rationale.trim().is_empty() {
                format!("tls_llm_policy sig={}", &chosen_sig[..12])
            } else {
                model_pick.rationale
            },
        })
    }
}
