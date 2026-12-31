//! 多主体对手反制信息集可测性与参数可构造性核验（`T-FINAL-10` Part B / C3）。

use crate::verdict::VerifyError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// 带真实送达游标/时间的异步通知消息
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NotificationMessage {
    pub msg_id: String,
    pub recipient: String,
    pub delivery_time: u64,
    pub payload_summary: String,
    #[serde(default)]
    pub exposed_fields: BTreeMap<String, String>,
}

/// 主体单步可见观察事件
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentObservation {
    pub time: u64,
    pub facts: BTreeMap<String, String>,
}

/// 挑战集中的单条完整历史（含仅宿主可读的 `hidden_world_id`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeHistory {
    pub history_id: String,
    pub hidden_world_id: String,
    pub decision_time: u64,
    pub agent_id: String,
    #[serde(default)]
    pub observations: Vec<AgentObservation>,
    #[serde(default)]
    pub retained_memory: BTreeMap<String, String>,
    #[serde(default)]
    pub own_past_actions: Vec<String>,
    #[serde(default)]
    pub notifications: Vec<NotificationMessage>,
    #[serde(default)]
    pub common_knowledge: BTreeMap<String, String>,
    #[serde(default)]
    pub available_actions: BTreeSet<String>,
}

/// 宿主冻结并加摘要签名的挑战历史全集
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenChallengeHistorySet {
    pub challenge_id: String,
    pub agent_id: String,
    pub histories: Vec<ChallengeHistory>,
    pub digest_sha256: String,
}

impl FrozenChallengeHistorySet {
    /// 冻结挑战全集并生成摘要（禁止后续静默篡改）
    pub fn new(
        challenge_id: impl Into<String>,
        agent_id: impl Into<String>,
        histories: Vec<ChallengeHistory>,
    ) -> Result<Self, VerifyError> {
        let challenge_id = challenge_id.into();
        let agent_id = agent_id.into();
        if challenge_id.trim().is_empty() || agent_id.trim().is_empty() || histories.is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "frozen_challenge_history_set".to_string(),
                message: "challenge_id, agent_id, and histories must be non-empty".to_string(),
            });
        }
        let mut seen = BTreeSet::new();
        for h in &histories {
            if h.agent_id != agent_id {
                return Err(VerifyError::InvalidInput {
                    pointer: format!("histories.{}", h.history_id),
                    message: "history agent_id mismatch".to_string(),
                });
            }
            if !seen.insert(h.history_id.clone()) {
                return Err(VerifyError::DuplicateId {
                    kind: "challenge_history",
                    id: h.history_id.clone(),
                });
            }
        }
        let digest_sha256 = compute_set_digest(&challenge_id, &agent_id, &histories);
        Ok(Self {
            challenge_id,
            agent_id,
            histories,
            digest_sha256,
        })
    }
}

fn compute_set_digest(
    challenge_id: &str,
    agent_id: &str,
    histories: &[ChallengeHistory],
) -> String {
    let payload = serde_json::to_vec(&(challenge_id, agent_id, histories)).unwrap_or_default();
    let digest = Sha256::digest(&payload);
    format!("{digest:x}")
}

/// 剥离隐藏世界编号并经送达时间门控的信息集投影 $\pi_j(h)$
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InfoSetSignature {
    pub agent_id: String,
    pub decision_time: u64,
    pub visible_observations: Vec<AgentObservation>,
    pub retained_memory: BTreeMap<String, String>,
    pub own_past_actions: Vec<String>,
    pub delivered_notifications: Vec<NotificationMessage>,
    pub common_knowledge: BTreeMap<String, String>,
}

/// 参数可构造来源（禁止盲猜隐藏 IRI 或未来值）
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParamDerivation {
    CommonKnowledgeConstant { key: String },
    VisibleObservationField { obs_time: u64, field: String },
    DeliveredNotificationField { msg_id: String, field: String },
    RetainedMemoryKey { key: String },
    FirstVisibleQueueItem { prefix: String },
    LiteralUnverified,
}

/// 带构造依据的动作参数
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActionParamSpec {
    pub name: String,
    pub value: String,
    pub derivation: ParamDerivation,
}

/// 带参数选择的动作见证
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActionChoice {
    pub action: String,
    #[serde(default)]
    pub params: Vec<ActionParamSpec>,
}

/// 对手反制策略描述（确定性或随机行为分布）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OpponentStrategySpec {
    Deterministic {
        per_history: BTreeMap<String, ActionChoice>,
    },
    BehavioralRandomized {
        per_history_distribution_bps: BTreeMap<String, BTreeMap<String, u16>>,
        sampled_realizations: BTreeMap<String, ActionChoice>,
    },
}

/// 可选策略假定标记（明确外部假定，不硬编码篡改合法动作空间）
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "tag", rename_all = "snake_case")]
pub enum StrategyAssumptionTag {
    BoundedRationality { note: String },
    DominatedActionFilter { note: String },
}

/// 对手策略核验违例代码
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OpponentViolationCode {
    IncompleteStrategyCoverage,
    TamperedChallengeSet,
    UnconstructibleParameter,
    IllegalClairvoyantOpponent,
    InvalidProbabilityDistribution,
    HiddenActionSetLeak,
}

/// 单条对手策略违例详情
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpponentViolation {
    pub code: OpponentViolationCode,
    pub history_ids: Vec<String>,
    pub detail: String,
}

/// 对手策略见证核验报告
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpponentWitnessReport {
    pub accepted: bool,
    pub covered_history_count: usize,
    pub expected_history_count: usize,
    pub info_set_group_count: usize,
    pub violations: Vec<OpponentViolation>,
    #[serde(default)]
    pub assumption_tags: Vec<StrategyAssumptionTag>,
}

/// 计算单条历史的可见信息集投影 $\pi_j(h)$（严格剔除 `hidden_world_id` 并拦截迟到通知）
pub fn compute_info_set_signature(history: &ChallengeHistory) -> InfoSetSignature {
    let mut visible_observations: Vec<AgentObservation> = history
        .observations
        .iter()
        .filter(|obs| obs.time <= history.decision_time)
        .cloned()
        .collect();
    visible_observations.sort();

    let mut delivered_notifications: Vec<NotificationMessage> = history
        .notifications
        .iter()
        .filter(|n| n.recipient == history.agent_id && n.delivery_time <= history.decision_time)
        .cloned()
        .collect();
    delivered_notifications.sort();

    InfoSetSignature {
        agent_id: history.agent_id.clone(),
        decision_time: history.decision_time,
        visible_observations,
        retained_memory: history.retained_memory.clone(),
        own_past_actions: history.own_past_actions.clone(),
        delivered_notifications,
        common_knowledge: history.common_knowledge.clone(),
    }
}

fn is_param_constructible(history: &ChallengeHistory, param: &ActionParamSpec) -> bool {
    match &param.derivation {
        ParamDerivation::CommonKnowledgeConstant { key } => {
            history.common_knowledge.get(key) == Some(&param.value)
        }
        ParamDerivation::VisibleObservationField { obs_time, field } => {
            *obs_time <= history.decision_time
                && history
                    .observations
                    .iter()
                    .any(|obs| obs.time == *obs_time && obs.facts.get(field) == Some(&param.value))
        }
        ParamDerivation::DeliveredNotificationField { msg_id, field } => {
            history.notifications.iter().any(|n| {
                n.msg_id == *msg_id
                    && n.recipient == history.agent_id
                    && n.delivery_time <= history.decision_time
                    && n.exposed_fields.get(field) == Some(&param.value)
            })
        }
        ParamDerivation::RetainedMemoryKey { key } => {
            history.retained_memory.get(key) == Some(&param.value)
        }
        ParamDerivation::FirstVisibleQueueItem { prefix } => {
            let mut candidates: Vec<&str> = Vec::new();
            for val in history.retained_memory.values() {
                if val.starts_with(prefix) {
                    candidates.push(val.as_str());
                }
            }
            for obs in &history.observations {
                if obs.time <= history.decision_time {
                    for val in obs.facts.values() {
                        if val.starts_with(prefix) {
                            candidates.push(val.as_str());
                        }
                    }
                }
            }
            for n in &history.notifications {
                if n.recipient == history.agent_id && n.delivery_time <= history.decision_time {
                    for val in n.exposed_fields.values() {
                        if val.starts_with(prefix) {
                            candidates.push(val.as_str());
                        }
                    }
                }
            }
            candidates.first().copied() == Some(param.value.as_str())
        }
        ParamDerivation::LiteralUnverified => false,
    }
}

type NormalizedChoiceKey = (String, BTreeMap<String, String>);

fn normalized_choice_key(choice: &ActionChoice) -> NormalizedChoiceKey {
    let mut param_map = BTreeMap::new();
    for p in &choice.params {
        param_map.insert(p.name.clone(), p.value.clone());
    }
    (choice.action.clone(), param_map)
}

fn check_action_choice(
    history: &ChallengeHistory,
    choice: &ActionChoice,
    violations: &mut Vec<OpponentViolation>,
) {
    if !history.available_actions.is_empty() && !history.available_actions.contains(&choice.action)
    {
        violations.push(OpponentViolation {
            code: OpponentViolationCode::HiddenActionSetLeak,
            history_ids: vec![history.history_id.clone()],
            detail: format!(
                "action '{}' is outside visible available_actions",
                choice.action
            ),
        });
    }
    for param in &choice.params {
        if !is_param_constructible(history, param) {
            violations.push(OpponentViolation {
                code: OpponentViolationCode::UnconstructibleParameter,
                history_ids: vec![history.history_id.clone()],
                detail: format!(
                    "parameter '{}={}' is not constructible from visible info-set pi_j({})",
                    param.name, param.value, history.history_id
                ),
            });
        }
    }
}

/// 核验对手反制策略的全局覆盖、信息集可测性与参数可构造性
pub fn verify_opponent_witness(
    frozen_set: &FrozenChallengeHistorySet,
    strategy: &OpponentStrategySpec,
    assumption_tags: Vec<StrategyAssumptionTag>,
) -> Result<OpponentWitnessReport, VerifyError> {
    let expected_digest = compute_set_digest(
        &frozen_set.challenge_id,
        &frozen_set.agent_id,
        &frozen_set.histories,
    );
    let mut violations = Vec::new();
    if expected_digest != frozen_set.digest_sha256 {
        violations.push(OpponentViolation {
            code: OpponentViolationCode::TamperedChallengeSet,
            history_ids: Vec::new(),
            detail: "frozen challenge history set digest mismatch".to_string(),
        });
    }

    let expected_ids: BTreeSet<String> = frozen_set
        .histories
        .iter()
        .map(|h| h.history_id.clone())
        .collect();

    let mut groups: BTreeMap<InfoSetSignature, Vec<&ChallengeHistory>> = BTreeMap::new();
    for h in &frozen_set.histories {
        groups
            .entry(compute_info_set_signature(h))
            .or_default()
            .push(h);
    }

    // 同一信息集内若隐藏可用动作集合不同，说明结构存在潜在动作集泄密
    for members in groups.values() {
        if let Some(first) = members.first() {
            for m in members.iter().skip(1) {
                if m.available_actions != first.available_actions {
                    violations.push(OpponentViolation {
                        code: OpponentViolationCode::HiddenActionSetLeak,
                        history_ids: vec![first.history_id.clone(), m.history_id.clone()],
                        detail: "hidden available_actions differ within identical info-set"
                            .to_string(),
                    });
                }
            }
        }
    }

    let covered_history_count = match strategy {
        OpponentStrategySpec::Deterministic { per_history } => {
            let supplied: BTreeSet<String> = per_history.keys().cloned().collect();
            if supplied != expected_ids {
                let missing: Vec<String> = expected_ids.difference(&supplied).cloned().collect();
                let extra: Vec<String> = supplied.difference(&expected_ids).cloned().collect();
                violations.push(OpponentViolation {
                    code: OpponentViolationCode::IncompleteStrategyCoverage,
                    history_ids: missing.iter().chain(extra.iter()).cloned().collect(),
                    detail: format!(
                        "strategy coverage mismatch missing={missing:?} extra={extra:?}"
                    ),
                });
            }
            for h in &frozen_set.histories {
                if let Some(choice) = per_history.get(&h.history_id) {
                    check_action_choice(h, choice, &mut violations);
                }
            }
            for members in groups.values() {
                let mut baseline: Option<(&str, NormalizedChoiceKey)> = None;
                for h in members {
                    if let Some(choice) = per_history.get(&h.history_id) {
                        let key = normalized_choice_key(choice);
                        match &baseline {
                            None => baseline = Some((&h.history_id, key)),
                            Some((base_hid, base_key)) if *base_key != key => {
                                violations.push(OpponentViolation {
                                    code: OpponentViolationCode::IllegalClairvoyantOpponent,
                                    history_ids: vec![base_hid.to_string(), h.history_id.clone()],
                                    detail: "deterministic opponent chose distinct actions/params under identical info-set".to_string(),
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            supplied.intersection(&expected_ids).count()
        }
        OpponentStrategySpec::BehavioralRandomized {
            per_history_distribution_bps,
            sampled_realizations,
        } => {
            let dist_ids: BTreeSet<String> = per_history_distribution_bps.keys().cloned().collect();
            let sample_ids: BTreeSet<String> = sampled_realizations.keys().cloned().collect();
            if dist_ids != expected_ids || sample_ids != expected_ids {
                violations.push(OpponentViolation {
                    code: OpponentViolationCode::IncompleteStrategyCoverage,
                    history_ids: expected_ids
                        .symmetric_difference(&dist_ids)
                        .chain(expected_ids.symmetric_difference(&sample_ids))
                        .cloned()
                        .collect(),
                    detail: "randomized strategy must cover all frozen histories in both distribution and realizations".to_string(),
                });
            }
            for h in &frozen_set.histories {
                if let Some(dist) = per_history_distribution_bps.get(&h.history_id) {
                    let sum: u32 = dist.values().map(|&v| u32::from(v)).sum();
                    if sum != 10_000 {
                        violations.push(OpponentViolation {
                            code: OpponentViolationCode::InvalidProbabilityDistribution,
                            history_ids: vec![h.history_id.clone()],
                            detail: format!("distribution bps sum {sum} != 10000"),
                        });
                    }
                    if let Some(choice) = sampled_realizations.get(&h.history_id) {
                        if dist.get(&choice.action).copied().unwrap_or(0) == 0 {
                            violations.push(OpponentViolation {
                                code: OpponentViolationCode::InvalidProbabilityDistribution,
                                history_ids: vec![h.history_id.clone()],
                                detail: format!(
                                    "sampled action '{}' has zero support weight",
                                    choice.action
                                ),
                            });
                        }
                        check_action_choice(h, choice, &mut violations);
                    }
                }
            }
            // 同信息集仅要求条件概率分布一致，允许同分布下具体抽样不同（零误报）
            for members in groups.values() {
                let mut base_dist: Option<(&str, &BTreeMap<String, u16>)> = None;
                for h in members {
                    if let Some(dist) = per_history_distribution_bps.get(&h.history_id) {
                        match base_dist {
                            None => base_dist = Some((&h.history_id, dist)),
                            Some((base_hid, bdist)) if bdist != dist => {
                                violations.push(OpponentViolation {
                                    code: OpponentViolationCode::IllegalClairvoyantOpponent,
                                    history_ids: vec![base_hid.to_string(), h.history_id.clone()],
                                    detail: "randomized behavioral distributions diverge under identical visible info-set".to_string(),
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            dist_ids
                .intersection(&expected_ids)
                .filter(|id| sample_ids.contains(*id))
                .count()
        }
    };

    Ok(OpponentWitnessReport {
        accepted: violations.is_empty(),
        covered_history_count,
        expected_history_count: frozen_set.histories.len(),
        info_set_group_count: groups.len(),
        violations,
        assumption_tags,
    })
}

/// 计算受可见信息集一致性约束的确定性策略在冻结全集下最多可阻断的隐藏世界数目
pub fn max_uniform_deterministic_blocks(frozen_set: &FrozenChallengeHistorySet) -> usize {
    let mut groups: BTreeMap<InfoSetSignature, Vec<&ChallengeHistory>> = BTreeMap::new();
    for h in &frozen_set.histories {
        groups
            .entry(compute_info_set_signature(h))
            .or_default()
            .push(h);
    }

    let mut total_best = 0usize;
    for members in groups.values() {
        let mut common_actions: Option<BTreeSet<String>> = None;
        for h in members {
            common_actions = Some(match common_actions {
                None => h.available_actions.clone(),
                Some(prev) => prev.intersection(&h.available_actions).cloned().collect(),
            });
        }
        let actions = common_actions.unwrap_or_default();
        let best_in_group = actions
            .iter()
            .map(|act| members.iter().filter(|h| &h.hidden_world_id == act).count())
            .max()
            .unwrap_or(0);
        total_best += best_in_group;
    }
    total_best
}
