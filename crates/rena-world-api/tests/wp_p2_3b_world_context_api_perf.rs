use rena_world_api::spi::{
    BranchQuotaPolicy, ClockSpec, DimensionsSpec, MechanismBundle, PerspectiveSpec,
    MAX_WORLD_CONTEXT_NODES,
};
use rena_world_api::WorldEngine;
use rena_world_store_rdf::WorldContextRequest;
use std::time::Instant;

fn minimal_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p2-3b-api-ctx-perf".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        ..MechanismBundle::default()
    }
}

fn seed_100k_engine(secret_prefix: &str) -> (WorldEngine, usize) {
    let engine = WorldEngine::open_rdf_memory();
    let mut ttl = String::with_capacity(6_500_000);
    ttl.push_str(
        "@prefix ex: <urn:test:apiperf:> .\n\
         @prefix cog: <urn:rena:cognition:> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         ex:alice rdf:type ex:Actor .\n",
    );
    let mut count = 26usize;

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

    let remaining = 100_000usize.saturating_sub(count);
    for i in 0..remaining {
        let a = i % 25_000;
        let offset = (i / 25_000) * 7 + 1;
        let b = (a + offset) % 25_000;
        ttl.push_str(&format!("ex:bg_{a} ex:bgRel ex:bg_{b} .\n"));
    }

    engine
        .set_quota_policy(BranchQuotaPolicy {
            max_payload_bytes: 8 * 1024 * 1024,
            ..BranchQuotaPolicy::default()
        })
        .unwrap();
    engine
        .init_branch_from_turtle("w", "main", ttl.as_bytes(), Some(minimal_bundle()))
        .unwrap();
    let triple_count = engine
        .snapshot(&"w".into(), &"main".into())
        .unwrap()
        .state_quads()
        .len();
    assert_eq!(triple_count, 100_000, "got {triple_count}");
    (engine, triple_count)
}

#[test]
fn world_engine_100k_triples_actor_context_release_p95_under_300ms() {
    let (engine, triple_count) = seed_100k_engine("vault_alpha");
    let req = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:apiperf:alice".into(),
        },
        seeds: vec![
            "urn:test:apiperf:alice".into(),
            "urn:test:apiperf:vault_alpha_0".into(),
        ],
        damping: Some(0.5),
        max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
        predicates: None,
        ..WorldContextRequest::default()
    };

    let warmups = if cfg!(debug_assertions) { 1 } else { 2 };
    let iters = if cfg!(debug_assertions) { 2 } else { 15 };

    for _ in 0..warmups {
        let (res, _) = engine
            .world_context("w", "main", &req, Some("default:bench"), &[], None)
            .unwrap();
        assert!(res.nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    }

    let mut samples_ms = Vec::with_capacity(iters);
    let mut last_nodes = Vec::new();
    for _ in 0..iters {
        let t0 = Instant::now();
        let (res, _) = engine
            .world_context("w", "main", &req, Some("default:bench"), &[], None)
            .unwrap();
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_nodes = res.nodes;
    }

    assert!(!last_nodes.is_empty());
    assert!(last_nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    assert!(last_nodes.iter().all(|n| n.node_kind != "literal"));
    assert!(
        !last_nodes.iter().any(|n| n.id.contains("vault_")),
        "hidden private node leaked into WorldEngine world_context"
    );

    if cfg!(not(debug_assertions)) {
        let (engine_b, _) = seed_100k_engine("vault_omega");
        let req_b = WorldContextRequest {
            seeds: vec![
                "urn:test:apiperf:alice".into(),
                "urn:test:apiperf:vault_omega_0".into(),
            ],
            ..req
        };
        let (res_b, _) = engine_b
            .world_context("w", "main", &req_b, Some("default:bench"), &[], None)
            .unwrap();
        assert_eq!(last_nodes, res_b.nodes);
    }

    samples_ms.sort_by(f64::total_cmp);
    let p50 = samples_ms[samples_ms.len() / 2];
    let p95_idx = ((samples_ms.len() as f64) * 0.95).ceil() as usize;
    let p95 = samples_ms[p95_idx.saturating_sub(1).min(samples_ms.len() - 1)];
    let max_ms = *samples_ms.last().unwrap();

    println!(
        "T-07 world_context_100k_triples (world-api real EpistemicEngine) triples={triple_count} mode={} p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );

    #[cfg(not(debug_assertions))]
    assert!(
        p95 < 300.0,
        "WorldEngine world_context 100k release p95={p95:.2}ms exceeded 300.0ms SLO (p50={p50:.2}ms, max={max_ms:.2}ms)"
    );
}

#[test]
fn api_world_context_include_facts_100k_triples_p95_under_300ms() {
    let (engine, triple_count) = seed_100k_engine("vault_alpha");
    let req = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:apiperf:alice".into(),
        },
        seeds: vec![
            "urn:test:apiperf:alice".into(),
            "urn:test:apiperf:vault_alpha_0".into(),
        ],
        damping: Some(0.5),
        max_nodes: Some(MAX_WORLD_CONTEXT_NODES as i64),
        predicates: None,
        include_facts: true,
    };

    let warmups = if cfg!(debug_assertions) { 1 } else { 2 };
    let iters = if cfg!(debug_assertions) { 2 } else { 15 };
    for _ in 0..warmups {
        let (res, _) = engine
            .world_context("w", "main", &req, Some("default:bench"), &[], None)
            .unwrap();
        assert!(res.nodes.len() <= MAX_WORLD_CONTEXT_NODES);
    }

    let mut samples_ms = Vec::with_capacity(iters);
    let mut last_res = None;
    for _ in 0..iters {
        let t0 = Instant::now();
        let (res, _) = engine
            .world_context("w", "main", &req, Some("default:bench"), &[], None)
            .unwrap();
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_res = Some(res);
    }

    let res = last_res.unwrap();
    assert!(
        !res.entity_facts.is_empty(),
        "API include_facts=true must populate entity_facts"
    );
    assert!(res.entity_facts.len() <= 500, "facts exceeded 500 cap");
    assert!(
        !res.entity_facts
            .iter()
            .any(|f| f.subject.contains("vault_") || f.object.contains("vault_")),
        "hidden vault entity leaked into API entity_facts"
    );

    let (baseline, _) = engine
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                include_facts: false,
                ..req.clone()
            },
            Some("default:bench"),
            &[],
            None,
        )
        .unwrap();
    assert!(baseline.entity_facts.is_empty());
    assert_eq!(res.nodes, baseline.nodes);

    samples_ms.sort_by(f64::total_cmp);
    let p50 = samples_ms[samples_ms.len() / 2];
    let p95_idx = ((samples_ms.len() as f64) * 0.95).ceil() as usize;
    let p95 = samples_ms[p95_idx.saturating_sub(1).min(samples_ms.len() - 1)];
    let max_ms = *samples_ms.last().unwrap();
    println!(
        "T-07 api_world_context_include_facts_100k_triples (world-api) triples={triple_count} facts={} mode={} p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
        res.entity_facts.len(),
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    #[cfg(not(debug_assertions))]
    assert!(
        p95 < 300.0,
        "API world_context(include_facts=true) 100k release p95={p95:.2}ms exceeded 300.0ms SLO"
    );
}
