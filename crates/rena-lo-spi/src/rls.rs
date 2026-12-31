//! Living Ontology Mandatory Marking / RLS 策略 DTO 与编译位掩码契约。

use crate::lo_contract::JsonTerm;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 策略规则作用目标分类（覆盖命名图、分支、实体、谓词与 RDF 1.2 三元组）。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MarkingTargetDto {
    NamedGraph {
        graph_iri: String,
    },
    Entity {
        entity_iri: String,
    },
    Predicate {
        predicate_iri: String,
    },
    Branch {
        branch_name: String,
    },
    Triple {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reifier_iri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        s: Option<JsonTerm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        o: Option<JsonTerm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        triple_term: Option<MarkingTripleTermDto>,
    },
}

/// 可选嵌套 `triple_term` 请求形态（兼容 `contracts-evolve-rls.md` §3.4）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MarkingTripleTermDto {
    pub s: JsonTerm,
    pub p: String,
    pub o: JsonTerm,
}

impl MarkingTargetDto {
    /// 稳定去重/替换键（供 `PATCH /lo/admin/markings` `upserts` 与 `removals` 精确匹配）。
    pub fn canonical_key(&self) -> String {
        match self {
            Self::NamedGraph { graph_iri } => format!("g:{graph_iri}"),
            Self::Entity { entity_iri } => format!("e:{entity_iri}"),
            Self::Predicate { predicate_iri } => format!("p:{predicate_iri}"),
            Self::Branch { branch_name } => format!("b:{branch_name}"),
            Self::Triple {
                reifier_iri,
                s,
                p,
                o,
                triple_term,
            } => {
                if let Some(tt) = triple_term {
                    format!(
                        "t:{}|{}|{}",
                        serde_json::to_string(&tt.s).unwrap_or_default(),
                        tt.p,
                        serde_json::to_string(&tt.o).unwrap_or_default()
                    )
                } else {
                    format!(
                        "t:{}|{}|{}|{}",
                        reifier_iri.as_deref().unwrap_or(""),
                        serde_json::to_string(s).unwrap_or_default(),
                        p.as_deref().unwrap_or(""),
                        serde_json::to_string(o).unwrap_or_default()
                    )
                }
            }
        }
    }

    /// 提取三元组规则的三分量 `(s, p, o)` 与可选 `reifier_iri`。
    pub fn as_triple_parts(&self) -> Option<(Option<&str>, &JsonTerm, &str, &JsonTerm)> {
        match self {
            Self::Triple {
                reifier_iri,
                triple_term: Some(tt),
                ..
            } => Some((reifier_iri.as_deref(), &tt.s, tt.p.as_str(), &tt.o)),
            Self::Triple {
                reifier_iri,
                s: Some(s),
                p: Some(p),
                o: Some(o),
                triple_term: None,
            } => Some((reifier_iri.as_deref(), s, p.as_str(), o)),
            _ => None,
        }
    }
}

/// 单条 Mandatory Marking 规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkingRuleDto {
    pub target: MarkingTargetDto,
    #[serde(default)]
    pub required_markings: BTreeSet<String>,
    #[serde(default)]
    pub denied_markings: BTreeSet<String>,
}

/// `PUT /lo/admin/markings` 全量原子替换请求体。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkingsPutRequestDto {
    #[serde(default)]
    pub marking_policy_enabled: bool,
    #[serde(default)]
    pub default_required_marking: Option<String>,
    #[serde(default)]
    pub rules: Vec<MarkingRuleDto>,
    #[serde(default)]
    pub expected_generation: Option<u64>,
}

/// `PATCH /lo/admin/markings` 增量更新请求体（强前置 `If-Match` / `expected_generation`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkingsPatchRequestDto {
    #[serde(default)]
    pub marking_policy_enabled: Option<bool>,
    #[serde(default)]
    pub default_required_marking: Option<Option<String>>,
    #[serde(default)]
    pub upserts: Vec<MarkingRuleDto>,
    #[serde(default)]
    pub removals: Vec<MarkingTargetDto>,
    #[serde(default)]
    pub expected_generation: Option<u64>,
}

/// `GET/PUT/PATCH /lo/admin/markings` 响应体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkingsPolicyResponseDto {
    pub dataset: String,
    pub marking_policy_enabled: bool,
    pub default_required_marking: Option<String>,
    pub active_rule_count: usize,
    pub markings_generation: u64,
    pub etag: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<MarkingRuleDto>,
}

/// 纯 SPI 位掩码（供 `rena-lo-ops` 零 `rena-storage` 依赖编译策略）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompiledBitMask {
    pub bits_lo: u128,
    pub overflow: BTreeSet<u16>,
}

impl CompiledBitMask {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bits_lo == 0 && self.overflow.is_empty()
    }

    #[inline]
    pub fn insert_bit(&mut self, idx: u16) {
        if idx < 128 {
            self.bits_lo |= 1u128 << idx;
        } else {
            self.overflow.insert(idx);
        }
    }

    #[inline]
    pub fn union_with(&mut self, other: &Self) {
        self.bits_lo |= other.bits_lo;
        for &b in &other.overflow {
            self.overflow.insert(b);
        }
    }

    #[inline]
    pub fn intersects(&self, other: &Self) -> bool {
        (self.bits_lo & other.bits_lo) != 0
            || (!self.overflow.is_empty()
                && !other.overflow.is_empty()
                && !self.overflow.is_disjoint(&other.overflow))
    }

    #[inline]
    pub fn is_subset_of(&self, superset: &Self) -> bool {
        (self.bits_lo & !superset.bits_lo) == 0
            && (self.overflow.is_empty() || self.overflow.is_subset(&superset.overflow))
    }
}

/// 编译后的单目标 `(required_allow, explicit_deny)` 需求。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompiledBitRequirement {
    pub required_allow: CompiledBitMask,
    pub explicit_deny: CompiledBitMask,
}

impl CompiledBitRequirement {
    #[inline]
    pub fn merge_from(&mut self, other: &Self) {
        self.required_allow.union_with(&other.required_allow);
        self.explicit_deny.union_with(&other.explicit_deny);
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.required_allow.is_empty() && self.explicit_deny.is_empty()
    }

    #[inline]
    pub fn permits(
        &self,
        is_system_admin: bool,
        caller_allow: &CompiledBitMask,
        caller_deny: &CompiledBitMask,
    ) -> bool {
        if caller_deny.intersects(&self.required_allow)
            || caller_allow.intersects(&self.explicit_deny)
            || caller_deny.intersects(&self.explicit_deny)
        {
            return false;
        }
        is_system_admin || self.required_allow.is_subset_of(caller_allow)
    }
}

/// 单个数据集 MVCC 快照编译完成的强制策略索引（只读共享）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledMarkingPolicyData {
    pub marking_policy_enabled: bool,
    pub markings_generation: u64,
    pub default_required_marking: Option<String>,
    pub default_requirement: CompiledBitRequirement,
    pub tag_to_bit: BTreeMap<String, u16>,
    pub named_graph_reqs: BTreeMap<String, CompiledBitRequirement>,
    pub branch_reqs: BTreeMap<String, CompiledBitRequirement>,
    pub entity_reqs: BTreeMap<String, CompiledBitRequirement>,
    pub predicate_reqs: BTreeMap<String, CompiledBitRequirement>,
    /// 规范化三元组键 -> 需求
    pub triple_reqs: BTreeMap<String, CompiledBitRequirement>,
    /// 显式绑定的 Reifier IRI -> 需求
    pub reifier_reqs: BTreeMap<String, CompiledBitRequirement>,
    pub rules: Vec<MarkingRuleDto>,
}

impl CompiledMarkingPolicyData {
    #[inline]
    pub fn is_active(&self) -> bool {
        self.marking_policy_enabled || !self.rules.is_empty()
    }

    #[inline]
    pub fn has_fine_grained_rules(&self) -> bool {
        !self.entity_reqs.is_empty()
            || !self.predicate_reqs.is_empty()
            || !self.triple_reqs.is_empty()
            || !self.reifier_reqs.is_empty()
    }

    /// 将调用者的字符串标签集投影至本策略位编号空间。
    /// 若 `caller_deny` 含有不在策略词汇内的未知标签，不影响已有规则命中；
    /// 仅已注册标签参与位交/并判定。
    pub fn encode_caller_masks(
        &self,
        allow: &BTreeSet<String>,
        deny: &BTreeSet<String>,
    ) -> (CompiledBitMask, CompiledBitMask) {
        let mut allow_mask = CompiledBitMask::default();
        for t in allow {
            if let Some(&bit) = self.tag_to_bit.get(t) {
                allow_mask.insert_bit(bit);
            }
        }
        let mut deny_mask = CompiledBitMask::default();
        for t in deny {
            if let Some(&bit) = self.tag_to_bit.get(t) {
                deny_mask.insert_bit(bit);
            }
        }
        (allow_mask, deny_mask)
    }
}
