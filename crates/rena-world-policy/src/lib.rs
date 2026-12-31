//! ON-HDS L5b 纯内存确定性决策策略插件（零网络/零外部 LLM 出站依赖，`ADR-016`）。

pub mod pointwise;
pub mod utility;

pub use pointwise::{PointwiseCalibratedPolicy, TrajectorySample};
pub use utility::{
    audit_permutation_invariance, canonical_action_signature, RuleBaselinePolicy,
    UtilityLookaheadPolicy,
};
