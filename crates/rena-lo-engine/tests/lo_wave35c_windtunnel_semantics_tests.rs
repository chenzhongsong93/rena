use rena_lo_engine::{
    execute_ripple, AwakenRequest, CanonicalSnapshotView, LoAwakenService, ParetoEvaluationMode,
    ParetoMetricBasis, ParetoObjective, ParetoPreferenceSpec, RippleRequest, SchemaEpochService,
};
use rena_lo_spi::{
    JsonTerm, LoError, LoQuotaPolicy, LoRef, LoResult, LoSnapshotView, RefResolverReadPort,
    RippleCandidateInput, LO_REDACTED_IRI, LO_REDACTED_SHAPE_IRI, LO_SH_VIOLATION,
};
use rena_rdf::parser::RdfFormat;
use rena_sparql::{execute_update, parse_update};
use rena_storage::{Dataset, MemoryDataset};
use std::sync::Arc;

struct TestCanonicalResolver<D: Dataset> {
    ds: Arc<D>,
}

impl<D: Dataset + Send + Sync + 'static> RefResolverReadPort for TestCanonicalResolver<D> {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[rena_rdf::term::Quad]>,
        overlay_deletes: Option<&[rena_rdf::term::Quad]>,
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

fn insert_ttl_body(ds: &MemoryDataset, body: &str) {
    let upd = format!(
        "PREFIX ex: <https://example.org/w35c#>\n\
         PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n\
         PREFIX cog: <https://rena.xingdongweitu.com/ns/cognition#>\n\
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n\
         PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n\
         INSERT DATA {{ {body} }}"
    );
    execute_update(ds, &parse_update(&upd).unwrap()).unwrap();
}

const W35C_SCHEMA_TTL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/w35c#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:inRoom rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Actor .
ex:signalDim rdfs:subPropertyOf rmeta:signal .
ex:riskSignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.75"^^xsd:decimal .
ex:allySignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.40"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/w35c#> PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n" .

ex:RiskRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?a ex:riskSignal ?b } WHERE {
  ?a ex:threat ?b .
  NOT { ?a ex:mitigated ?b }
}
""" .

ex:AllyRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?a ex:allySignal ?b } WHERE {
  ?a ex:assist ?b .
}
""" .

ex:DeriveSecondSlotRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:slot "derived_two" } WHERE {
  ?s ex:triggerConflict "yes" .
}
""" .

ex:DeriveTagSlotRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:slot ?tag } WHERE {
  ?s ex:triggerTag ?tag .
}
""" .

ex:OneSlotShape a sh:NodeShape ;
    sh:targetNode ex:A ;
    rmeta:validFrom 1 ;
    sh:property ex:SlotPropShape .

ex:SlotBoxShape a sh:NodeShape ;
    sh:targetClass ex:SlotBox ;
    rmeta:validFrom 1 ;
    sh:property ex:SlotPropShape .

ex:SlotPropShape a sh:PropertyShape ;
    sh:path ex:slot ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom 1 .

ex:WarnShape a sh:NodeShape ;
    sh:targetNode ex:W ;
    rmeta:validFrom 1 ;
    sh:property ex:WarnPropShape .

ex:WarnPropShape a sh:PropertyShape ;
    sh:path ex:warnNote ;
    sh:maxCount 1 ;
    sh:severity sh:Warning ;
    rmeta:validFrom 1 .
"#;

#[test]
fn t_final_03_infeasible_direct_and_post_srl_excluded_from_frontier() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl_body(&ds, "ex:A ex:slot \"one\" .");

    let req = RippleRequest {
        cursor: 8,
        candidates: vec![
            RippleCandidateInput {
                id: "bad_direct".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:A ex:slot \"two\" ; ex:threat ex:X .\n".into()),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "bad_post_srl".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:A ex:triggerConflict \"yes\" ; ex:threat ex:Y .\n".into()),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "ok".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:B ex:memo ex:C .\n".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let res = rena_lo_engine::execute_ripple(
        &TestCanonicalResolver { ds: ds.clone() },
        &LoAwakenService::new(ep_svc),
        Some(&epoch),
        "w35c",
        &req,
        &LoQuotaPolicy::default(),
        true,
        None,
    )
    .unwrap();

    assert!(
        !res.pareto_frontier.contains(&"bad_direct".to_string()),
        "direct SHACL Violation must never enter pareto_frontier: {:?}",
        res.pareto_frontier
    );
    assert!(
        !res.pareto_frontier.contains(&"bad_post_srl".to_string()),
        "post-SRL derived SHACL Violation must never enter pareto_frontier: {:?}",
        res.pareto_frontier
    );
    assert!(
        res.pareto_frontier.contains(&"ok".to_string()),
        "feasible candidate 'ok' must remain in pareto_frontier: {:?}",
        res.pareto_frontier
    );
}

#[test]
fn t_final_04_budget_caps_zero_semantic_drift() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl_body(
        &ds,
        "ex:Viewer a ex:Actor ; rmeta:channel ex:Z . ex:Z ex:threat ex:Final .",
    );
    let svc = LoAwakenService::new(ep_svc);

    let run_cap = |cap: usize| {
        let mut req = RippleRequest {
            cursor: 8,
            perspectives: vec!["https://example.org/w35c#Viewer".into()],
            candidates: vec![
                RippleCandidateInput {
                    id: "cand_new".into(),
                    adds_rdf: Some(
                        "@prefix ex: <https://example.org/w35c#> .\nex:A ex:threat ex:B .\n".into(),
                    ),
                    ..Default::default()
                },
                RippleCandidateInput {
                    id: "cand_other".into(),
                    adds_rdf: Some(
                        "@prefix ex: <https://example.org/w35c#> .\nex:Q ex:memo ex:R .\n".into(),
                    ),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        req.budget.max_signals = cap;
        rena_lo_engine::execute_ripple(
            &TestCanonicalResolver { ds: ds.clone() },
            &svc,
            Some(&epoch),
            "w35c",
            &req,
            &LoQuotaPolicy::default(),
            true,
            None,
        )
        .unwrap()
    };

    let r1 = run_cap(1);
    let r64 = run_cap(64);
    let c1 = r1.candidates.iter().find(|c| c.id == "cand_new").unwrap();
    let c64 = r64.candidates.iter().find(|c| c.id == "cand_new").unwrap();
    assert_eq!(c1.withdrawn_signal_count, c64.withdrawn_signal_count);
    assert_eq!(c1.added_signal_count, c64.added_signal_count);
    assert_eq!(c1.facet_totals, c64.facet_totals);
    assert_eq!(c1.cluster_id, c64.cluster_id);
    assert_eq!(r1.pareto_frontier, r64.pareto_frontier);
}

#[test]
fn t_final_06_default_unranked_never_eliminates_mitigation() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl_body(&ds, "ex:Z ex:threat ex:Final .");

    let req = RippleRequest {
        cursor: 8,
        candidates: vec![
            RippleCandidateInput {
                id: "cand_escalate".into(),
                adds_rdf: Some(
                    "@prefix ex: <https://example.org/w35c#> .\nex:A ex:threat ex:B .\n".into(),
                ),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "cand_mitigate".into(),
                adds_rdf: Some(
                    "@prefix ex: <https://example.org/w35c#> .\nex:Z ex:mitigated ex:Final .\n"
                        .into(),
                ),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let res = rena_lo_engine::execute_ripple(
        &TestCanonicalResolver { ds: ds.clone() },
        &LoAwakenService::new(ep_svc),
        Some(&epoch),
        "w35c",
        &req,
        &LoQuotaPolicy::default(),
        true,
        None,
    )
    .unwrap();

    assert!(
        res.pareto_frontier.contains(&"cand_mitigate".to_string()),
        "unranked ripple must not eliminate risk mitigation candidate: {:?}",
        res.pareto_frontier
    );
}

#[test]
fn t_final_03_ten_direct_and_ten_post_srl_plus_warning_and_scoped_redaction() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    let svc = LoAwakenService::new(ep_svc);
    let resolver = TestCanonicalResolver { ds: ds.clone() };
    insert_ttl_body(
        &ds,
        "ex:Viewer a ex:Actor . \
         ex:A ex:slot \"one\" . \
         ex:W ex:warnNote \"w1\" . \
         ex:PublicBox a ex:SlotBox ; ex:slot \"pub1\" . \
         ex:SecretVault a ex:SlotBox ; cog:visibility \"private\" ; ex:slot \"sec1\" . \
         ex:PreBrokenSecret a ex:SlotBox ; cog:visibility \"private\" ; ex:slot \"pre1\" ; ex:slot \"pre2\" .",
    );

    let ok_cand = RippleCandidateInput {
        id: "ok".into(),
        adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:B ex:memo ex:C .\n".into()),
        ..Default::default()
    };
    let mut direct_infeasible = 0usize;
    let mut post_srl_infeasible = 0usize;
    for chunk_idx in 0..2 {
        let mut cands = Vec::new();
        for j in 0..5 {
            let idx = chunk_idx * 5 + j;
            cands.push(RippleCandidateInput {
                id: format!("direct_bad_{idx}"),
                adds_rdf: Some(format!(
                    "@prefix ex: <https://example.org/w35c#> .\nex:A ex:slot \"d_{idx}\" ; ex:threat ex:T_{idx} .\n"
                )),
                ..Default::default()
            });
        }
        cands.push(ok_cand.clone());
        let req = RippleRequest {
            cursor: 8,
            candidates: cands,
            ..Default::default()
        };
        let res = execute_ripple(
            &resolver,
            &svc,
            Some(&epoch),
            "w35c",
            &req,
            &LoQuotaPolicy::default(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(res.pareto_frontier, vec!["ok".to_string()]);
        assert_eq!(res.excluded_infeasible_ids.len(), 5);
        for c in res.candidates.iter().filter(|c| c.id != "ok") {
            assert!(!c.conforms && c.hard_violation_count >= 1);
            direct_infeasible += 1;
        }

        let mut srl_cands = Vec::new();
        for j in 0..5 {
            let idx = chunk_idx * 5 + j;
            srl_cands.push(RippleCandidateInput {
                id: format!("srl_bad_{idx}"),
                adds_rdf: Some(format!(
                    "@prefix ex: <https://example.org/w35c#> .\nex:A ex:triggerTag \"srl_{idx}\" ; ex:threat ex:S_{idx} .\n"
                )),
                ..Default::default()
            });
        }
        srl_cands.push(ok_cand.clone());
        let req_srl = RippleRequest {
            cursor: 8,
            candidates: srl_cands,
            ..Default::default()
        };
        let res_srl = execute_ripple(
            &resolver,
            &svc,
            Some(&epoch),
            "w35c",
            &req_srl,
            &LoQuotaPolicy::default(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(res_srl.pareto_frontier, vec!["ok".to_string()]);
        assert_eq!(res_srl.excluded_infeasible_ids.len(), 5);
        for c in res_srl.candidates.iter().filter(|c| c.id != "ok") {
            assert!(!c.conforms && c.hard_violation_count >= 1);
            post_srl_infeasible += 1;
        }
    }
    assert_eq!((direct_infeasible, post_srl_infeasible), (10, 10));

    // sh:Warning stays feasible; caller_scope_actor blocks visible & hidden violations with zero leak
    let scoped_req = RippleRequest {
        cursor: 8,
        caller_scope_actor: Some("https://example.org/w35c#Viewer".into()),
        candidates: vec![
            RippleCandidateInput {
                id: "warn_only".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:W ex:warnNote \"w2\" .\n".into()),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "bad_visible".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:PublicBox ex:slot \"pub2\" .\n".into()),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "bad_hidden".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:SecretVault ex:slot \"sec2\" .\n".into()),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "innocent".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:PublicMemo ex:assist ex:Ally1 .\n".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let scoped = execute_ripple(
        &resolver,
        &svc,
        Some(&epoch),
        "w35c",
        &scoped_req,
        &LoQuotaPolicy::default(),
        true,
        None,
    )
    .unwrap();
    assert!(
        scoped.base_conforms,
        "pre-existing private violation must not leak via base_conforms"
    );
    assert_eq!(
        scoped.pareto_frontier,
        vec!["warn_only".to_string(), "innocent".to_string()]
    );
    let warn_c = scoped
        .candidates
        .iter()
        .find(|c| c.id == "warn_only")
        .unwrap();
    assert!(warn_c.conforms && warn_c.hard_violation_count == 0);
    assert!(warn_c
        .shacl_violations
        .iter()
        .any(|v| v.severity.ends_with("#Warning")));
    let hidden_c = scoped
        .candidates
        .iter()
        .find(|c| c.id == "bad_hidden")
        .unwrap();
    assert!(!hidden_c.conforms && hidden_c.hard_violation_count == 1);
    assert_eq!(hidden_c.shacl_violations.len(), 1);
    assert_eq!(
        hidden_c.shacl_violations[0].shape_iri,
        LO_REDACTED_SHAPE_IRI
    );
    assert_eq!(
        hidden_c.shacl_violations[0].focus_node,
        JsonTerm::Iri {
            value: LO_REDACTED_IRI.into()
        }
    );
    assert_eq!(hidden_c.shacl_violations[0].path, None);
    assert_eq!(hidden_c.shacl_violations[0].severity, LO_SH_VIOLATION);
    let raw_json = serde_json::to_string(&scoped).unwrap();
    for secret in [
        "SecretVault",
        "sec1",
        "sec2",
        "PreBrokenSecret",
        "pre1",
        "cognition#visibility",
    ] {
        assert!(
            !raw_json.contains(secret),
            "scoped ripple leaked '{secret}': {raw_json}"
        );
    }
}

#[test]
fn t_final_04_all_eight_budget_combinations_and_truncation_split() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    let inc = (&*ds as *const MemoryDataset) as usize;
    let svc = LoAwakenService::new(ep_svc);
    let resolver = TestCanonicalResolver { ds: ds.clone() };
    insert_ttl_body(
        &ds,
        "ex:Viewer a ex:Actor ; rmeta:channel ex:Z . \
         ex:Z ex:threat ex:Final ; ex:assist ex:Goal ; ex:link ex:Mid1 ; ex:link ex:Mid2 . \
         ex:Mid1 ex:link ex:Goal . \
         ex:Mid2 ex:link ex:Goal .",
    );

    let mut baselines = None;
    for max_signals in [1usize, 64] {
        for max_dormant_nodes in [1usize, 64] {
            for max_bridges in [1usize, 64] {
                let mut req = RippleRequest {
                    cursor: 8,
                    focus: vec!["https://example.org/w35c#Z".into()],
                    target_anchors: vec!["https://example.org/w35c#Goal".into()],
                    perspectives: vec!["https://example.org/w35c#Viewer".into()],
                    candidates: vec![
                        RippleCandidateInput {
                            id: "c1".into(),
                            adds_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:A ex:threat ex:T1 ; ex:assist ex:A1 ; ex:link ex:B1 .\nex:B1 ex:link ex:Goal .\n".into()),
                            ..Default::default()
                        },
                        RippleCandidateInput {
                            id: "c2".into(),
                            deletes_rdf: Some("@prefix ex: <https://example.org/w35c#> .\nex:Z ex:threat ex:Final .\n".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };
                req.budget.max_signals = max_signals;
                req.budget.max_dormant_nodes = max_dormant_nodes;
                req.budget.max_bridges = max_bridges;

                let r = execute_ripple(
                    &resolver,
                    &svc,
                    Some(&epoch),
                    "w35c",
                    &req,
                    &LoQuotaPolicy::default(),
                    true,
                    None,
                )
                .unwrap();
                let aw = svc
                    .awaken_dataset(
                        &*ds,
                        inc,
                        "w35c",
                        &AwakenRequest {
                            focus: req.focus.clone(),
                            target_anchors: req.target_anchors.clone(),
                            perspectives: req.perspectives.clone(),
                            cursor: 8,
                            budget: req.budget.clone(),
                            ..Default::default()
                        },
                        true,
                        None,
                    )
                    .unwrap();

                assert!(!aw.truncations.srl_compute_capped);
                assert!(!aw.truncations.ppr_beam_pruned);
                assert_eq!(aw.truncations.signals_capped, max_signals == 1);
                assert_eq!(aw.truncations.dormant_nodes_capped, max_dormant_nodes == 1);
                assert_eq!(aw.truncations.ppr_bridges_capped, max_bridges == 1);
                assert_eq!(
                    aw.truncations.display_budget_truncated,
                    max_signals == 1 || max_dormant_nodes == 1 || max_bridges == 1
                );

                let c1 = r.candidates.iter().find(|c| c.id == "c1").unwrap();
                assert!(c1.dual_focus_bridge_count >= 2 && c1.dormant_node_count >= 2);
                let sig = (
                    r.base_signal_count,
                    r.base_convergence_count,
                    c1.added_signal_count,
                    c1.withdrawn_signal_count,
                    r.candidates
                        .iter()
                        .map(|c| {
                            (
                                c.id.clone(),
                                c.cluster_id.clone(),
                                c.facet_totals.clone(),
                                c.convergences.clone(),
                                c.dual_focus_bridge_count,
                                c.dormant_node_count,
                            )
                        })
                        .collect::<Vec<_>>(),
                    r.pareto_frontier.clone(),
                );
                if let Some(ref base) = baselines {
                    assert_eq!(
                        &sig, base,
                        "drift under budget=({max_signals},{max_dormant_nodes},{max_bridges})"
                    );
                } else {
                    baselines = Some(sig);
                }
            }
        }
    }
}

#[test]
fn t_final_06_minimize_maximize_target_band_and_invalid_band_400() {
    let ds = Arc::new(MemoryDataset::new(1));
    let ep_svc = Arc::new(SchemaEpochService::new());
    let epoch = ep_svc
        .publish_epoch(
            &*ds,
            1,
            "w35c",
            W35C_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    let svc = LoAwakenService::new(ep_svc);
    let resolver = TestCanonicalResolver { ds: ds.clone() };
    insert_ttl_body(&ds, "ex:A ex:slot \"one\" .");

    let sig_dim = "https://example.org/w35c#signalDim".to_string();
    let cands = vec![
        RippleCandidateInput {
            id: "cand_mitigate".into(),
            adds_rdf: Some(
                "@prefix ex: <https://example.org/w35c#> .\nex:P ex:memo ex:M .\n".into(),
            ),
            ..Default::default()
        },
        RippleCandidateInput {
            id: "cand_mid_band".into(),
            adds_rdf: Some(
                "@prefix ex: <https://example.org/w35c#> .\nex:P ex:threat ex:T1 .\n".into(),
            ),
            ..Default::default()
        },
        RippleCandidateInput {
            id: "cand_escalate".into(),
            adds_rdf: Some(
                "@prefix ex: <https://example.org/w35c#> .\nex:P ex:threat ex:T1 , ex:T2 .\n"
                    .into(),
            ),
            ..Default::default()
        },
        RippleCandidateInput {
            id: "cand_infeasible".into(),
            adds_rdf: Some(
                "@prefix ex: <https://example.org/w35c#> .\nex:A ex:slot \"bad\" .\n".into(),
            ),
            ..Default::default()
        },
    ];

    let run_pref = |preferences: Option<ParetoPreferenceSpec>| {
        execute_ripple(
            &resolver,
            &svc,
            Some(&epoch),
            "w35c",
            &RippleRequest {
                cursor: 8,
                preferences,
                candidates: cands.clone(),
                ..Default::default()
            },
            &LoQuotaPolicy::default(),
            true,
            None,
        )
    };

    let unranked = run_pref(None).unwrap();
    assert_eq!(unranked.pareto_mode, ParetoEvaluationMode::UnrankedFeasible);
    assert_eq!(
        unranked.excluded_infeasible_ids,
        vec!["cand_infeasible".to_string()]
    );
    assert_eq!(
        unranked.pareto_frontier,
        vec!["cand_mitigate", "cand_mid_band", "cand_escalate"]
    );

    let min_pref = ParetoPreferenceSpec {
        dimensions: [(sig_dim.clone(), ParetoObjective::Minimize)].into(),
        ..Default::default()
    };
    let r_min = run_pref(Some(min_pref)).unwrap();
    assert_eq!(r_min.pareto_mode, ParetoEvaluationMode::PreferenceGuided);
    assert_eq!(r_min.pareto_frontier, vec!["cand_mitigate".to_string()]);

    let max_pref = ParetoPreferenceSpec {
        dimensions: [(sig_dim.clone(), ParetoObjective::Maximize)].into(),
        ..Default::default()
    };
    assert_eq!(
        run_pref(Some(max_pref)).unwrap().pareto_frontier,
        vec!["cand_escalate".to_string()]
    );

    let band_pref = ParetoPreferenceSpec {
        dimensions: [(
            sig_dim.clone(),
            ParetoObjective::TargetBand {
                min: 0.4,
                max: 0.9,
                basis: ParetoMetricBasis::Total,
            },
        )]
        .into(),
        ..Default::default()
    };
    assert_eq!(
        run_pref(Some(band_pref)).unwrap().pareto_frontier,
        vec!["cand_mid_band".to_string()]
    );

    let bad_band = ParetoPreferenceSpec {
        dimensions: [(
            sig_dim,
            ParetoObjective::TargetBand {
                min: 2.0,
                max: 1.0,
                basis: ParetoMetricBasis::Total,
            },
        )]
        .into(),
        ..Default::default()
    };
    match run_pref(Some(bad_band)).unwrap_err() {
        LoError::BadRequest { pointer, .. } => {
            assert!(pointer.starts_with("/preferences/dimensions/"))
        }
        other => panic!("expected BadRequest(400), got {other:?}"),
    }
}
