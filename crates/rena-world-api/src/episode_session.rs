use crate::facade::WorldEngine;
use rena_world_compiler::{compile_isomorphic_draft, IsomorphicBenchmarkDraft};
use rena_world_policy::PointwiseCalibratedPolicy;
use rena_world_spi::{
    ActionInvocation, ActionSchema, ActorId, ActorView, BranchId, DecisionPolicy, GoalSpec,
    GroundedAction, HeadDigest, IntegrationBudget, MechanismBundle, PlanSearchResult,
    PolicyDecision, SearchBudget, SpiError, SpiResult, Truth4, WorldId, COG_WORLD_TRUTH,
};
use std::collections::BTreeMap;

/// Outcome of rehearsing an actor's next causal turn without mutating authoritative world state.
#[derive(Debug, Clone)]
pub struct EpisodeRehearsalReport {
    pub actor: ActorId,
    pub actor_view: ActorView,
    pub grounded_actions: Vec<GroundedAction>,
    pub previews: Vec<rena_world_spi::ActionConsequencePreview>,
    pub recommended: PolicyDecision,
    pub planner_result: Option<PlanSearchResult>,
}

/// Authoritative commit receipt for a single causal episode turn.
#[derive(Debug, Clone)]
pub struct EpisodeTurnReceipt {
    pub turn_id: String,
    pub head_digest: HeadDigest,
    pub current_time: f64,
    pub triggered_events: Vec<(String, f64)>,
    pub action_events_committed: usize,
}

/// Domain-neutral consistency audit checking candidate claims against epistemic and stock truth.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeConsistencyAudit {
    pub consistent: bool,
    pub epistemic_violations: Vec<String>,
    pub resource_violations: Vec<String>,
    pub state_violations: Vec<String>,
}

/// Backward-compatible type aliases for callers using earlier milestone terminology.
pub type ChapterRehearsalReport = EpisodeRehearsalReport;
pub type ChapterCausalReceipt = EpisodeTurnReceipt;
pub type ChapterConsistencyAudit = EpisodeConsistencyAudit;

/// Stateful coordinator driving multi-turn causal rehearsal, execution, and consistency auditing
/// over any ON-HDS `WorldEngine` domain.
pub struct CausalEpisodeSession {
    pub engine: WorldEngine,
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub base_ns: String,
    pub prefix: String,
    pub schemas: Vec<ActionSchema>,
    op_seq: usize,
}

pub type ChapterCreationSession = CausalEpisodeSession;

impl CausalEpisodeSession {
    /// Compiles an `IsomorphicBenchmarkDraft` and initializes its authoritative RDF branch.
    pub fn bootstrap_from_draft(
        engine: WorldEngine,
        world: &str,
        branch: &str,
        draft: &IsomorphicBenchmarkDraft,
        base_ns: &str,
    ) -> SpiResult<Self> {
        let pkg = compile_isomorphic_draft(draft, base_ns)?;
        Self::bootstrap_from_turtle(
            engine,
            world,
            branch,
            pkg.turtle.as_bytes(),
            pkg.mechanism_bundle,
            base_ns,
            &pkg.prefix,
        )
    }

    /// Initializes an episode session directly from raw RDF Turtle and a `MechanismBundle`.
    pub fn bootstrap_from_turtle(
        engine: WorldEngine,
        world: &str,
        branch: &str,
        turtle: &[u8],
        bundle: MechanismBundle,
        base_ns: &str,
        prefix: &str,
    ) -> SpiResult<Self> {
        engine.init_branch_from_turtle(world, branch, turtle, Some(bundle.clone()))?;
        Ok(Self {
            engine,
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            base_ns: base_ns.to_string(),
            prefix: prefix.to_string(),
            schemas: bundle.action_schemas,
            op_seq: 0,
        })
    }

    pub fn resolve_iri(&self, raw: &str) -> String {
        if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("urn:") {
            return raw.to_string();
        }
        let prefixed = format!("{}:", self.prefix);
        if let Some(rest) = raw.strip_prefix(&prefixed) {
            format!("{}{rest}", self.base_ns)
        } else {
            format!("{}{raw}", self.base_ns)
        }
    }

    /// Rehearses candidate actions on the current branch without mutating authoritative head.
    pub fn rehearse_turn(
        &self,
        actor: &str,
        horizon_time: f64,
        policy: &dyn DecisionPolicy,
        goal: Option<&GoalSpec>,
    ) -> SpiResult<EpisodeRehearsalReport> {
        let actor_iri = self.resolve_iri(actor);
        let actor_view =
            self.engine
                .project_actor_view(&self.world_id, &self.branch_id, &actor_iri)?;
        let grounded_actions = self.engine.ground_actions_for(
            &self.world_id,
            &self.branch_id,
            &actor_iri,
            &self.schemas,
        )?;
        if grounded_actions.is_empty() {
            return Err(SpiError::PolicyError(format!(
                "no grounded actions available for actor '{actor_iri}'"
            )));
        }

        let budget = IntegrationBudget::default();
        let previews = self.engine.preview_actions_for(
            &self.world_id,
            &self.branch_id,
            &actor_iri,
            &grounded_actions,
            horizon_time,
            &budget,
        )?;
        let recommended =
            self.engine
                .select_policy(policy, &actor_view, &grounded_actions, &previews)?;

        let planner_result = match goal {
            Some(g) => Some(self.engine.search_witnesses(
                &self.world_id,
                &self.branch_id,
                g,
                &SearchBudget {
                    max_depth: 3,
                    beam_width: 24,
                    max_expansions: 500,
                },
            )?),
            None => None,
        };

        Ok(EpisodeRehearsalReport {
            actor: actor_iri,
            actor_view,
            grounded_actions,
            previews,
            recommended,
            planner_result,
        })
    }

    /// Commits a selected discrete action and advances continuous world dynamics atomically.
    pub fn commit_turn(
        &mut self,
        turn_id: &str,
        invocation: ActionInvocation,
        advance_time: f64,
    ) -> SpiResult<EpisodeTurnReceipt> {
        self.op_seq += 1;
        let act_op = format!("turn:{turn_id}:act:{}", self.op_seq);
        let act_receipt = self.engine.step_action(
            &self.world_id,
            &self.branch_id,
            &invocation,
            &self.schemas,
            act_op,
        )?;

        if advance_time <= 0.0 {
            return Ok(EpisodeTurnReceipt {
                turn_id: turn_id.to_string(),
                head_digest: act_receipt.new_head,
                current_time: act_receipt.committed_time,
                triggered_events: Vec::new(),
                action_events_committed: act_receipt.events_committed,
            });
        }

        let adv_op = format!("turn:{turn_id}:adv:{}", self.op_seq);
        let summary = self.engine.advance_time(
            &self.world_id,
            &self.branch_id,
            advance_time,
            &IntegrationBudget::default(),
            adv_op,
        )?;
        let triggered_events = summary
            .triggered
            .into_iter()
            .map(|t| (t.emit_event, t.crossing_time))
            .collect();

        Ok(EpisodeTurnReceipt {
            turn_id: turn_id.to_string(),
            head_digest: summary.final_head,
            current_time: summary.final_time,
            triggered_events,
            action_events_committed: act_receipt.events_committed,
        })
    }

    /// Audits proposed claims against the actor's Belnap Truth4 epistemic view and live stock truth.
    pub fn audit_draft(
        &self,
        actor: &str,
        claimed_resource_uses: &[(&str, &str, f64)],
        revealed_claims: &[&str],
        expected_stock_bounds: &[(&str, &str, f64, f64)],
    ) -> SpiResult<EpisodeConsistencyAudit> {
        let actor_iri = self.resolve_iri(actor);
        let view = self
            .engine
            .project_actor_view(&self.world_id, &self.branch_id, &actor_iri)?;
        let snap = self.engine.snapshot(&self.world_id, &self.branch_id)?;

        let mut epistemic_violations = Vec::new();
        for &claim in revealed_claims {
            let claim_iri = self.resolve_iri(claim);
            let actor_truth = view
                .claim_truths
                .get(&claim_iri)
                .copied()
                .unwrap_or(Truth4::Unknown);
            if actor_truth == Truth4::Unknown {
                epistemic_violations.push(format!(
                    "epistemic leak: actor '{actor}' reveals unknown claim '{claim}'"
                ));
                continue;
            }
            if actor_truth == Truth4::Conflict {
                epistemic_violations.push(format!(
                    "epistemic conflict: actor '{actor}' asserts contradictory evidence on '{claim}'"
                ));
                continue;
            }
            if let Some(world_term) = snap
                .object_values(&claim_iri, COG_WORLD_TRUTH)
                .into_iter()
                .next()
            {
                let world_code = match &world_term {
                    rena_rdf::term::Term::Literal(l) => l.lexical.as_str(),
                    rena_rdf::term::Term::NamedNode(n) => n.0.as_str(),
                    _ => "",
                };
                if !world_code.is_empty() {
                    let world_truth = Truth4::from_code(world_code)?;
                    if actor_truth != world_truth {
                        epistemic_violations.push(format!(
                            "belief/world mismatch: actor '{actor}' holds {actor_truth:?} while worldTruth is {world_truth:?} on '{claim}'"
                        ));
                    }
                }
            }
        }

        let mut resource_violations = Vec::new();
        for &(entity, prop, required) in claimed_resource_uses {
            let ent_iri = self.resolve_iri(entity);
            let pred_iri = self.resolve_iri(prop);
            let actual = read_scalar_opt(snap.as_ref(), &ent_iri, &pred_iri).unwrap_or(0.0);
            if !required.is_finite() || required < 0.0 || actual + 1e-9 < required {
                resource_violations.push(format!(
                    "depleted resource hallucination: {entity}.{prop} available={actual:.3} < required={required:.3}"
                ));
            }
        }

        let mut state_violations = Vec::new();
        for &(entity, prop, min_v, max_v) in expected_stock_bounds {
            let ent_iri = self.resolve_iri(entity);
            let pred_iri = self.resolve_iri(prop);
            let actual = read_scalar_opt(snap.as_ref(), &ent_iri, &pred_iri);
            match actual {
                Some(v) if v >= min_v - 1e-9 && v <= max_v + 1e-9 => {}
                Some(v) => state_violations.push(format!(
                    "state contradiction: {entity}.{prop}={v:.3} outside [{min_v:.3}, {max_v:.3}]"
                )),
                None => state_violations.push(format!(
                    "missing state scalar: {entity}.{prop} not present on snapshot"
                )),
            }
        }

        let consistent = epistemic_violations.is_empty()
            && resource_violations.is_empty()
            && state_violations.is_empty();
        Ok(EpisodeConsistencyAudit {
            consistent,
            epistemic_violations,
            resource_violations,
            state_violations,
        })
    }

    pub fn rehearse_chapter(
        &self,
        actor: &str,
        horizon_days: f64,
        policy: &dyn DecisionPolicy,
        goal: Option<&GoalSpec>,
    ) -> SpiResult<EpisodeRehearsalReport> {
        self.rehearse_turn(actor, horizon_days, policy, goal)
    }

    pub fn commit_chapter_turn(
        &mut self,
        chapter_id: &str,
        invocation: ActionInvocation,
        advance_days: f64,
    ) -> SpiResult<EpisodeTurnReceipt> {
        self.commit_turn(chapter_id, invocation, advance_days)
    }

    pub fn audit_chapter_draft(
        &self,
        actor: &str,
        claimed_resource_uses: &[(&str, &str, f64)],
        revealed_claims: &[&str],
        expected_stock_bounds: &[(&str, &str, f64, f64)],
    ) -> SpiResult<EpisodeConsistencyAudit> {
        self.audit_draft(
            actor,
            claimed_resource_uses,
            revealed_claims,
            expected_stock_bounds,
        )
    }

    /// Exposes typed reference to `PointwiseCalibratedPolicy` when distilling session trajectories.
    pub fn pointwise_default_policy() -> PointwiseCalibratedPolicy {
        PointwiseCalibratedPolicy::default()
    }
}

fn read_scalar_opt(view: &dyn rena_world_spi::WorldView, subj: &str, pred: &str) -> Option<f64> {
    view.object_values(subj, pred)
        .into_iter()
        .find_map(|term| match term {
            rena_rdf::term::Term::Literal(l) => l.lexical.parse::<f64>().ok(),
            _ => None,
        })
}

/// Counts result bindings containing `key` across native SPARQL query output rows.
pub fn extract_named_graph_counts(
    rows: &[BTreeMap<String, rena_rdf::term::Term>],
    key: &str,
) -> usize {
    rows.iter().filter(|r| r.contains_key(key)).count()
}
