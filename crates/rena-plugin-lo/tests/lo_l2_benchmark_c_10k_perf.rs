// 覆盖:§causal-execution#RENA-CE-L2-07 PERF-BENCH-C (T-14)
//! Benchmark C (`ST-C02`): 10k 稠密图谱 + 8 部门 Mandatory Marking RLS + 20 并发主体共享基快照
//! 与 10-hop `Rk45 / delay3` 混合演化 `--release` 性能与内存门禁。

use rena_lo_engine::{
    AwakenBudget, AwakenRequest, CanonicalSnapshotView, LoAwakenService, RowSecurityEngine,
    SchemaEpochService, SchemaLoadOptions,
};
use rena_lo_evolve::{runtime::LoRuntimeManager, LoEvolveService, SolverRegistry};
use rena_lo_spi::rls::{MarkingRuleDto, MarkingTargetDto, MarkingsPutRequestDto};
use rena_lo_spi::{
    AuthorityMode, CasTarget, EvolveRequestDto, HybridHorizonSpec, HybridTieBreakPolicy, LoRef,
};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, PrincipalMarkings, RlsPrincipalTier, WriteTx};
use serde_json::json;
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;

struct TrackingAllocator;

static ALLOC_CURRENT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_PEAK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL_ALLOC: TrackingAllocator = TrackingAllocator;

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            let cur = ALLOC_CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            let mut peak = ALLOC_PEAK.load(Ordering::Relaxed);
            while cur > peak {
                match ALLOC_PEAK.compare_exchange_weak(
                    peak,
                    cur,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(v) => peak = v,
                }
            }
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOC_CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let nptr = System.realloc(ptr, layout, new_size);
        if !nptr.is_null() {
            if new_size >= layout.size() {
                let diff = new_size - layout.size();
                let cur = ALLOC_CURRENT.fetch_add(diff, Ordering::Relaxed) + diff;
                let mut peak = ALLOC_PEAK.load(Ordering::Relaxed);
                while cur > peak {
                    match ALLOC_PEAK.compare_exchange_weak(
                        peak,
                        cur,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(v) => peak = v,
                    }
                }
            } else {
                ALLOC_CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        nptr
    }
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let idx = ((s.len().saturating_sub(1)) as f64 * p).ceil() as usize;
    s[idx.min(s.len() - 1)]
}

fn admin_pm() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    }
}

fn dept_pm(id: usize) -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: format!("agent-{id}"),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::from([format!("DEPT_{}", id % 8)]),
        deny_markings: BTreeSet::new(),
    }
}

fn turtle_str_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

type BenchWorld = (
    Arc<MemoryDataset>,
    Arc<SchemaEpochService>,
    Arc<LoAwakenService>,
    Arc<RowSecurityEngine>,
    Arc<LoEvolveService>,
);

fn build_10k_rls_world() -> BenchWorld {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep = Arc::new(SchemaEpochService::new());
    ep.boot_self_check().expect("boot self check");

    let mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "bench-c-10k-rls",
        "dimensions": {
            "base": ["kg", "day"],
            "conversions": [],
            "property_units": { "https://example.org/bc#stock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 5.0 },
        "flow_templates": [{
            "id": "delayed_supply",
            "description": "3rd-order Erlang delayed inflow",
            "match": { "entity_type": "https://example.org/bc#Hub", "var": "h" },
            "inflow": { "target": "h", "stock": "https://example.org/bc#stock" },
            "rate_expression": "delay3(10.0[kg/day], 2.0, 0.0[kg/day])",
            "rate_unit": "kg/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/bc#Hub",
            "stock": "https://example.org/bc#stock",
            "min": 0.0,
            "max": 100000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let schema_ttl = format!(
        r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix lo-sys: <urn:rena:lo:sys#> .
@prefix bc:    <https://example.org/bc#> .

bc:DeptOps rdfs:subClassOf rmeta:Perspective .
bc:linkedHub rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain bc:DeptOps .
bc:alertSig rdfs:subPropertyOf rmeta:signal ; rmeta:salience "0.8"^^xsd:decimal .
<urn:rena:lo:mech> lo-sys:mechanismsJson "{}" .

bc:Rules a rmeta:RuleSet ; rmeta:prologue "PREFIX bc: <https://example.org/bc#>\n" .
bc:AlertRule a rmeta:Rule ;
  rmeta:inRuleSet bc:Rules ;
  rmeta:validFrom 0 ;
  rmeta:srl "RULE {{ ?a bc:alertSig ?b }} WHERE {{ ?a bc:monitors ?b . ?b bc:status \"warn\" . }}" .
"#,
        turtle_str_escape(&mech.to_string())
    );
    ep.publish_epoch_with_options(
        ds.as_ref(),
        1,
        "default",
        schema_ttl.as_bytes(),
        RdfFormat::Turtle,
        false,
        Some(0),
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .expect("publish schema");

    // Seed ~10k triples partitioned across 8 department named graphs + 1 public Hub node.
    let mut tx = ds.begin_write().unwrap();
    let rdf_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let p_stock = NamedNode::new("https://example.org/bc#stock");
    let p_mon = NamedNode::new("https://example.org/bc#monitors");
    let p_status = NamedNode::new("https://example.org/bc#status");
    let p_attr = NamedNode::new("https://example.org/bc#attr");
    let p_link = NamedNode::new("https://example.org/bc#linkedHub");
    let c_hub = Term::NamedNode(NamedNode::new("https://example.org/bc#Hub"));
    let c_ops = Term::NamedNode(NamedNode::new("https://example.org/bc#DeptOps"));

    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/bc#HubMain")),
        rdf_type.clone(),
        c_hub,
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/bc#HubMain")),
        p_stock,
        rena_lo_evolve::clock::double_lit(500.0),
    ))
    .unwrap();

    for d in 0..8usize {
        let g = NamedNode::new(format!("urn:dept:g{d}"));
        let ops = Term::NamedNode(NamedNode::new(format!("https://example.org/bc#Ops{d}")));
        tx.insert(&Quad {
            g: Some(g.clone()),
            s: ops.clone(),
            p: rdf_type.clone(),
            o: c_ops.clone(),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(g.clone()),
            s: ops.clone(),
            p: p_link.clone(),
            o: Term::NamedNode(NamedNode::new("https://example.org/bc#HubMain")),
        })
        .unwrap();
        // ~1,250 triples per dept * 8 = ~10,000 triples total.
        for i in 0..312usize {
            let n = Term::NamedNode(NamedNode::new(format!(
                "https://example.org/bc#Node_{d}_{i}"
            )));
            tx.insert(&Quad {
                g: Some(g.clone()),
                s: ops.clone(),
                p: p_mon.clone(),
                o: n.clone(),
            })
            .unwrap();
            tx.insert(&Quad {
                g: Some(g.clone()),
                s: n.clone(),
                p: p_status.clone(),
                o: Term::Literal(Literal {
                    lexical: if i % 15 == 0 { "warn" } else { "ok" }.into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            })
            .unwrap();
            for k in 0..2 {
                tx.insert(&Quad {
                    g: Some(g.clone()),
                    s: n.clone(),
                    p: p_attr.clone(),
                    o: Term::Literal(Literal {
                        lexical: format!("v-{d}-{i}-{k}"),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                })
                .unwrap();
            }
        }
    }
    tx.commit().unwrap();

    let rls = Arc::new(RowSecurityEngine::new());
    let rules = (0..8)
        .map(|d| MarkingRuleDto {
            target: MarkingTargetDto::NamedGraph {
                graph_iri: format!("urn:dept:g{d}"),
            },
            required_markings: BTreeSet::from([format!("DEPT_{d}")]),
            denied_markings: BTreeSet::new(),
        })
        .collect();
    rls.put_markings_policy(
        ds.as_ref(),
        1,
        "default",
        &MarkingsPutRequestDto {
            marking_policy_enabled: true,
            default_required_marking: None,
            rules,
            expected_generation: None,
        },
        &CasTarget::default(),
        None,
    )
    .expect("enable 8-dept markings");

    let awk = Arc::new(LoAwakenService::new(Arc::clone(&ep)));
    let evo = Arc::new(LoEvolveService::new(
        Arc::clone(&ep),
        Arc::clone(&awk),
        Arc::clone(&rls),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        Arc::new(LoRuntimeManager::new()),
    ));
    (ds, ep, awk, rls, evo)
}

#[test]
fn st_c02_10k_eight_dept_rls_20_principals_and_10hop_hybrid_evolve_sla() {
    let (ds, ep, awk, rls, evo) = build_10k_rls_world();
    let epoch_entry = ep
        .active_epoch(ds.as_ref(), 1, "default")
        .expect("active epoch");

    // 1. Measure single full base snapshot live heap delta vs 20 concurrent RLS views via production cache.
    let single_snap_start = ALLOC_CURRENT.load(Ordering::Relaxed);
    let full_base = CanonicalSnapshotView::capture(ds.as_ref(), "default", 1, 1, None, None)
        .expect("base snap");
    let single_snap_bytes = ALLOC_CURRENT
        .load(Ordering::Relaxed)
        .saturating_sub(single_snap_start)
        .max(1);
    drop(full_base);

    let views_start = ALLOC_CURRENT.load(Ordering::Relaxed);
    let mut shared_views = Vec::with_capacity(20);
    for i in 0..20 {
        shared_views.push(
            rls.capture_shared_canonical_view(ds.as_ref(), 1, "default", 1, Some(&dept_pm(i)))
                .expect("capture shared canonical view"),
        );
    }
    let twenty_views_total = ALLOC_CURRENT
        .load(Ordering::Relaxed)
        .saturating_sub(views_start);
    let mem_ratio = (twenty_views_total as f64) / (single_snap_bytes as f64);
    println!(
        "[ST-C02] single_snap_bytes={single_snap_bytes} twenty_views_total={twenty_views_total} mem_ratio={mem_ratio:.4}x"
    );
    assert!(
        mem_ratio <= 1.25,
        "20 concurrent RLS views sharing production base_snap_cache exceeded 1.25x memory ratio: {mem_ratio:.4}x"
    );
    drop(shared_views);

    // Warmup RLS SPARQL & Awaken caches/filters.
    let can_ref = LoRef::Canonical { generations: None };
    for i in 0..8 {
        let pm = dept_pm(i);
        let _ = rls
            .execute_ref_sparql_query(
                ds.as_ref(),
                1,
                "default",
                &can_ref,
                None,
                "SELECT (COUNT(?s) AS ?c) WHERE { ?s <https://example.org/bc#status> \"warn\" }",
                &pm,
            )
            .expect("warmup sparql");
        let view = rls
            .capture_shared_canonical_view(ds.as_ref(), 1, "default", 1, Some(&pm))
            .expect("warmup shared view");
        let req = AwakenRequest {
            focus: vec![format!("https://example.org/bc#Ops{i}")],
            cursor: 1,
            budget: AwakenBudget::default(),
            ..Default::default()
        };
        let _ = awk
            .awaken_snapshot_rls(
                view.as_ref(),
                epoch_entry.as_deref(),
                &req,
                true,
                None,
                Some([i as u8; 32]),
            )
            .expect("warmup awaken");
    }

    // 2. 20 concurrent principals running RLS SPARQL & RLS Awaken.
    let bar = Arc::new(Barrier::new(20));
    let mut sparql_handles = Vec::new();
    for i in 0..20 {
        let ds_c = Arc::clone(&ds);
        let rls_c = Arc::clone(&rls);
        let bar_c = Arc::clone(&bar);
        sparql_handles.push(std::thread::spawn(move || {
            let pm = dept_pm(i);
            let can_ref = LoRef::Canonical { generations: None };
            bar_c.wait();
            let mut local = Vec::with_capacity(4);
            for _ in 0..4 {
                let t0 = Instant::now();
                let res = rls_c
                    .execute_ref_sparql_query(
                        ds_c.as_ref(),
                        1,
                        "default",
                        &can_ref,
                        None,
                        "SELECT ?s WHERE { ?s <https://example.org/bc#status> \"warn\" } LIMIT 25",
                        &pm,
                    )
                    .expect("rls sparql");
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert!(!res.to_string().is_empty());
                local.push(ms);
            }
            local
        }));
    }
    let sparql_samples: Vec<f64> = sparql_handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let sparql_p95 = percentile_ms(&sparql_samples, 0.95);
    println!(
        "[ST-C02] 20-principal RLS SPARQL P95={sparql_p95:.2}ms (n={})",
        sparql_samples.len()
    );

    let bar2 = Arc::new(Barrier::new(20));
    let mut awk_handles = Vec::new();
    for i in 0..20 {
        let ds_c = Arc::clone(&ds);
        let rls_c = Arc::clone(&rls);
        let awk_c = Arc::clone(&awk);
        let ep_c = epoch_entry.clone();
        let bar_c = Arc::clone(&bar2);
        awk_handles.push(std::thread::spawn(move || {
            let pm = dept_pm(i);
            bar_c.wait();
            let mut local = Vec::with_capacity(3);
            for k in 0..3 {
                let cursor = 10 + k;
                let req = AwakenRequest {
                    focus: vec![format!("https://example.org/bc#Ops{}", i % 8)],
                    cursor,
                    budget: AwakenBudget::default(),
                    ..Default::default()
                };
                let t0 = Instant::now();
                let view = rls_c
                    .capture_shared_canonical_view(ds_c.as_ref(), 1, "default", cursor, Some(&pm))
                    .expect("shared view");
                let resp = awk_c
                    .awaken_snapshot_rls(
                        view.as_ref(),
                        ep_c.as_deref(),
                        &req,
                        true,
                        None,
                        Some([(i % 8) as u8; 32]),
                    )
                    .expect("rls awaken");
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(resp.epistemic_views.len(), 1);
                local.push(ms);
            }
            local
        }));
    }
    let awk_samples: Vec<f64> = awk_handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let awk_p95 = percentile_ms(&awk_samples, 0.95);
    println!(
        "[ST-C02] 20-principal RLS Awaken P95={awk_p95:.2}ms (n={})",
        awk_samples.len()
    );

    // 3. 10-hop Rk45 / delay3 hybrid evolve SLA.
    let evo_req = EvolveRequestDto {
        target_ref: None,
        initial_adds: vec![],
        initial_deletes: vec![],
        schedule_events: vec![],
        horizon: HybridHorizonSpec {
            advance_sim_time: 1.0,
            max_ticks: 32,
            comm_dt: Some(0.1),
            ode_solver_id: "rena.solver.ode_rk45.v1".into(),
            integration_dt: 0.05,
            root_tol: 1e-9,
            max_substeps: 5000,
            max_hybrid_hops: 32,
            tie_break: HybridTieBreakPolicy::PriorityThenLexical,
        },
        dry_run: true,
        cas: None,
        idempotency_key: None,
        emit_prediction_receipts_for: vec![],
    };
    let _ = evo
        .execute_evolve(ds.as_ref(), 1, "default", &admin_pm(), true, &evo_req, None)
        .expect("warmup evolve");
    let mut evo_samples = Vec::with_capacity(12);
    for _ in 0..12 {
        let t0 = Instant::now();
        let resp = evo
            .execute_evolve(ds.as_ref(), 1, "default", &admin_pm(), true, &evo_req, None)
            .expect("10-hop hybrid evolve");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            resp.segments.len() >= 10,
            "expected >=10 hops, got {}",
            resp.segments.len()
        );
        evo_samples.push(ms);
    }
    let evo_p95 = percentile_ms(&evo_samples, 0.95);
    println!(
        "[ST-C02] 10-hop Rk45/delay3 hybrid evolve P95={evo_p95:.2}ms (n={})",
        evo_samples.len()
    );

    #[cfg(not(debug_assertions))]
    {
        assert!(
            sparql_p95 <= 65.0,
            "ST-C02 RLS SPARQL P95 {sparql_p95:.2}ms exceeded 65ms budget"
        );
        assert!(
            awk_p95 <= 65.0,
            "ST-C02 RLS Awaken P95 {awk_p95:.2}ms exceeded 65ms budget"
        );
        assert!(
            evo_p95 <= 120.0,
            "ST-C02 10-hop hybrid evolve P95 {evo_p95:.2}ms exceeded 120ms budget"
        );
    }
}
