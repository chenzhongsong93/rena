//! 宿主独立观察器与冻结版本化挑战族逐点纤维可辨识性核验器（`T-FINAL-08` Part 2）。

use crate::verdict::{
    DistinguishingField, DivergingWorldPair, EpistemicVerdictStatus, QualificationLevel,
    ScopeCoverageCredential, UnlessCondition, VerifyError,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 宿主挑战族必须包含的默认零假设类别
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ChallengeNullKind {
    PositiveTarget,
    DuplicateOrRekey,
    DelayedReversal,
    SingleSourceConflation,
    TemporalMisalignment,
    HiddenConfounder,
    Custom(String),
}

/// 挑战世界条目（潜变量仅存宿主侧，候选严禁通过私造不可观测标签自证）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeWorld {
    pub world_id: String,
    pub hypothesis_holds: bool,
    pub null_kind: ChallengeNullKind,
    pub latent_state: BTreeMap<String, serde_json::Value>,
    pub satisfies_verified_constraints: bool,
}

/// 宿主独立持有的观察投影函数 $\mathcal{O}_{\text{host}} : \mathcal{W} \to \mathcal{Y}_{\text{auth}}$
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostObserverSpec {
    pub observer_version: String,
    pub authorized_observable_fields: BTreeSet<String>,
    pub acquirable_field_costs: BTreeMap<String, u64>,
}

impl HostObserverSpec {
    /// 仅投影已授权观测字段，自动将 `world_id`、测试标签及一切候选不可观测潜变量归零剥离
    pub fn project(&self, world: &ChallengeWorld) -> BTreeMap<String, serde_json::Value> {
        let mut out = BTreeMap::new();
        for field in &self.authorized_observable_fields {
            if let Some(val) = world.latent_state.get(field) {
                out.insert(field.clone(), val.clone());
            }
        }
        out
    }
}

/// 宿主外部冻结并版本化的挑战世界族 $\mathcal{K}$
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenChallengeFamily {
    pub family_version: String,
    pub worlds: Vec<ChallengeWorld>,
    pub mandatory_null_kinds: BTreeSet<ChallengeNullKind>,
}

impl FrozenChallengeFamily {
    /// 校验候选方未删减冻结挑战世界（严禁通过剔除不利世界清场）
    pub fn validate_integrity(
        &self,
        submitted_world_ids: &BTreeSet<String>,
    ) -> Result<(), VerifyError> {
        let missing: Vec<String> = self
            .worlds
            .iter()
            .filter(|w| !submitted_world_ids.contains(&w.world_id))
            .map(|w| w.world_id.clone())
            .collect();
        if !missing.is_empty() {
            return Err(VerifyError::TamperedChallengeFamily(format!(
                "candidate omitted frozen host challenge worlds: {}",
                missing.join(", ")
            )));
        }
        Ok(())
    }
}

/// 逐点纤维核验请求
pub struct FiberCertificationRequest<'a> {
    pub family: &'a FrozenChallengeFamily,
    pub observer: &'a HostObserverSpec,
    pub observed_record: &'a BTreeMap<String, serde_json::Value>,
    pub coverage: &'a ScopeCoverageCredential,
    pub depends_on_unverified_assumption: bool,
    pub candidate_injected_fields: &'a BTreeSet<String>,
    pub candidate_submitted_world_ids: Option<&'a BTreeSet<String>>,
    pub candidate_extra_worlds: &'a [ChallengeWorld],
}

/// 逐点纤维核验报告
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiberCertificationReport {
    pub verdict: EpistemicVerdictStatus,
    pub qualification_level: QualificationLevel,
    pub compatible_world_ids: Vec<String>,
    pub positive_world_count: usize,
    pub negative_world_count: usize,
    pub stripped_unobservable_fields: Vec<String>,
}

fn find_distinguishing_fields(
    observer: &HostObserverSpec,
    pos_world: &ChallengeWorld,
    neg_world: &ChallengeWorld,
) -> Vec<DistinguishingField> {
    let mut fields: Vec<DistinguishingField> = observer
        .acquirable_field_costs
        .iter()
        .filter(|(field, _)| !observer.authorized_observable_fields.contains(*field))
        .filter_map(|(field, &cost)| {
            let pv = pos_world.latent_state.get(field).cloned();
            let nv = neg_world.latent_state.get(field).cloned();
            if pv != nv {
                Some(DistinguishingField {
                    field_name: field.clone(),
                    acquisition_cost: cost,
                    positive_value: pv,
                    negative_value: nv,
                })
            } else {
                None
            }
        })
        .collect();
    fields.sort_by(|a, b| {
        a.acquisition_cost
            .cmp(&b.acquisition_cost)
            .then_with(|| a.field_name.cmp(&b.field_name))
    });
    fields
}

/// 给定实测记录 $o$ 与冻结挑战族 $\mathcal{K}$，执行宿主独立观察器下的逐点纤维包含裁决
pub fn certify_pointwise_fiber(
    req: &FiberCertificationRequest<'_>,
) -> Result<FiberCertificationReport, VerifyError> {
    if let Some(submitted_ids) = req.candidate_submitted_world_ids {
        req.family.validate_integrity(submitted_ids)?;
    }

    let stripped_unobservable_fields: Vec<String> = req
        .candidate_injected_fields
        .iter()
        .filter(|f| !req.observer.authorized_observable_fields.contains(*f))
        .cloned()
        .collect();

    let authorized_observed: BTreeMap<String, serde_json::Value> = req
        .observer
        .authorized_observable_fields
        .iter()
        .filter_map(|f| req.observed_record.get(f).map(|v| (f.clone(), v.clone())))
        .collect();

    let present_nulls: BTreeSet<&ChallengeNullKind> =
        req.family.worlds.iter().map(|w| &w.null_kind).collect();
    let missing_mandatory_nulls: Vec<String> = req
        .family
        .mandatory_null_kinds
        .iter()
        .filter(|nk| !present_nulls.contains(nk))
        .map(|nk| format!("{nk:?}"))
        .collect();

    let compatible_host: Vec<&ChallengeWorld> = req
        .family
        .worlds
        .iter()
        .filter(|w| {
            w.satisfies_verified_constraints && req.observer.project(w) == authorized_observed
        })
        .collect();
    let host_pos_count = compatible_host
        .iter()
        .filter(|w| w.hypothesis_holds)
        .count();

    let compatible: Vec<&ChallengeWorld> = compatible_host
        .into_iter()
        .chain(req.candidate_extra_worlds.iter().filter(|w| {
            w.satisfies_verified_constraints && req.observer.project(w) == authorized_observed
        }))
        .collect();

    let compatible_world_ids: Vec<String> = compatible.iter().map(|w| w.world_id.clone()).collect();
    let pos_worlds: Vec<&ChallengeWorld> = compatible
        .iter()
        .copied()
        .filter(|w| w.hypothesis_holds)
        .collect();
    let neg_worlds: Vec<&ChallengeWorld> = compatible
        .iter()
        .copied()
        .filter(|w| !w.hypothesis_holds)
        .collect();

    let verdict = if compatible.is_empty() {
        EpistemicVerdictStatus::RefutedOrInconsistent {
            reason_code: "CONTRADICTION_EMPTY_FIBER".into(),
            details: vec![format!(
                "no compatible world in frozen family '{}' matches authorized observation",
                req.family.family_version
            )],
        }
    } else if !pos_worlds.is_empty() && !neg_worlds.is_empty() {
        let p0 = pos_worlds[0];
        let n0 = neg_worlds[0];
        let distinguishing_fields = find_distinguishing_fields(req.observer, p0, n0);
        EpistemicVerdictStatus::UnidentifiedCompetingWorlds {
            diverging_pair: DivergingWorldPair {
                positive_world_id: p0.world_id.clone(),
                negative_world_id: n0.world_id.clone(),
                shared_authorized_observation: authorized_observed,
            },
            distinguishing_fields,
        }
    } else if !pos_worlds.is_empty() {
        let missing_submitted_ids = req.candidate_submitted_world_ids.is_none();
        if !req.coverage.closure_complete
            || req.depends_on_unverified_assumption
            || !missing_mandatory_nulls.is_empty()
            || host_pos_count == 0
            || missing_submitted_ids
        {
            let mut unless_conditions = Vec::new();
            if missing_submitted_ids {
                unless_conditions.push(UnlessCondition {
                    condition_id: "world_set_integrity_unverified".into(),
                    description:
                        "candidate_submitted_world_ids omitted; challenge set integrity unverified"
                            .into(),
                    distinguishing_field: Some("candidate_submitted_world_ids".into()),
                });
            }
            if !req.coverage.closure_complete {
                unless_conditions.push(UnlessCondition {
                    condition_id: "incomplete_scope_coverage".into(),
                    description: "scope coverage closure_complete is false".into(),
                    distinguishing_field: None,
                });
            }
            if req.depends_on_unverified_assumption {
                unless_conditions.push(UnlessCondition {
                    condition_id: "unverified_assumption_dependency".into(),
                    description: "support depends on unverified assumption".into(),
                    distinguishing_field: None,
                });
            }
            if host_pos_count == 0 {
                unless_conditions.push(UnlessCondition {
                    condition_id: "candidate_unfrozen_positive_world".into(),
                    description:
                        "compatible positive witness comes solely from unfrozen candidate extra worlds"
                            .into(),
                    distinguishing_field: None,
                });
            }
            for nk in &missing_mandatory_nulls {
                unless_conditions.push(UnlessCondition {
                    condition_id: format!("missing_null_kind:{nk}"),
                    description: format!("mandatory null kind '{nk}' missing from challenge set"),
                    distinguishing_field: None,
                });
            }
            let mut covered_scope = req.coverage.clone();
            if missing_submitted_ids {
                covered_scope.closure_complete = false;
            }
            EpistemicVerdictStatus::ConditionallySupported {
                unless_conditions,
                if_observed: Vec::new(),
                covered_scope,
            }
        } else {
            EpistemicVerdictStatus::CertifiedInK
        }
    } else if req.coverage.closure_complete
        && !req.depends_on_unverified_assumption
        && missing_mandatory_nulls.is_empty()
    {
        EpistemicVerdictStatus::RefutedOrInconsistent {
            reason_code: "REFUTED_IN_K".into(),
            details: vec![format!(
                "all compatible worlds in '{}' falsify H",
                req.family.family_version
            )],
        }
    } else {
        EpistemicVerdictStatus::UnknownUnobserved {
            missing_premises: missing_mandatory_nulls,
        }
    };

    let qualification_level = verdict.qualification_level();
    Ok(FiberCertificationReport {
        verdict,
        qualification_level,
        compatible_world_ids,
        positive_world_count: pos_worlds.len(),
        negative_world_count: neg_worlds.len(),
        stripped_unobservable_fields,
    })
}
