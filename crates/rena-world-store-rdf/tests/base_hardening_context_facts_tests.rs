use rena_rdf::term::Term;
use rena_storage::MemoryDataset;
use rena_world_spi::{
    compute_reader_view_digest, ActorId, ActorView, BranchReplayLog, ClockSpec, CognitionDelta,
    CommittedEvent, ConditionExpr, DimensionsSpec, EpistemicEngine, FactValue, MechanismBundle,
    PerspectiveSpec, ReaderView, SpiResult, Truth4, WorldView, COG_VISIBILITY, COG_WORLD_TRUTH,
    MAX_WORLD_CONTEXT_NODES,
};
use rena_world_store_rdf::{RdfWorldStore, WorldContextRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

struct HardeningPrivateEpistemic;

impl EpistemicEngine for HardeningPrivateEpistemic {
    fn project_view(&self, view: &dyn WorldView, actor: &ActorId) -> SpiResult<ActorView> {
        let mut private_subjects = BTreeSet::new();
        for q in view.state_quads() {
            if q.p.0 == COG_VISIBILITY {
                if let Term::Literal(l) = &q.o {
                    if l.lexical == "private" {
                        if let Term::NamedNode(n) = &q.s {
                            private_subjects.insert(n.0.clone());
                        }
                    }
                }
            }
        }
        let mut visible_facts = Vec::new();
        for q in view.state_quads() {
            if q.p.0 == COG_VISIBILITY || q.p.0 == COG_WORLD_TRUTH {
                continue;
            }
            if let Term::NamedNode(s) = &q.s {
                if private_subjects.contains(&s.0) {
                    continue;
                }
                if let Term::NamedNode(o) = &q.o {
                    if private_subjects.contains(&o.0) {
                        continue;
                    }
                }
                visible_facts.push((s.0.clone(), q.p.0.clone(), FactValue::from_term(&q.o)));
            }
        }
        Ok(ActorView {
            world_id: view.world_id().clone(),
            branch_id: view.branch_id().clone(),
            actor: view.prefixes().expand(actor),
            current_time_bits: view.current_time().to_bits(),
            prefixes: view.prefixes().clone(),
            visible_facts,
            assertions: vec![],
            claim_truths: BTreeMap::new(),
        })
    }

    fn project_reader_view(
        &self,
        view: &dyn WorldView,
        _log: &BranchReplayLog,
        reveal_cursor: u64,
        _revealed_events: &BTreeSet<String>,
    ) -> SpiResult<ReaderView> {
        let av = self.project_view(view, &"reader".into())?;
        Ok(ReaderView {
            world_id: av.world_id,
            branch_id: av.branch_id,
            reveal_cursor,
            as_of_time_bits: av.current_time_bits,
            view_digest: compute_reader_view_digest(
                view.world_id(),
                view.branch_id(),
                reveal_cursor,
                view.current_time(),
                &BTreeSet::new(),
                &BTreeMap::new(),
                &[],
            ),
            prefixes: av.prefixes,
            visible_facts: av.visible_facts,
            assertions: Vec::new(),
            claim_truths: BTreeMap::new(),
            visible_events: Vec::new(),
            active_gate_count: 0,
        })
    }

    fn eval_truth4(&self, _: &ActorView, _: &ConditionExpr) -> SpiResult<Truth4> {
        Ok(Truth4::Unknown)
    }

    fn propagate_observation(
        &self,
        _: &dyn WorldView,
        _: &CommittedEvent,
    ) -> SpiResult<Vec<CognitionDelta>> {
        Ok(Vec::new())
    }
}

fn init_world_with_secret(secret_code: &str) -> RdfWorldStore<MemoryDataset> {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    let ttl = format!(
        "@prefix ex: <urn:test:facts:> .\n\
         @prefix cog: <urn:rena:cognition:> .\n\
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         ex:Depot a ex:Facility ; ex:grainStock \"18000.0\"^^xsd:double ; ex:links ex:Outpost ; ex:cites ex:PublicClaim .\n\
         ex:Outpost ex:troops \"80000.0\"^^xsd:double .\n\
         ex:PublicClaim a cog:Claim ; cog:worldTruth \"T\" ; cog:about ex:Depot ; ex:note \"public-note\" .\n\
         ex:SecretVault cog:visibility \"private\" ; ex:secretCode \"{secret_code}\" ; ex:connects ex:Depot .\n"
    );
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "context-facts".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        ..Default::default()
    };
    store
        .init_branch_from_turtle("w", "main", ttl.as_bytes(), Some(bundle))
        .unwrap();
    store
}

#[test]
fn world_context_include_facts_projects_safe_literals_without_leaking_secrets() {
    let ep = HardeningPrivateEpistemic;
    let store_a = init_world_with_secret("alpha_secret_999");
    let store_b = init_world_with_secret("omega_secret_111");

    // 1. Default include_facts=false emits empty entity_facts.
    let res_default = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Actor {
                    actor: "ex:Depot".into(),
                },
                seeds: vec!["ex:Depot".into()],
                max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
                ..WorldContextRequest::default()
            },
            Some(&ep),
            None,
        )
        .unwrap();
    assert!(res_default.entity_facts.is_empty());

    // 2. include_facts=true under Actor returns literal values for visible nodes and obeys non-interference.
    let req_facts = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "ex:Depot".into(),
        },
        seeds: vec!["ex:Depot".into(), "ex:SecretVault".into()],
        max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
        include_facts: true,
        ..WorldContextRequest::default()
    };
    let res_a = store_a
        .world_context("w", "main", &req_facts, Some(&ep), None)
        .unwrap();
    let res_b = store_b
        .world_context("w", "main", &req_facts, Some(&ep), None)
        .unwrap();

    assert_eq!(res_a.entity_facts, res_b.entity_facts);
    assert!(
        res_a.entity_facts.iter().any(|f| f.subject == "ex:Depot"
            && f.predicate == "ex:grainStock"
            && f.object == "18000.0"
            && f.is_literal),
        "expected literal grainStock in entity_facts: {:?}",
        res_a.entity_facts
    );
    assert!(
        res_a.entity_facts.iter().any(|f| f.subject == "ex:Outpost"
            && f.predicate == "ex:troops"
            && f.object == "80000.0"
            && f.is_literal),
        "expected linked node literal troops in entity_facts: {:?}",
        res_a.entity_facts
    );
    let dumped = serde_json::to_string(&res_a.entity_facts).unwrap();
    assert!(!dumped.contains("alpha_secret_999"));
    assert!(!dumped.contains("SecretVault"));
    assert!(!dumped.contains("worldTruth"));

    // 3. Reader perspective with include_facts=true preserves non-interference as well.
    let reader_res = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Reader {
                    reveal_cursor: 0,
                    revealed_events: BTreeSet::new(),
                },
                seeds: vec!["ex:Depot".into()],
                include_facts: true,
                ..WorldContextRequest::default()
            },
            Some(&ep),
            None,
        )
        .unwrap();
    assert!(!reader_res.entity_facts.is_empty());
    let reader_dump = serde_json::to_string(&reader_res.entity_facts).unwrap();
    assert!(!reader_dump.contains("alpha_secret_999"));
    assert!(!reader_dump.contains("SecretVault"));

    // 4. Even under Omniscient perspective, cog:worldTruth and urn:rena:sys:* must be stripped.
    let omni_res = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Omniscient,
                seeds: vec!["ex:PublicClaim".into(), "ex:Depot".into()],
                include_facts: true,
                ..WorldContextRequest::default()
            },
            None,
            None,
        )
        .unwrap();
    let omni_dump = serde_json::to_string(&omni_res.entity_facts).unwrap();
    assert!(omni_dump.contains("public-note"));
    assert!(!omni_dump.contains("worldTruth"));
    assert!(!omni_dump.contains("urn:rena:sys:"));
}
