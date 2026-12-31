//! RDFS 传递闭包门面（ADR-G5：OWL RL 裁剪子集，不独立实现）。
//! 范围（路线图验收 7 逐字）：subclass/subproperty/domain/range/equivalentClass 传递闭包。

use crate::owl_rl::owl_rl_rules;
use crate::rule::{RlConfig, Rule};

/// RDFS 子集（深查 07 §3.1 列名 12 条 + cax-eqc1/cax-eqc2 实例侧等价闭包，ADR-G5）；
/// scm-eqc2 入子集：equivalentClass schema 级传递闭包（互指 sco→eqc、eqc 传递边合成），
/// 路线图验收 7 字面兑现，T4 评审修复；
/// scm-eqp1 双头语义随 OWL RL 库同步（批 G 终审 M-1：eqp⇒spo 双向，与 scm-eqc1 同构）
pub const RDFS_RULE_IDS: [&str; 15] = [
    "prp-dom", "prp-rng", "prp-spo1", "cax-sco", "cax-eqc1", "cax-eqc2", "scm-sco", "scm-spo",
    "scm-dom1", "scm-dom2", "scm-rng1", "scm-rng2", "scm-eqc1", "scm-eqc2", "scm-eqp1",
];

/// RDFS 规则集 = 从 OWL RL 库按 spec_id 过滤（同 Rule 实例，不另写语义）
pub fn rdfs_rules() -> Vec<Rule> {
    owl_rl_rules(&RlConfig::default())
        .into_iter()
        .filter(|r| RDFS_RULE_IDS.contains(&r.spec_id))
        .collect()
}
