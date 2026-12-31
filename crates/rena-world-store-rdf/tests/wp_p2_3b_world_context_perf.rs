use rena_rdf::term::Term;
use rena_storage::MemoryDataset;
use rena_world_spi::{
    ActorId, ActorView, BranchQuotaPolicy, BranchReplayLog, ClockSpec, CognitionDelta,
    CommittedEvent, ConditionExpr, DimensionsSpec, EpistemicEngine, FactValue, MechanismBundle,
    PerspectiveSpec, ReaderView, SpiResult, Truth4, WorldStore, WorldView, COG_VISIBILITY,
    MAX_WORLD_CONTEXT_NODES,
};
use rena_world_store_rdf::{RdfWorldStore, WorldContextRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

struct ScalePrivateEpistemic;

impl EpistemicEngine for ScalePrivateEpistemic {
    fn project_view(&self, view: &dyn WorldView, actor: &ActorId) -> SpiResult<ActorView> {
        let mut private_subjects = std::collections::HashSet::new();
        let mut quad_count = 0usize;
        view.visit_state_quads(&mut |q| {
            quad_count += 1;
            if q.p.0 == COG_VISIBILITY {
                if let Term::Literal(l) = &q.o {
                    if l.lexical == "private" {
                        if let Term::NamedNode(n) = &q.s {
                            private_subjects.insert(n.0.clone());
                        }
                    }
                }
            }
        });
        let mut visible_facts = Vec::with_capacity(quad_count);
        view.visit_state_quads(&mut |q| {
            if q.p.0 == COG_VISIBILITY {
                return;
            }
            if let Term::NamedNode(s) = &q.s {
                if private_subjects.contains(s.0.as_str()) {
                    return;
                }
                if let Term::NamedNode(o) = &q.o {
                    if private_subjects.contains(o.0.as_str()) {
                        return;
                    }
                }
                visible_facts.push((s.0.clone(), q.p.0.clone(), FactValue::from_term(&q.o)));
            }
        });
        Ok(ActorView {
            world_id: view.world_id().clone(),
            branch_id: view.branch_id().clone(),
            actor: view.prefixes().expand(actor),
            current_time_bits: view.current_time().to_bits(),
            prefixes: view.prefixes().clone(),
            visible_facts,
            assertions: Vec::new(),
            claim_truths: BTreeMap::new(),
        })
    }

    fn project_reader_view(
        &self,
        _view: &dyn WorldView,
        _log: &BranchReplayLog,
        _reveal_cursor: u64,
        _revealed_events: &BTreeSet<String>,
    ) -> SpiResult<ReaderView> {
        unreachable!("not used in actor benchmark")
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

fn minimal_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p2-3b-ctx-perf".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        ..MechanismBundle::default()
    }
}

fn build_100k_world(secret_prefix: &str) -> RdfWorldStore<MemoryDataset> {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    let mut ttl = String::with_capacity(6_500_000);
    ttl.push_str(
        "@prefix ex: <urn:test:perf:> .\n\
         @prefix cog: <urn:rena:cognition:> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         ex:alice rdf:type ex:Actor .\n",
    );
    let mut count = 26usize; // ex:alice type + 25 unique ex:alice -> ex:hub_{0..24}

    // Visible neighborhood triples around ex:alice (star + rings)
    for i in 0..250 {
        let h = i % 25;
        let next = (i + 1) % 250;
        ttl.push_str(&format!(
            "ex:alice ex:knows ex:hub_{h} .\n\
             ex:hub_{h} ex:linksTo ex:clue_{i} .\n\
             ex:clue_{i} ex:supports ex:vis_{next} .\n\
             ex:clue_{i} ex:tag \"clue_{i}\" .\n"
        ));
        count += 3;
    }

    // 1,000 strictly hidden triples touching secret subjects (must NEVER appear in Actor context)
    for i in 0..250 {
        let next = (i + 1) % 250;
        ttl.push_str(&format!(
            "ex:{secret_prefix}_{i} cog:visibility \"private\" .\n\
             ex:{secret_prefix}_{i} ex:connects ex:alice .\n\
             ex:{secret_prefix}_{i} ex:secretCode \"secret_{i}\" .\n\
             ex:{secret_prefix}_{i} ex:hiddenLink ex:{secret_prefix}_{next} .\n"
        ));
        count += 4;
    }

    // Pad with distinct public background graph edges to reach exact >= 100,000 unique triples
    let remaining = 100_000usize.saturating_sub(count);
    for i in 0..remaining {
        let a = i % 25_000;
        let offset = (i / 25_000) * 7 + 1;
        let b = (a + offset) % 25_000;
        ttl.push_str(&format!("ex:bg_{a} ex:bgRel ex:bg_{b} .\n"));
    }

    store
        .set_quota_policy(BranchQuotaPolicy {
            max_payload_bytes: 8 * 1024 * 1024,
            ..BranchQuotaPolicy::default()
        })
        .unwrap();
    store
        .init_branch_from_turtle("w", "main", ttl.as_bytes(), Some(minimal_bundle()))
        .unwrap();
    store
}

#[test]
fn world_context_100k_triples_actor_mask_latency_and_non_interference() {
    let ep = ScalePrivateEpistemic;
    let store = build_100k_world("secret_alpha");
    let snap = store.snapshot(&"w".into(), &"main".into()).unwrap();
    let triple_count = snap.state_quads().len();
    assert!(
        triple_count == 100_000,
        "expected exactly 100_000 triples, got {triple_count}"
    );
    drop(snap);

    let req = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:perf:alice".into(),
        },
        seeds: vec![
            "urn:test:perf:alice".into(),
            "urn:test:perf:secret_alpha_0".into(),
        ],
        damping: Some(0.5),
        max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
        predicates: None,
        ..WorldContextRequest::default()
    };

    let warmups = if cfg!(debug_assertions) { 1 } else { 2 };
    let iters = if cfg!(debug_assertions) { 2 } else { 15 };

    for _ in 0..warmups {
        let res = store
            .world_context("w", "main", &req, Some(&ep), None)
            .unwrap();
        assert!(res.nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    }

    let mut samples_ms = Vec::with_capacity(iters);
    let mut last_res = None;
    for _ in 0..iters {
        let t0 = Instant::now();
        let res = store
            .world_context("w", "main", &req, Some(&ep), None)
            .unwrap();
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_res = Some(res);
    }

    let res_a = last_res.unwrap();
    assert!(!res_a.nodes.is_empty());
    assert!(res_a.nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    assert!(res_a.nodes.iter().all(|n| n.node_kind != "literal"));
    assert!(
        !res_a.nodes.iter().any(|n| n.id.contains("secret_")),
        "hidden secret node leaked into world_context!"
    );

    // Verify exact non-interference against altered hidden secrets
    if cfg!(not(debug_assertions)) {
        let store_b = build_100k_world("secret_omega");
        let req_b = WorldContextRequest {
            seeds: vec![
                "urn:test:perf:alice".into(),
                "urn:test:perf:secret_omega_0".into(),
            ],
            ..req
        };
        let res_b = store_b
            .world_context("w", "main", &req_b, Some(&ep), None)
            .unwrap();
        assert_eq!(
            res_a.nodes, res_b.nodes,
            "non-interference violated on 100k graph"
        );
    }

    samples_ms.sort_by(f64::total_cmp);
    let p50 = samples_ms[samples_ms.len() / 2];
    let p95_idx = ((samples_ms.len() as f64) * 0.95).ceil() as usize;
    let p95 = samples_ms[p95_idx.saturating_sub(1).min(samples_ms.len() - 1)];
    let max_ms = *samples_ms.last().unwrap();

    println!(
        "T-07 world_context_100k_triples (store-rdf) triples={triple_count} mode={} p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );

    #[cfg(not(debug_assertions))]
    assert!(
        p95 < 300.0,
        "world_context 100k release p95={p95:.2}ms exceeded 300.0ms SLO (p50={p50:.2}ms, max={max_ms:.2}ms)"
    );
}

#[test]
fn perf_world_context_include_facts_100k_triples_p95_under_300ms() {
    let ep = ScalePrivateEpistemic;
    let store = build_100k_world("secret_alpha");
    let snap = store.snapshot(&"w".into(), &"main".into()).unwrap();
    let triple_count = snap.state_quads().len();
    assert_eq!(triple_count, 100_000);
    drop(snap);

    let req = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:perf:alice".into(),
        },
        seeds: vec![
            "urn:test:perf:alice".into(),
            "urn:test:perf:secret_alpha_0".into(),
        ],
        damping: Some(0.5),
        max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
        predicates: None,
        include_facts: true,
    };

    let warmups = if cfg!(debug_assertions) { 1 } else { 2 };
    let iters = if cfg!(debug_assertions) { 2 } else { 15 };
    for _ in 0..warmups {
        let res = store
            .world_context("w", "main", &req, Some(&ep), None)
            .unwrap();
        assert!(res.nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    }

    let mut samples_ms = Vec::with_capacity(iters);
    let mut last_res = None;
    for _ in 0..iters {
        let t0 = Instant::now();
        let res = store
            .world_context("w", "main", &req, Some(&ep), None)
            .unwrap();
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_res = Some(res);
    }

    let res = last_res.unwrap();
    assert!(
        !res.entity_facts.is_empty(),
        "include_facts=true must return facts"
    );
    assert!(res.entity_facts.len() <= 500, "facts exceeded 500 cap");
    let node_subjects: BTreeSet<&str> = res
        .nodes
        .iter()
        .flat_map(|n| [n.id.as_str(), n.compact_id.as_str()])
        .collect();
    assert!(
        res.entity_facts
            .iter()
            .all(|f| node_subjects.contains(f.subject.as_str())),
        "all entity_facts subjects must belong to returned nodes"
    );
    assert!(
        !res.entity_facts
            .iter()
            .any(|f| f.subject.contains("secret_") || f.object.contains("secret_")),
        "hidden secret leaked into entity_facts!"
    );

    let baseline = store
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                include_facts: false,
                ..req.clone()
            },
            Some(&ep),
            None,
        )
        .unwrap();
    assert_eq!(
        res.nodes, baseline.nodes,
        "include_facts must not change PPR nodes"
    );
    assert!(baseline.entity_facts.is_empty());

    samples_ms.sort_by(f64::total_cmp);
    let p50 = samples_ms[samples_ms.len() / 2];
    let p95_idx = ((samples_ms.len() as f64) * 0.95).ceil() as usize;
    let p95 = samples_ms[p95_idx.saturating_sub(1).min(samples_ms.len() - 1)];
    let max_ms = *samples_ms.last().unwrap();
    println!(
        "T-07 world_context_include_facts_100k_triples (store-rdf) triples={triple_count} facts={} mode={} p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
        res.entity_facts.len(),
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    #[cfg(not(debug_assertions))]
    assert!(
        p95 < 300.0,
        "world_context(include_facts=true) 100k release p95={p95:.2}ms exceeded 300.0ms SLO"
    );
}
