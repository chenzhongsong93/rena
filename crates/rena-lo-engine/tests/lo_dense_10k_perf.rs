use rena_lo_engine::{
    execute_ripple, AwakenBudget, AwakenRequest, CanonicalSnapshotView, LoAwakenService,
    RippleRequest, SchemaEpochService, SchemaLoadOptions,
};
use rena_lo_spi::{
    AuthorityMode, JsonTerm, LoQuotaPolicy, LoRef, LoResult, LoSnapshotView, RefResolverReadPort,
    RippleCandidateInput, RippleQuadJson,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Instant;

const EX: &str = "https://example.org/dense#";
const G_DATA: &str = "https://example.org/graphs/data";
const G_STATE: &str = "https://example.org/graphs/state";

const BASELINE_AWAKEN_SHA256: &str =
    "af45e0daf0c75d3b664fdb1780a7a75c799984dd85719e5c97416207bed6d8a6";
const BASELINE_SCOPED_SHA256: &str =
    "f5c1a38d288b83b2783c43f87710c567185f52df99026e02d089a7927127c114";
const BASELINE_RIPPLE_SHA256: &str =
    "18168a55662e37842231e9ab7fd1a1d4a194159a8973f523b24a9bd3258752ea";

struct MemResolver {
    ds: Arc<MemoryDataset>,
}

impl RefResolverReadPort for MemResolver {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let gens = match target_ref {
            LoRef::Canonical { generations } => generations.as_ref(),
            _ => None,
        };
        let snap = CanonicalSnapshotView::capture_with_options(
            self.ds.as_ref(),
            dataset,
            1,
            cursor_override.unwrap_or(0),
            gens,
            None,
            None,
            overlay_adds,
            overlay_deletes,
        )?;
        Ok(Arc::new(snap))
    }
}

const DENSE_SCHEMA_TTL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/dense#> .

ex:Character rdfs:subClassOf rmeta:Perspective .
ex:coPresentAt rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Character .
ex:memberOfFaction rdfs:subPropertyOf rmeta:membership ; rdfs:domain ex:Character .
ex:signalsTo rdfs:subPropertyOf rmeta:channel ; rdfs:domain ex:Character .
ex:FactionHall rmeta:bridgeable true ; rmeta:maxFanout 32 .
ex:PublicSquare rmeta:bridgeable false .

ex:tensionDim rdfs:subPropertyOf rmeta:signal .
ex:rivalDilemma rdfs:subPropertyOf ex:tensionDim ;
  rmeta:salience "0.80"^^xsd:decimal .
ex:hiddenThreat rdfs:subPropertyOf ex:tensionDim ;
  rmeta:salience "0.90"^^xsd:decimal .
ex:allianceShift rdfs:subPropertyOf ex:tensionDim ;
  rmeta:salience "0.60"^^xsd:decimal .
ex:powerRelay rdfs:subPropertyOf ex:tensionDim ;
  rmeta:salience "0.45"^^xsd:decimal .

ex:CharacterShape a sh:NodeShape ;
  sh:targetClass ex:Character ;
  rmeta:validFrom "0"^^xsd:nonNegativeInteger ;
  sh:property [
    sh:path ex:belongsTo ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
  ] .

ex:DenseRules a rmeta:RuleSet ;
  rmeta:prologue "PREFIX ex: <https://example.org/dense#> PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n" .

ex:RuleRivalDilemma a rmeta:Rule ;
  rmeta:inRuleSet ex:DenseRules ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:rivalDilemma ?b } WHERE {
  ?a ex:alliedWith ?m .
  ?b ex:alliedWith ?m .
  ?a ex:hostileTo ?b .
  NOT { ?a ex:truceWith ?b }
}
""" .

ex:RuleHiddenThreat a rmeta:Rule ;
  rmeta:inRuleSet ex:DenseRules ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:hiddenThreat ?c } WHERE {
  ?a ex:knowsSecret ?s .
  ?b ex:targetsSecret ?s .
  ?a ex:coPresentAt ?loc .
  ?b ex:coPresentAt ?loc .
  ?c ex:coPresentAt ?loc .
  FILTER(?a != ?c && ?b != ?c)
}
""" .

ex:RuleAllianceShift a rmeta:Rule ;
  rmeta:inRuleSet ex:DenseRules ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:allianceShift ?b } WHERE {
  ?a ex:hostileTo ?x .
  ?b ex:hostileTo ?x .
  ?a ex:signalsTo ?b .
  FILTER(?a != ?b)
}
""" .

ex:RulePowerRelay a rmeta:Rule ;
  rmeta:inRuleSet ex:DenseRules ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:powerRelay ?b } WHERE {
  ?a ex:controls ?r .
  ?b ex:seeks ?r .
}
""" .
"#;

fn build_dense_dataset(
    heavy_srl: bool,
) -> (
    Arc<MemoryDataset>,
    Arc<SchemaEpochService>,
    LoAwakenService,
    usize,
) {
    let ds = Arc::new(MemoryDataset::new(1));
    let epoch_svc = Arc::new(SchemaEpochService::new());
    epoch_svc.boot_self_check().expect("boot self check");

    epoch_svc
        .publish_epoch_with_options(
            ds.as_ref(),
            1,
            "dense_10k",
            DENSE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Upstream),
                canonical_graphs: Some(vec![G_DATA.into(), G_STATE.into()]),
                require_precondition: false,
            },
        )
        .expect("publish dense schema");

    let mut ttl = String::with_capacity(600_000);
    ttl.push_str(
        "@prefix ex: <https://example.org/dense#> .\n\
         @prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n",
    );

    for f in 0..6 {
        ttl.push_str(&format!(
            "ex:FactionHall_{f} a ex:FactionHall .\n\
             ex:Square_{f} a ex:PublicSquare .\n"
        ));
    }
    for i in 0..200 {
        let f = i % 6;
        let loc = i % 25;
        ttl.push_str(&format!(
            "ex:C{i} a ex:Character ; \
             ex:belongsTo ex:Faction_{f} ; \
             ex:memberOfFaction ex:FactionHall_{f} ; \
             ex:coPresentAt ex:Room_{loc} ; \
             ex:coPresentAt ex:Square_{f} ; \
             ex:tag \"char-{i}\" ; \
             ex:note \"arc-{}\" ; \
             ex:status \"active\" .\n",
            i % 10
        ));
    }

    if heavy_srl {
        for i in 0..200 {
            for step in 1..=6 {
                let j = (i + step * 3) % 200;
                ttl.push_str(&format!("ex:C{i} ex:alliedWith ex:C{j} .\n"));
            }
            for step in 1..=4 {
                let j = (i + step * 7 + 1) % 200;
                ttl.push_str(&format!("ex:C{i} ex:hostileTo ex:C{j} .\n"));
            }
            for step in 1..=2 {
                let k = (i + step * 5) % 100;
                ttl.push_str(&format!("ex:C{i} ex:controls ex:Relic_{k} .\n"));
                let m = (i + step * 9 + 2) % 100;
                ttl.push_str(&format!("ex:C{i} ex:seeks ex:Relic_{m} .\n"));
            }
            for step in 1..=2 {
                let s = (i + step * 11) % 160;
                ttl.push_str(&format!("ex:C{i} ex:knowsSecret ex:Secret_{s} .\n"));
                let s2 = (i + step * 13 + 3) % 160;
                ttl.push_str(&format!("ex:C{i} ex:targetsSecret ex:Secret_{s2} .\n"));
            }
            for step in 1..=8 {
                let j = (i + step * 17 + 5) % 200;
                ttl.push_str(&format!("ex:C{i} ex:observed ex:Event_{}_{} .\n", i, j));
            }
            for step in 1..=6 {
                let j = (i + step * 19 + 4) % 200;
                ttl.push_str(&format!("ex:C{i} ex:rumorFrom ex:C{j} .\n"));
            }
            for k in 0..11 {
                ttl.push_str(&format!("ex:C{i} ex:attr_{k} \"val-{i}-{k}\" .\n"));
            }
            if i % 4 == 0 {
                let j = (i + 1) % 200;
                ttl.push_str(&format!("ex:C{i} ex:signalsTo ex:C{j} .\n"));
            }
            if i % 10 == 0 {
                let j = (i + 7) % 200;
                ttl.push_str(&format!("ex:C{i} ex:truceWith ex:C{j} .\n"));
            }
        }
    } else {
        // Realistic ~10.2k multi-perspective graph: ~150-350 derived signals, dense narrative facts.
        for i in 0..200 {
            if i < 40 {
                for step in 1..=2 {
                    let j = (i + step * 3) % 40;
                    ttl.push_str(&format!("ex:C{i} ex:alliedWith ex:C{j} .\n"));
                }
                let h = (i + 8) % 40;
                ttl.push_str(&format!("ex:C{i} ex:hostileTo ex:C{h} .\n"));
            }
            if i < 60 && i % 3 == 0 {
                ttl.push_str(&format!("ex:C{i} ex:controls ex:Relic_{} .\n", i / 3));
                ttl.push_str(&format!(
                    "ex:C{} ex:seeks ex:Relic_{} .\n",
                    (i + 1) % 60,
                    i / 3
                ));
            }
            if i < 20 && i % 2 == 0 {
                let s = i / 2;
                ttl.push_str(&format!("ex:C{i} ex:knowsSecret ex:Secret_{s} .\n"));
                ttl.push_str(&format!(
                    "ex:C{} ex:targetsSecret ex:Secret_{s} .\n",
                    (i + 25) % 200
                ));
            }
            if i < 20 && i % 4 == 0 {
                ttl.push_str(&format!("ex:C{i} ex:signalsTo ex:C{} .\n", (i + 1) % 40));
            }
            if i < 40 && i % 10 == 0 {
                ttl.push_str(&format!("ex:C{i} ex:truceWith ex:C{} .\n", (i + 8) % 40));
            }
            for step in 1..=14 {
                let j = (i + step * 17 + 5) % 200;
                ttl.push_str(&format!("ex:C{i} ex:observed ex:Event_{i}_{j} .\n"));
            }
            for step in 1..=12 {
                let j = (i + step * 19 + 4) % 200;
                ttl.push_str(&format!("ex:C{i} ex:rumorFrom ex:C{j} .\n"));
            }
            for k in 0..15 {
                ttl.push_str(&format!("ex:C{i} ex:attr_{k} \"val-{i}-{k}\" .\n"));
            }
        }
    }

    for p in 0..6 {
        let holder = format!("ex:C{p}");
        for b in 0..8 {
            let target_a = (p * 11 + b * 7) % 200;
            let target_b = (target_a + 3) % 200;
            let pred = if b % 2 == 0 {
                "ex:alliedWith"
            } else {
                "ex:hostileTo"
            };
            let tv = if b % 3 == 0 {
                "rmeta:False"
            } else {
                "rmeta:True"
            };
            ttl.push_str(&format!(
                "ex:Bel_{p}_{b} a rmeta:Belief ; \
                 rdf:reifies <<( ex:C{target_a} {pred} ex:C{target_b} )>> ; \
                 rmeta:holder {holder} ; \
                 rmeta:truthValue {tv} .\n"
            ));
            if b == 5 {
                ttl.push_str(&format!(
                    "<< ex:C{target_a} {pred} ex:C{target_b} ~ ex:Wt_{p}_{b} >> rmeta:worldTruth rmeta:False .\n"
                ));
            }
        }
    }

    let parsed: Vec<Quad> = TurtleStarParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse dense turtle");

    let g_data = NamedNode::new(G_DATA);
    let g_state = NamedNode::new(G_STATE);
    let mut tx = ds.begin_write().expect("begin_write");
    for (idx, q) in parsed.iter().enumerate() {
        let q_data = Quad {
            g: Some(g_data.clone()),
            ..q.clone()
        };
        tx.insert(&q_data).expect("insert data quad");
        if idx % 7 == 0 && !matches!(q.s, Term::Triple(_)) {
            let q_state = Quad {
                g: Some(g_state.clone()),
                ..q.clone()
            };
            tx.insert(&q_state).expect("insert state dup quad");
        }
    }
    tx.commit().expect("commit dense graph");

    let total_quads = parsed.len();
    let svc = LoAwakenService::new(epoch_svc.clone());
    (ds, epoch_svc, svc, total_quads)
}

fn make_base_req() -> AwakenRequest {
    AwakenRequest {
        focus: vec![format!("{EX}C0"), format!("{EX}C1")],
        target_anchors: vec![format!("{EX}C18")],
        perspectives: (0..6).map(|i| format!("{EX}C{i}")).collect(),
        cursor: 100,
        budget: AwakenBudget {
            max_signals: 20,
            max_dormant_nodes: 12,
            max_bridges: 6,
        },
        ..Default::default()
    }
}

fn make_ripple_req(base_req: &AwakenRequest) -> RippleRequest {
    RippleRequest {
        focus: base_req.focus.clone(),
        target_anchors: base_req.target_anchors.clone(),
        perspectives: base_req.perspectives.clone(),
        cursor: 100,
        ref_target: Some(LoRef::Canonical { generations: None }),
        facets: Default::default(),
        rank_by: None,
        budget: base_req.budget.clone(),
        include_open_facts: true,
        ablate: None,
        caller_scope_actor: None,
        factored_hypotheses: None,
        preferences: None,
        verification: None,
        staleness_weight: None,
        staleness_window_cursors: None,
        candidates: vec![
            RippleCandidateInput {
                id: "cand-1".into(),
                label: Some("truce".into()),
                adds: vec![RippleQuadJson {
                    s: JsonTerm::Iri {
                        value: format!("{EX}C0"),
                    },
                    p: format!("{EX}truceWith"),
                    o: JsonTerm::Iri {
                        value: format!("{EX}C8"),
                    },
                    g: None,
                }],
                deletes: vec![],
                adds_rdf: None,
                deletes_rdf: None,
            },
            RippleCandidateInput {
                id: "cand-2".into(),
                label: Some("hostile".into()),
                adds: vec![RippleQuadJson {
                    s: JsonTerm::Iri {
                        value: format!("{EX}C1"),
                    },
                    p: format!("{EX}hostileTo"),
                    o: JsonTerm::Iri {
                        value: format!("{EX}C25"),
                    },
                    g: None,
                }],
                deletes: vec![],
                adds_rdf: None,
                deletes_rdf: None,
            },
            RippleCandidateInput {
                id: "cand-3".into(),
                label: Some("remove-ally".into()),
                adds: vec![],
                deletes: vec![RippleQuadJson {
                    s: JsonTerm::Iri {
                        value: format!("{EX}C0"),
                    },
                    p: format!("{EX}alliedWith"),
                    o: JsonTerm::Iri {
                        value: format!("{EX}C3"),
                    },
                    g: None,
                }],
                adds_rdf: None,
                deletes_rdf: None,
            },
            RippleCandidateInput {
                id: "cand-4".into(),
                label: Some("seek-relic".into()),
                adds: vec![RippleQuadJson {
                    s: JsonTerm::Iri {
                        value: format!("{EX}C0"),
                    },
                    p: format!("{EX}seeks"),
                    o: JsonTerm::Iri {
                        value: format!("{EX}Relic_1"),
                    },
                    g: None,
                }],
                deletes: vec![],
                adds_rdf: None,
                deletes_rdf: None,
            },
            RippleCandidateInput {
                id: "cand-5".into(),
                label: Some("control-relic".into()),
                adds: vec![RippleQuadJson {
                    s: JsonTerm::Iri {
                        value: format!("{EX}C1"),
                    },
                    p: format!("{EX}controls"),
                    o: JsonTerm::Iri {
                        value: format!("{EX}Relic_2"),
                    },
                    g: None,
                }],
                deletes: vec![],
                adds_rdf: None,
                deletes_rdf: None,
            },
        ],
    }
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() - 1) as f64 * p).ceil() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn sha256_json<T: serde::Serialize>(val: &T) -> String {
    let bytes = serde_json::to_vec(val).expect("serialize response");
    let mut h = Sha256::new();
    h.update(&bytes);
    format!("{:x}", h.finalize())
}

fn run_dense_suite(label: &str, heavy_srl: bool, assert_digests: bool, assert_sla: bool) {
    let (ds, epoch_svc, svc, parsed_quad_count) = build_dense_dataset(heavy_srl);
    let snap_check = CanonicalSnapshotView::capture(ds.as_ref(), "dense_10k", 1, 100, None, None)
        .expect("capture check snapshot");
    let mut merged_count = 0usize;
    snap_check.visit_merged_quads(None, None, None, true, &mut |_| {
        merged_count += 1;
        true
    });
    println!("[{label}] parsed_triples={parsed_quad_count} merged_quads={merged_count}");
    assert!(merged_count >= 9_500, "graph must be ~10k dense quads");

    let base_req = make_base_req();
    let probe = svc
        .awaken_dataset(ds.as_ref(), 1, "dense_10k", &base_req, true, None)
        .expect("awaken probe");
    assert_eq!(probe.epistemic_views.len(), 6);
    assert!(
        !probe.epistemic_gaps.is_empty(),
        "must produce epistemic gaps"
    );
    assert!(
        !probe.signal_facets.is_empty(),
        "must produce signal facets"
    );
    let displayed_signals: usize = probe.signal_facets.iter().map(|f| f.signals.len()).sum();
    assert!(displayed_signals <= 20, "max_signals cap must apply");
    assert!(
        probe.truncations.signals_capped,
        "dense graph must exercise OP2 ProofPath truncation"
    );
    assert!(
        probe.shacl_violations.is_empty(),
        "valid graph must conform"
    );

    let probe_digest = sha256_json(&probe);
    let visible_counts: Vec<usize> = probe
        .epistemic_views
        .iter()
        .map(|v| v.visible_triple_count)
        .collect();
    let facet_sums: Vec<(String, usize, String)> = probe
        .signal_facets
        .iter()
        .map(|f| {
            (
                f.dimension.clone(),
                f.signals.len(),
                format!("{:.6}", f.salience_sum),
            )
        })
        .collect();
    println!(
        "[{label}] awaken_probe sha256={probe_digest} gaps={} visible_counts={visible_counts:?} facets={facet_sums:?}",
        probe.epistemic_gaps.len()
    );

    let mut scoped_req = base_req.clone();
    scoped_req.caller_scope_actor = Some(format!("{EX}C2"));
    let scoped_probe = svc
        .awaken_dataset(ds.as_ref(), 1, "dense_10k", &scoped_req, false, None)
        .expect("scoped awaken probe");
    assert_eq!(scoped_probe.epistemic_views.len(), 1);
    assert!(scoped_probe.epistemic_gaps.is_empty());
    let scoped_digest = sha256_json(&scoped_probe);
    println!(
        "[{label}] scoped_probe sha256={scoped_digest} visible={}",
        scoped_probe.epistemic_views[0].visible_triple_count
    );

    for w in 0..2 {
        let mut r = base_req.clone();
        r.cursor = 200 + w;
        let resp = svc
            .awaken_dataset(ds.as_ref(), 1, "dense_10k", &r, true, None)
            .expect("warmup awaken");
        assert!(!resp.meta.cache_hit);
    }
    let mut awaken_samples = Vec::with_capacity(12);
    for i in 0..12 {
        let mut r = base_req.clone();
        r.cursor = 300 + i;
        let t0 = Instant::now();
        let resp = svc
            .awaken_dataset(ds.as_ref(), 1, "dense_10k", &r, true, None)
            .expect("bench awaken");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!resp.meta.cache_hit);
        awaken_samples.push(ms);
    }
    let awaken_p50 = percentile_ms(&awaken_samples, 0.50);
    let awaken_p95 = percentile_ms(&awaken_samples, 0.95);
    println!(
        "[{label}] awaken cold n=12 P50={awaken_p50:.2}ms P95={awaken_p95:.2}ms samples={awaken_samples:.1?}"
    );

    let resolver = MemResolver {
        ds: Arc::clone(&ds),
    };
    let epoch_entry = epoch_svc
        .active_epoch(ds.as_ref(), 1, "dense_10k")
        .expect("active epoch");
    let quota = LoQuotaPolicy::default();
    let ripple_req = make_ripple_req(&base_req);
    let ripple_probe = execute_ripple(
        &resolver,
        &svc,
        epoch_entry.as_deref(),
        "dense_10k",
        &ripple_req,
        &quota,
        true,
        None,
    )
    .expect("ripple probe");
    assert_eq!(ripple_probe.candidates.len(), 5);
    assert!(
        ripple_probe.clusters.len() >= 2,
        "distinct candidates should form >=2 clusters"
    );
    let ripple_digest = sha256_json(&ripple_probe);
    let cand_summaries: Vec<(String, usize, usize, String)> = ripple_probe
        .candidates
        .iter()
        .map(|c| {
            (
                c.id.clone(),
                c.added_signal_count,
                c.withdrawn_signal_count,
                c.cluster_id.clone(),
            )
        })
        .collect();
    println!(
        "[{label}] ripple_probe sha256={ripple_digest} base_sigs={} clusters={} cands={cand_summaries:?}",
        ripple_probe.base_signal_count,
        ripple_probe.clusters.len()
    );

    if assert_digests {
        assert_eq!(
            probe_digest, BASELINE_AWAKEN_SHA256,
            "awaken_probe SHA-256 drifted from baseline"
        );
        assert_eq!(
            scoped_digest, BASELINE_SCOPED_SHA256,
            "scoped_probe SHA-256 drifted from baseline"
        );
        assert_eq!(
            ripple_digest, BASELINE_RIPPLE_SHA256,
            "ripple_probe SHA-256 drifted from baseline"
        );
    }

    for _ in 0..2 {
        let _ = execute_ripple(
            &resolver,
            &svc,
            epoch_entry.as_deref(),
            "dense_10k",
            &ripple_req,
            &quota,
            true,
            None,
        )
        .expect("warmup ripple");
    }
    let mut ripple_samples = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let resp = execute_ripple(
            &resolver,
            &svc,
            epoch_entry.as_deref(),
            "dense_10k",
            &ripple_req,
            &quota,
            true,
            None,
        )
        .expect("bench ripple");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp.candidates.len(), 5);
        ripple_samples.push(ms);
    }
    let ripple_p50 = percentile_ms(&ripple_samples, 0.50);
    let ripple_p95 = percentile_ms(&ripple_samples, 0.95);
    println!(
        "[{label}] ripple 5-cand n=10 P50={ripple_p50:.2}ms P95={ripple_p95:.2}ms samples={ripple_samples:.1?}"
    );

    if assert_sla {
        #[cfg(not(debug_assertions))]
        {
            assert!(
                awaken_p95 <= 120.0,
                "10k dense /lo/awaken P95 {awaken_p95:.2}ms exceeded 120ms budget"
            );
            assert!(
                ripple_p95 <= 500.0,
                "10k dense /lo/ripple P95 {ripple_p95:.2}ms exceeded 500ms budget"
            );
        }
    }
    let _ = assert_sla;
}

#[test]
fn lo_dense_10k_heavy_srl_zero_drift_equivalence() {
    run_dense_suite("dense_10k_heavy_srl", true, true, false);
}

#[test]
fn lo_dense_10k_multi_perspective_sla() {
    run_dense_suite("dense_10k_sla", false, false, true);
}
