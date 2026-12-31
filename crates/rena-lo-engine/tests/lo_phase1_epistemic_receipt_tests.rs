use rena_lo_engine::{
    execute_ripple, AwakenBudget, AwakenRequest, CanonicalSnapshotView, DefaultOpenCollapseOp,
    LoAwakenService, RippleRequest, SchemaEpochService, SchemaLoadOptions,
};
use rena_lo_ops::serialize_open_slot_record;
use rena_lo_spi::{
    AblateParam, AuthorityMode, JsonTerm, LoQuotaPolicy, LoRef, LoResult, LoSnapshotView,
    OpenLifecycleStatus, OpenSlotRecord, RefResolverReadPort, RippleCandidateInput,
    LO_REDACTED_SHAPE_IRI,
};
use rena_lo_verify::{
    AndOrDerivationEdge, AssumptionAtom, BudgetTrigger, EpistemicVerdictStatus, FactoredEvalBudget,
    FactoredHypothesisQuery, QualificationLevel,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::Quad;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

struct TestCanonicalResolver<D: Dataset> {
    ds: Arc<D>,
}

impl<D: Dataset + Send + Sync + 'static> RefResolverReadPort for TestCanonicalResolver<D> {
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

fn insert_ttl(ds: &MemoryDataset, ttl: &str) {
    let mut tx = ds.begin_write().expect("begin write");
    for q in TurtleStarParser.parse(ttl.as_bytes()) {
        tx.insert(&q.expect("parse turtle*")).expect("insert quad");
    }
    tx.commit().expect("commit");
}

const BASE_SCHEMA_TTL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/p1#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:inRoom rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Actor .
ex:inOrg rdfs:subPropertyOf rmeta:membership ; rdfs:domain ex:Actor .
ex:Org rmeta:maxFanout "4"^^xsd:nonNegativeInteger .
ex:slot a owl:FunctionalProperty .

ex:sigDim rdfs:subPropertyOf rmeta:signal .
ex:AlertSig rdfs:subPropertyOf ex:sigDim ; rmeta:salience "0.80"^^xsd:decimal .
ex:ExposureSig rdfs:subPropertyOf ex:sigDim ; rmeta:salience "0.90"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/p1#>\nPREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n" .

ex:AlertRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?a ex:AlertSig ?b } WHERE { ?a ex:linked ?b }" .

ex:ExposureNotRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?a ex:ExposureSig ?b } WHERE { ?a ex:inOrg ?o . ?b ex:inOrg ?o . NOT { ?b rmeta:holder ?x } }" .

ex:UniqueSlotShape a sh:NodeShape ;
    sh:targetClass ex:Entity ;
    rmeta:validFrom 5 ;
    sh:property ex:UniqueSlotPropShape .

ex:UniqueSlotPropShape a sh:PropertyShape ;
    sh:path ex:slot ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom 5 .
"#;

fn build_binary_factored_query(pairs: usize) -> FactoredHypothesisQuery {
    let mut assumptions = Vec::with_capacity(pairs * 2);
    let mut edges = Vec::with_capacity(pairs * 2 + 1);
    let mut conjuncts = Vec::with_capacity(pairs);
    for i in 0..pairs {
        let a = format!("a_{i:02}");
        let b = format!("b_{i:02}");
        let p = format!("P_{i:02}");
        assumptions.push(AssumptionAtom {
            id: a.clone(),
            source: "obs_pair".into(),
            mechanism_id: Some("mech_req".into()),
            created_at_cursor: 10,
        });
        assumptions.push(AssumptionAtom {
            id: b.clone(),
            source: "obs_pair".into(),
            mechanism_id: Some("mech_req".into()),
            created_at_cursor: 10,
        });
        edges.push(AndOrDerivationEdge {
            edge_id: format!("e_{i:02}_a"),
            target_prop: p.clone(),
            mechanism_id: Some("mech_req".into()),
            required_props: Vec::new(),
            required_assumptions: BTreeSet::from([a]),
            negated_props: Vec::new(),
            negation_closed: true,
        });
        edges.push(AndOrDerivationEdge {
            edge_id: format!("e_{i:02}_b"),
            target_prop: p.clone(),
            mechanism_id: Some("mech_req".into()),
            required_props: Vec::new(),
            required_assumptions: BTreeSet::from([b]),
            negated_props: Vec::new(),
            negation_closed: true,
        });
        conjuncts.push(p);
    }
    edges.push(AndOrDerivationEdge {
        edge_id: "e_q".into(),
        target_prop: "Q_target".into(),
        mechanism_id: Some("mech_req".into()),
        required_props: conjuncts,
        required_assumptions: BTreeSet::new(),
        negated_props: Vec::new(),
        negation_closed: true,
    });
    FactoredHypothesisQuery {
        proposition_id: "Q_target".into(),
        mechanisms: Vec::new(),
        assumptions,
        derivation_edges: edges,
        nogoods: Vec::new(),
        budget: FactoredEvalBudget::default(),
    }
}

#[test]
fn receipt_certified_unknown_and_refuted_states_on_awaken() {
    let ep_svc = Arc::new(SchemaEpochService::new());
    let svc = LoAwakenService::new(ep_svc.clone());
    let ds_empty = MemoryDataset::new(1);

    // 1. 无活跃纪元 -> UnknownUnobserved(active_schema_epoch)
    let unk = svc
        .awaken_dataset(
            &ds_empty,
            1,
            "no_ep",
            &AwakenRequest {
                cursor: 6,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert_eq!(
        unk.epistemic_receipt.verdict,
        EpistemicVerdictStatus::UnknownUnobserved {
            missing_premises: vec!["active_schema_epoch".into()],
        }
    );
    assert!(!unk.epistemic_receipt.universal_assertion);
    assert_eq!(
        unk.epistemic_receipt.qualification_level,
        QualificationLevel::L1OpenHypothesis
    );

    // 2. 活跃纪元、0硬违例、0截断、全知、0开放槽 -> CertifiedInK
    let ds_ok = MemoryDataset::new(1);
    ep_svc
        .publish_epoch(
            &ds_ok,
            2,
            "ok_ep",
            BASE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl(
        &ds_ok,
        r#"
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/p1#> .
ex:Item1 a ex:Entity ; ex:slot "alpha" ; ex:linked ex:Item2 .
[ rdf:reifies <<( ex:Item1 a ex:Entity )>> ; rmeta:cursor 5 ] .
[ rdf:reifies <<( ex:Item1 ex:slot "alpha" )>> ; rmeta:cursor 5 ] .
[ rdf:reifies <<( ex:Item1 ex:linked ex:Item2 )>> ; rmeta:cursor 5 ] .
"#,
    );
    let cert = svc
        .awaken_dataset(
            &ds_ok,
            2,
            "ok_ep",
            &AwakenRequest {
                focus: vec!["https://example.org/p1#Item1".into()],
                cursor: 6,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert_eq!(
        cert.epistemic_receipt.verdict,
        EpistemicVerdictStatus::CertifiedInK
    );
    assert!(cert.epistemic_receipt.universal_assertion);
    assert_eq!(
        cert.epistemic_receipt.qualification_level,
        QualificationLevel::L3KScopedCertified
    );
    assert_eq!(cert.epistemic_receipt.factored_unless_count, 0);
    assert!(cert.epistemic_receipt.covered_scope.closure_complete);

    // 3. 全知硬违例 -> RefutedOrInconsistent(REFUTED_IN_K, universal_assertion=true)
    insert_ttl(
        &ds_ok,
        r#"
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/p1#> .
ex:Item1 ex:slot "beta" .
[ rdf:reifies <<( ex:Item1 ex:slot "beta" )>> ; rmeta:cursor 6 ] .
"#,
    );
    let refuted = svc
        .awaken_dataset(
            &ds_ok,
            2,
            "ok_ep",
            &AwakenRequest {
                focus: vec!["https://example.org/p1#Item1".into()],
                cursor: 6,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    match &refuted.epistemic_receipt.verdict {
        EpistemicVerdictStatus::RefutedOrInconsistent {
            reason_code,
            details,
        } => {
            assert_eq!(reason_code, "REFUTED_IN_K");
            assert!(details.contains(&"https://example.org/p1#UniqueSlotPropShape".to_string()));
        }
        other => panic!("expected REFUTED_IN_K, got {other:?}"),
    }
    assert!(refuted.epistemic_receipt.universal_assertion);
}

#[test]
fn receipt_conditionally_supported_covers_all_unless_sources() {
    let ep_svc = Arc::new(SchemaEpochService::new());
    let hook = Arc::new(DefaultOpenCollapseOp::new(ep_svc.clone()));
    let svc = LoAwakenService::new(ep_svc.clone()).with_open_collapse_hook(hook);
    let ds = MemoryDataset::new(1);
    let epoch = ep_svc
        .publish_epoch(
            &ds,
            1,
            "cond",
            BASE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();

    // 构建超 maxFanout(4) 的大组织 + Unscoped Mode U 裸历史冲突 + Open 槽
    let mut ttl = String::from(
        "@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         @prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n\
         @prefix ex:    <https://example.org/p1#> .\n\
         ex:BigOrg a ex:Org .\n\
         ex:LegacyNaked a ex:Entity ; ex:slot \"v1\" , \"v2\" .\n",
    );
    for i in 0..8 {
        ttl.push_str(&format!(
            "ex:M{i} a ex:Actor ; ex:inOrg ex:BigOrg .\n\
             [ rdf:reifies <<( ex:M{i} a ex:Actor )>> ; rmeta:cursor 6 ] .\n\
             [ rdf:reifies <<( ex:M{i} ex:inOrg ex:BigOrg )>> ; rmeta:cursor 6 ] .\n"
        ));
    }
    insert_ttl(&ds, &ttl);

    // (a) Fanout 超限暂停 NOT 规则 -> ConditionallySupported(not_rules_suspended + exposure_fanout_capped)
    let fanout_resp = svc
        .awaken_dataset(
            &ds,
            1,
            "cond",
            &AwakenRequest {
                focus: vec!["https://example.org/p1#M0".into()],
                perspectives: vec!["https://example.org/p1#M0".into()],
                cursor: 6,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    let collect_ids = |verdict: &EpistemicVerdictStatus| -> Vec<String> {
        match verdict {
            EpistemicVerdictStatus::ConditionallySupported {
                unless_conditions, ..
            } => unless_conditions
                .iter()
                .map(|u| u.condition_id.clone())
                .collect(),
            other => panic!("expected ConditionallySupported, got {other:?}"),
        }
    };
    let ids = collect_ids(&fanout_resp.epistemic_receipt.verdict);
    assert!(
        ids.contains(&"unless:not_rules_suspended_fanout_cap".to_string()),
        "{ids:?}"
    );
    assert!(
        ids.contains(&"unless:exposure_fanout_capped".to_string()),
        "{ids:?}"
    );

    // (b) 干净数据集测单独 each-factor: scoped_actor / ablation / unscoped_naked / open_slots / factored_env
    let ds2 = MemoryDataset::new(1);
    let ep2 = ep_svc
        .publish_epoch_with_options(
            &ds2,
            2,
            "mode_u_cond",
            BASE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Upstream),
                canonical_graphs: None,
                require_precondition: false,
            },
        )
        .unwrap();
    insert_ttl(
        &ds2,
        r#"
@prefix ex: <https://example.org/p1#> .
ex:Bob a ex:Actor ; ex:inRoom ex:Hall .
ex:OldNaked a ex:Entity ; ex:slot "k1" , "k2" .
"#,
    );
    let snap2 = CanonicalSnapshotView::capture(&ds2, "mode_u_cond", 2, 6, None, None).unwrap();

    // Unscoped naked triples skipped (no hard violation!)
    let naked_resp = svc
        .awaken_snapshot(
            &snap2,
            Some(&ep2),
            &AwakenRequest {
                cursor: 6,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(naked_resp.truncations.unscoped_naked_triples_skipped >= 1);
    assert!(collect_ids(&naked_resp.epistemic_receipt.verdict)
        .contains(&"unless:unscoped_naked_triples_skipped".to_string()));

    // Scoped actor + ablation active
    let scoped_ablate = svc
        .awaken_snapshot(
            &snap2,
            Some(&ep2),
            &AwakenRequest {
                cursor: 6,
                caller_scope_actor: Some("https://example.org/p1#Bob".into()),
                ablate: Some(AblateParam::Bool(true)),
                ..Default::default()
            },
            false,
            None,
        )
        .unwrap();
    let sa_ids = collect_ids(&scoped_ablate.epistemic_receipt.verdict);
    assert!(
        sa_ids.contains(&"unless:actor_scoped_partial_observation".to_string()),
        "{sa_ids:?}"
    );
    assert!(
        sa_ids.contains(&"unless:ablation_active".to_string()),
        "{sa_ids:?}"
    );

    // Unresolved open slot + factored_hypotheses (2 minimal envs)
    let slot = OpenSlotRecord {
        slot_iri: "https://example.org/p1#OpenSlot1".into(),
        about: JsonTerm::Iri {
            value: "https://example.org/p1#Blade".into(),
        },
        on_property: "https://example.org/p1#slot".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "https://example.org/p1#C1".into(),
            },
            JsonTerm::Iri {
                value: "https://example.org/p1#C2".into(),
            },
        ],
        keep_open: 2,
        collapse_guard: None,
        entangled_with: vec![],
        created_cursor: 1,
        collapsed_cursor: None,
        archived_cursor: None,
        collapsed_value: None,
        status: OpenLifecycleStatus::Active,
    };
    let mut tx = ds2.begin_write().unwrap();
    for q in serialize_open_slot_record(&slot) {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    let factored_2env = build_binary_factored_query(1);
    let snap2_b = CanonicalSnapshotView::capture(&ds2, "mode_u_cond", 2, 6, None, None).unwrap();
    let open_fac = svc
        .awaken_snapshot(
            &snap2_b,
            Some(&ep2),
            &AwakenRequest {
                cursor: 6,
                factored_hypotheses: Some(factored_2env),
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    let of_ids = collect_ids(&open_fac.epistemic_receipt.verdict);
    assert!(
        of_ids.contains(&"unless:factored_env:0".to_string()),
        "{of_ids:?}"
    );
    assert!(
        of_ids.contains(&"unless:factored_env:1".to_string()),
        "{of_ids:?}"
    );
    assert!(
        of_ids.contains(&"unless:unresolved_open_slots".to_string()),
        "{of_ids:?}"
    );
    assert_eq!(
        open_fac.epistemic_receipt.factored_unless_count,
        of_ids.len()
    );
    assert!(epoch.snapshot.epoch >= 1);
}

#[test]
fn online_awaken_and_ripple_pre_product_fuse_7_and_20_pairs() {
    let ep_svc = Arc::new(SchemaEpochService::new());
    let svc = LoAwakenService::new(ep_svc.clone());
    let ds = MemoryDataset::new(1);
    let epoch = ep_svc
        .publish_epoch(
            &ds,
            1,
            "fuse",
            BASE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl(
        &ds,
        "@prefix ex: <https://example.org/p1#> .\nex:A a ex:Actor .\n",
    );

    let started7 = Instant::now();
    let res7 = svc
        .awaken_dataset(
            &ds,
            1,
            "fuse",
            &AwakenRequest {
                cursor: 6,
                factored_hypotheses: Some(build_binary_factored_query(7)),
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(started7.elapsed().as_millis() < 500);
    assert!(matches!(
        res7.epistemic_receipt.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxMinEnvsPerProp,
            ..
        }
    ));
    assert!(!res7.epistemic_receipt.universal_assertion);

    let res20 = svc
        .awaken_dataset(
            &ds,
            1,
            "fuse",
            &AwakenRequest {
                cursor: 6,
                factored_hypotheses: Some(build_binary_factored_query(20)),
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(matches!(
        res20.epistemic_receipt.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxExplicitAssumptions,
            ..
        }
    ));

    let resolver = TestCanonicalResolver { ds: Arc::new(ds) };
    let rip7 = execute_ripple(
        &resolver,
        &svc,
        Some(&epoch),
        "fuse",
        &RippleRequest {
            cursor: 6,
            factored_hypotheses: Some(build_binary_factored_query(7)),
            candidates: vec![RippleCandidateInput {
                id: "c1".into(),
                adds_rdf: Some(
                    "@prefix ex: <https://example.org/p1#> .\nex:B ex:linked ex:C .\n".into(),
                ),
                ..Default::default()
            }],
            ..Default::default()
        },
        &LoQuotaPolicy::default(),
        true,
        None,
    )
    .unwrap();
    assert!(matches!(
        rip7.base_epistemic_receipt.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxMinEnvsPerProp,
            ..
        }
    ));
    assert!(matches!(
        rip7.candidates[0].epistemic_receipt.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxMinEnvsPerProp,
            ..
        }
    ));
}

#[test]
fn receipt_respects_t_final_04_budget_invariance_and_t_final_05_scoped_redaction() {
    let ep_svc = Arc::new(SchemaEpochService::new());
    let hook = Arc::new(DefaultOpenCollapseOp::new(ep_svc.clone()));
    let svc = LoAwakenService::new(ep_svc.clone()).with_open_collapse_hook(hook);

    // 1. T-FINAL-04: budget.max_* 切换下 awaken & ripple epistemic_receipt 严格一致
    let ds = MemoryDataset::new(1);
    let epoch = ep_svc
        .publish_epoch(
            &ds,
            1,
            "b4",
            BASE_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();
    insert_ttl(
        &ds,
        r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex: <https://example.org/p1#> .
ex:P1 a ex:Actor ; ex:linked ex:N1 , ex:N2 , ex:N3 .
[ rdf:reifies <<( ex:P1 a ex:Actor )>> ; rmeta:cursor 2 ] .
[ rdf:reifies <<( ex:P1 ex:linked ex:N1 )>> ; rmeta:cursor 2 ] .
[ rdf:reifies <<( ex:P1 ex:linked ex:N2 )>> ; rmeta:cursor 2 ] .
[ rdf:reifies <<( ex:P1 ex:linked ex:N3 )>> ; rmeta:cursor 2 ] .
"#,
    );
    let r1 = svc
        .awaken_dataset(
            &ds,
            1,
            "b4",
            &AwakenRequest {
                focus: vec!["https://example.org/p1#P1".into()],
                cursor: 6,
                budget: AwakenBudget {
                    max_signals: 1,
                    max_dormant_nodes: 1,
                    max_bridges: 1,
                },
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    let r64 = svc
        .awaken_dataset(
            &ds,
            1,
            "b4",
            &AwakenRequest {
                focus: vec!["https://example.org/p1#P1".into()],
                cursor: 6,
                budget: AwakenBudget {
                    max_signals: 64,
                    max_dormant_nodes: 64,
                    max_bridges: 64,
                },
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(r1.truncations.display_budget_truncated);
    assert!(!r64.truncations.display_budget_truncated);
    assert_eq!(r1.epistemic_receipt, r64.epistemic_receipt);

    let resolver_b4 = TestCanonicalResolver { ds: Arc::new(ds) };
    let rip_cands = vec![
        RippleCandidateInput {
            id: "c_a".into(),
            adds_rdf: Some("@prefix ex: <https://example.org/p1#> .\nex:P2 ex:linked ex:Q1 .\n".into()),
            ..Default::default()
        },
        RippleCandidateInput {
            id: "c_b".into(),
            adds_rdf: Some("@prefix ex: <https://example.org/p1#> .\nex:Item1 a ex:Entity ; ex:slot \"s1\" , \"s2\" .\n".into()),
            ..Default::default()
        },
    ];
    let run_rip_b4 = |max_cap: usize| {
        execute_ripple(
            &resolver_b4,
            &svc,
            Some(&epoch),
            "b4",
            &RippleRequest {
                focus: vec!["https://example.org/p1#P1".into()],
                cursor: 6,
                budget: AwakenBudget {
                    max_signals: max_cap,
                    max_dormant_nodes: max_cap,
                    max_bridges: max_cap,
                },
                candidates: rip_cands.clone(),
                ..Default::default()
            },
            &LoQuotaPolicy::default(),
            true,
            None,
        )
        .unwrap()
    };
    let rb1 = run_rip_b4(1);
    let rb64 = run_rip_b4(64);
    assert_eq!(rb1.base_epistemic_receipt, rb64.base_epistemic_receipt);
    assert_eq!(
        rb1.candidates[0].epistemic_receipt,
        rb64.candidates[0].epistemic_receipt
    );
    assert_eq!(
        rb1.candidates[1].epistemic_receipt,
        rb64.candidates[1].epistemic_receipt
    );

    // 2. T-FINAL-05: 受限角色隐藏世界变化零泄露 + 风洞新增隐藏 hard violation 仅返脱敏 shape IRI
    let hidden_schema = format!(
        "{BASE_SCHEMA_TTL}\n\
         ex:SecretShape a sh:NodeShape ; sh:targetNode ex:SecretVault ; rmeta:validFrom 1 ; \
         sh:property [ sh:path ex:secretKey ; sh:maxCount 1 ; sh:severity sh:Violation ; rmeta:validFrom 1 ] .\n"
    );
    let run_scoped_world = |secret_tag: &str, inc: usize| {
        let d = MemoryDataset::new(1);
        let ep = ep_svc
            .publish_epoch(
                &d,
                inc,
                "s5",
                hidden_schema.as_bytes(),
                RdfFormat::Turtle,
                false,
                None,
            )
            .unwrap();
        insert_ttl(
            &d,
            &format!(
                "@prefix cog: <https://rena.xingdongweitu.com/ns/cognition#> .\n\
                 @prefix ex: <https://example.org/p1#> .\n\
                 ex:Viewer a ex:Actor ; ex:inRoom ex:Hall .\n\
                 ex:SecretVault cog:visibility \"private\" ; ex:secretKey \"base_{secret_tag}\" .\n"
            ),
        );
        let aw = svc
            .awaken_dataset(
                &d,
                inc,
                "s5",
                &AwakenRequest {
                    focus: vec!["https://example.org/p1#Viewer".into()],
                    cursor: 6,
                    caller_scope_actor: Some("https://example.org/p1#Viewer".into()),
                    ..Default::default()
                },
                false,
                None,
            )
            .unwrap();
        (d, ep, serde_json::to_vec(&aw).unwrap())
    };
    let (d_a, ep_a, bytes_a) = run_scoped_world("AAA", 2);
    let (_, _, bytes_b) = run_scoped_world("BBB", 3);
    assert_eq!(
        bytes_a, bytes_b,
        "T-FINAL-05 violated: scoped receipt leaked hidden state"
    );

    let resolver = TestCanonicalResolver { ds: Arc::new(d_a) };
    let rip = execute_ripple(
        &resolver,
        &svc,
        Some(&ep_a),
        "s5",
        &RippleRequest {
            cursor: 6,
            caller_scope_actor: Some("https://example.org/p1#Viewer".into()),
            candidates: vec![RippleCandidateInput {
                id: "bad_hidden".into(),
                adds_rdf: Some("@prefix ex: <https://example.org/p1#> .\nex:SecretVault ex:secretKey \"k2\" .\n".into()),
                ..Default::default()
            }],
            ..Default::default()
        },
        &LoQuotaPolicy::default(),
        false,
        None,
    )
    .unwrap();
    let c_rec = &rip.candidates[0].epistemic_receipt;
    assert_eq!(
        c_rec.verdict,
        EpistemicVerdictStatus::RefutedOrInconsistent {
            reason_code: "SHACL_HARD_VIOLATION".into(),
            details: vec![LO_REDACTED_SHAPE_IRI.into()],
        }
    );
    assert!(!c_rec.universal_assertion);
    let rip_txt = serde_json::to_string(&rip).unwrap();
    assert!(
        !rip_txt.contains("SecretShape"),
        "leaked hidden shape: {rip_txt}"
    );
    assert!(
        !rip_txt.contains("SecretVault"),
        "leaked hidden node: {rip_txt}"
    );
    assert!(epoch.snapshot.epoch >= 1);
}
