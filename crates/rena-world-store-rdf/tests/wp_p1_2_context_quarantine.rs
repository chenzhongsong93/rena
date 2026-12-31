use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Dataset, Graph, MemoryDataset};
use rena_world_spi::{
    compute_reader_view_digest, ActorId, ActorView, BranchReplayLog, ClockSpec, CognitionDelta,
    CommittedEvent, ConditionExpr, DimensionsSpec, EpistemicEngine, FactValue, MechanismBundle,
    PerspectiveSpec, ReaderView, SpiError, SpiResult, StepReceiptMeta, Truth4, WorldDelta,
    WorldStore, WorldView, COG_VISIBILITY, MAX_READER_REVEALED_EVENTS, MAX_WORLD_CONTEXT_NODES,
    REDACTED_MARKER,
};
use rena_world_store_rdf::{RdfWorldStore, WorldContextRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

struct TestPrivateEpistemic;

impl EpistemicEngine for TestPrivateEpistemic {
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
            if q.p.0 == COG_VISIBILITY {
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

fn minimal_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p1-2".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..Default::default()
    }
}

fn init_secret_world(secret_node: &str, secret_val: &str) -> RdfWorldStore<MemoryDataset> {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    let ttl = format!(
        "@prefix ex: <urn:test:ctx:> .\n\
         @prefix cog: <urn:rena:cognition:> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         ex:alice rdf:type ex:Actor ; ex:knows ex:lobby_clue ; ex:tag \"public_name\" .\n\
         ex:lobby_clue ex:linksTo ex:courtyard .\n\
         ex:{secret_node} cog:visibility \"private\" ; ex:secretCode \"{secret_val}\" ; ex:connects ex:alice .\n"
    );
    store
        .init_branch_from_turtle("w", "main", ttl.as_bytes(), Some(minimal_bundle()))
        .unwrap();
    store
}

#[test]
fn world_context_non_interference_truncation_and_reader_gate() {
    let ep = TestPrivateEpistemic;
    let store_a = init_secret_world("vault_alpha", "code_111");
    let store_b = init_secret_world("vault_omega", "code_999");

    // 1. Reader online query succeeds in P2 without leaking private nodes & enforces MAX_READER_REVEALED_EVENTS.
    let reader_ok = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Reader {
                    reveal_cursor: 1,
                    revealed_events: BTreeSet::new(),
                },
                seeds: vec![
                    "urn:test:ctx:alice".into(),
                    "urn:test:ctx:vault_alpha".into(),
                ],
                damping: None,
                max_nodes: None,
                predicates: None,
                ..WorldContextRequest::default()
            },
            Some(&ep),
            None,
        )
        .unwrap();
    assert!(reader_ok.head.starts_with("v2-view:"));
    assert!(!reader_ok.nodes.iter().any(|n| n.id.contains("vault_alpha")));

    let oversized_events: BTreeSet<String> = (0..=MAX_READER_REVEALED_EVENTS)
        .map(|i| format!("ev_{i}"))
        .collect();
    let reader_err = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Reader {
                    reveal_cursor: 1,
                    revealed_events: oversized_events,
                },
                seeds: vec!["urn:test:ctx:alice".into()],
                damping: None,
                max_nodes: None,
                predicates: None,
                ..WorldContextRequest::default()
            },
            Some(&ep),
            None,
        )
        .unwrap_err();
    assert_eq!(
        reader_err.diagnostics[0].rule_id,
        "DEC-009.READER_EVENTS_LIMIT_EXCEEDED"
    );

    // 2. max_nodes <= 0 rejected.
    let bad_limit = store_a
        .world_context(
            "w",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Omniscient,
                seeds: vec!["urn:test:ctx:alice".into()],
                damping: None,
                max_nodes: Some(0),
                predicates: None,
                ..WorldContextRequest::default()
            },
            Some(&ep),
            None,
        )
        .unwrap_err();
    assert_eq!(bad_limit.diagnostics[0].code, "INVALID_MAX_NODES");

    // 3. Actor non-interference: two worlds differing in hidden nodes/edges yield identical context.
    let req_actor = WorldContextRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:ctx:alice".into(),
        },
        seeds: vec![
            "urn:test:ctx:alice".into(),
            "urn:test:ctx:vault_alpha".into(),
        ],
        damping: Some(0.5),
        max_nodes: Some(50),
        predicates: None,
        ..WorldContextRequest::default()
    };
    let res_a = store_a
        .world_context("w", "main", &req_actor, Some(&ep), None)
        .unwrap();
    let req_actor_b = WorldContextRequest {
        seeds: vec![
            "urn:test:ctx:alice".into(),
            "urn:test:ctx:vault_omega".into(),
        ],
        ..req_actor
    };
    let res_b = store_b
        .world_context("w", "main", &req_actor_b, Some(&ep), None)
        .unwrap();

    assert_eq!(
        serde_json::to_vec(&res_a.nodes).unwrap(),
        serde_json::to_vec(&res_b.nodes).unwrap()
    );
    assert!(res_a.nodes.iter().all(|n| n.node_kind != "literal"));
    assert!(!res_a.nodes.iter().any(|n| n.id.contains("vault_")));

    // 4. Omniscient includes hidden entities and enforces <= 200 truncation cap.
    let ds_big = Arc::new(MemoryDataset::new(1));
    let store_big = RdfWorldStore::new(ds_big);
    let mut big_ttl = String::from("@prefix ex: <urn:test:big:> .\nex:root ex:edge ex:hub0 .\n");
    for h in 0..10 {
        big_ttl.push_str(&format!("ex:root ex:edge ex:hub{h} .\n"));
    }
    for i in 0..240 {
        big_ttl.push_str(&format!("ex:hub{} ex:edge ex:n{i} .\n", i % 10));
    }
    store_big
        .init_branch_from_turtle("big", "main", big_ttl.as_bytes(), Some(minimal_bundle()))
        .unwrap();
    let big_res = store_big
        .world_context(
            "big",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Omniscient,
                seeds: vec!["urn:test:big:root".into()],
                damping: None,
                max_nodes: Some(500),
                predicates: None,
                ..WorldContextRequest::default()
            },
            None,
            None,
        )
        .unwrap();
    assert_eq!(big_res.nodes.len(), MAX_WORLD_CONTEXT_NODES);
    assert!(big_res.truncated);
    assert!(big_res.total_candidates > MAX_WORLD_CONTEXT_NODES);
}

#[test]
fn alias_index_and_partial_admit_quarantine_zero_rdf_star() {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds.clone());
    store
        .init_branch_from_turtle(
            "qworld",
            "main",
            b"@prefix ex: <urn:test:q:> .\nex:seed ex:label \"init\" .\n",
            Some(minimal_bundle()),
        )
        .unwrap();

    let shacl_ttl = br#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:test:q:> .
ex:AgentShape a sh:NodeShape ;
  sh:targetClass ex:Agent ;
  sh:property [
    sh:path ex:age ;
    sh:datatype xsd:integer ;
    sh:minCount 1
  ] .
"#;
    store.set_schema_turtle("qworld", shacl_ttl).unwrap();

    // Alias index registration, resolution & fork inheritance.
    store
        .register_entity_aliases(
            "qworld",
            "main",
            &[("Agent Zero".into(), "urn:test:q:alice".into())],
        )
        .unwrap();
    let (resolved, _) = store
        .resolve_entity_alias("qworld", "main", "agent zero")
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("urn:test:q:alice"));
    store
        .fork_branch(&"qworld".into(), &"main".into(), &"whatif".into())
        .unwrap();
    let (fork_resolved, _) = store
        .resolve_entity_alias("qworld", "whatif", "Agent Zero")
        .unwrap();
    assert_eq!(fork_resolved.as_deref(), Some("urn:test:q:alice"));

    // Partial Admit: valid trunk + SHACL-violating entity + non-finite double literal.
    let candidate_ttl = r#"
@prefix ex: <urn:test:q:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:good_agent rdf:type ex:Agent ; ex:age "30"^^xsd:integer .
ex:bad_agent rdf:type ex:Agent ; ex:age "not-an-int" .
ex:nan_node ex:score "NaN"^^xsd:double .
"#;
    let res = store
        .partial_admit_turtle(
            "qworld",
            "main",
            None,
            candidate_ttl,
            "op-partial-1",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(res.committed_count, 2);
    assert_eq!(res.quarantined_count, 3);
    assert!(!res.diagnostics.is_empty());

    let snap = store.snapshot(&"qworld".into(), &"main".into()).unwrap();
    let state_has_good = snap
        .state_quads()
        .iter()
        .any(|q| q.s == Term::NamedNode(NamedNode::new("urn:test:q:good_agent")));
    let state_has_bad = snap.state_quads().iter().any(|q| {
        q.s == Term::NamedNode(NamedNode::new("urn:test:q:bad_agent"))
            || q.s == Term::NamedNode(NamedNode::new("urn:test:q:nan_node"))
    });
    assert!(state_has_good);
    assert!(!state_has_bad);

    let q_entries = store.read_quarantine("qworld", "main").unwrap();
    assert_eq!(q_entries.len(), 3);

    // DEC-012 PhysicalV1 red line across all `urn:rena:world:*` graphs: ZERO Term::Triple;
    // `urn:rena:sys:audit` holds DEC-014 CommitChassis RDF 1.2 quoted-triple audit records.
    let g = ds.default_graph().unwrap();
    let named: Vec<_> = g.named_graphs().collect();
    assert!(
        named.iter().any(|ng| ng.0 == "urn:rena:sys:audit"),
        "expected CommitChassis audit graph urn:rena:sys:audit to be populated on commit"
    );
    for ng in named {
        if ng.0 == "urn:rena:sys:audit" {
            continue;
        }
        for q in g.quads_in_graph(&ng, None, None, None) {
            assert!(!matches!(q.s, Term::Triple(_)));
            assert!(!matches!(q.o, Term::Triple(_)));
        }
    }
}

#[test]
fn partial_admit_reconciles_cognition_forks_quarantine_multi_shacl_and_monotonic_time() {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    store
        .init_branch_from_turtle(
            "healw",
            "main",
            b"@prefix ex: <urn:test:heal:> .\n@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\nex:seed ex:label \"init\" .\n",
            Some(minimal_bundle()),
        )
        .unwrap();
    let shacl_ttl = br#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:test:heal:> .
ex:AgentShape a sh:NodeShape ;
  sh:targetClass ex:Agent ;
  sh:property [
    sh:path ex:age ;
    sh:datatype xsd:integer ;
    sh:minCount 1
  ] .
"#;
    store.set_schema_turtle("healw", shacl_ttl).unwrap();
    store
        .register_entity_aliases(
            "healw",
            "main",
            &[
                ("阿零".into(), "urn:test:heal:alice".into()),
                ("线索X".into(), "urn:test:heal:clue_x".into()),
            ],
        )
        .unwrap();

    // 1. Parse failure error is oracle-sanitized (never leaks hidden secrets).
    let mut hidden = BTreeSet::new();
    hidden.insert("secret_ledger_token".to_string());
    let parse_err = store
        .partial_admit_turtle(
            "healw",
            "main",
            None,
            "@prefix ex: <urn:test:heal:> .\nex:broken \"secret_ledger_token\"",
            "op-bad-ttl",
            &PerspectiveSpec::Actor {
                actor: "urn:test:heal:alice".into(),
            },
            &hidden,
        )
        .unwrap_err();
    assert!(matches!(parse_err, SpiError::ParseError(_)));
    let msg = parse_err.to_string();
    assert!(!msg.contains("secret_ledger_token"));
    assert!(msg.contains(REDACTED_MARKER));

    // 2. Partial admit preserves cog:Assertion, normalizes aliases, and isolates bad triple idempotently.
    let ttl_with_cog = r#"
@prefix ex: <urn:test:heal:> .
@prefix cog: <urn:rena:cognition:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:阿零 rdf:type ex:Agent ; ex:age "28"^^xsd:integer .
ex:bad_agent rdf:type ex:Agent ; ex:age "NaN_text" .
ex:nan_metric ex:score "NaN"^^xsd:double .
ex:assert_1 a cog:Assertion ;
  cog:holder ex:阿零 ;
  cog:kind "Knowledge" ;
  cog:claim ex:线索X ;
  cog:truth "T" .
"#;
    let first = store
        .partial_admit_turtle(
            "healw",
            "main",
            None,
            ttl_with_cog,
            "op-pa-cog-1",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    // 2 valid state triples + 1 cognition assertion = 3 committed.
    assert_eq!(first.committed_count, 3);
    assert_eq!(first.quarantined_count, 3);

    let snap_after_pa = store.snapshot(&"healw".into(), &"main".into()).unwrap();
    let alice_cog = snap_after_pa.cognition_for(&"urn:test:heal:alice".into());
    assert_eq!(alice_cog.len(), 1);
    assert_eq!(alice_cog[0].claim, "urn:test:heal:clue_x");

    // Re-submitting identical bad triples (even with extra valid triple at different index) stays idempotent.
    let dup = store
        .partial_admit_turtle(
            "healw",
            "main",
            None,
            r#"
@prefix ex: <urn:test:heal:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:unrelated ex:note "ok" .
ex:bad_agent rdf:type ex:Agent ; ex:age "NaN_text" .
ex:nan_metric ex:score "NaN"^^xsd:double .
"#,
            "op-pa-dup",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(dup.committed_count, 1);
    // Still exactly 3 quarantine entries (idempotent IRI) AND unrelated commit did NOT clear them!
    assert_eq!(store.read_quarantine("healw", "main").unwrap().len(), 3);

    // 3. fork_branch copies both :aliases and :quarantine; healing child leaves parent :quarantine intact.
    store
        .fork_branch(&"healw".into(), &"main".into(), &"child".into())
        .unwrap();
    assert_eq!(store.read_quarantine("healw", "child").unwrap().len(), 3);
    let (child_alias, _) = store
        .resolve_entity_alias("healw", "child", "阿零")
        .unwrap();
    assert_eq!(child_alias.as_deref(), Some("urn:test:heal:alice"));

    let heal_child = store
        .partial_admit_turtle(
            "healw",
            "child",
            None,
            r#"
@prefix ex: <urn:test:heal:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:bad_agent rdf:type ex:Agent ; ex:age "42"^^xsd:integer .
ex:nan_metric ex:score "1.5"^^xsd:double .
"#,
            "op-heal-child",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(heal_child.quarantined_count, 0);
    assert_eq!(store.read_quarantine("healw", "child").unwrap().len(), 0);
    assert_eq!(store.read_quarantine("healw", "main").unwrap().len(), 3);

    // 4. Batch with > 5 distinct SHACL-violating subjects still partitions all cleanly and admits trunk.
    let mut big_ttl = String::from(
        "@prefix ex: <urn:test:heal:> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         ex:good7 rdf:type ex:Agent ; ex:age \"9\"^^xsd:integer .\n",
    );
    for i in 0..7 {
        big_ttl.push_str(&format!(
            "ex:bad_many_{i} rdf:type ex:Agent ; ex:age \"invalid\" .\n"
        ));
    }
    let big_res = store
        .partial_admit_turtle(
            "healw",
            "child",
            None,
            &big_ttl,
            "op-many-shacl",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(big_res.committed_count, 2);
    assert_eq!(big_res.quarantined_count, 14);
    assert_eq!(store.read_quarantine("healw", "child").unwrap().len(), 14);

    // 5. Monotonic branch time guard allows equal time and rejects backward regression.
    let h_child = store
        .snapshot(&"healw".into(), &"child".into())
        .unwrap()
        .head_digest()
        .clone();
    let rcpt = store
        .commit_cas(
            &h_child,
            &WorldDelta {
                world_id: "healw".into(),
                branch_id: "child".into(),
                new_time: Some(5.0),
                ..Default::default()
            },
            &StepReceiptMeta {
                operation_id: "op-t5".into(),
                actor: None,
                cause: "advance".into(),
            },
        )
        .unwrap();
    let rcpt_same = store
        .commit_cas(
            &rcpt.new_head,
            &WorldDelta {
                world_id: "healw".into(),
                branch_id: "child".into(),
                new_time: Some(5.0),
                ..Default::default()
            },
            &StepReceiptMeta {
                operation_id: "op-t5-same".into(),
                actor: None,
                cause: "same-time".into(),
            },
        )
        .unwrap();
    let err_back = store
        .commit_cas(
            &rcpt_same.new_head,
            &WorldDelta {
                world_id: "healw".into(),
                branch_id: "child".into(),
                new_time: Some(4.0),
                ..Default::default()
            },
            &StepReceiptMeta {
                operation_id: "op-t4-back".into(),
                actor: None,
                cause: "backwards".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(err_back, SpiError::PolicyError(_)));
}

#[test]
fn issue_119_rdf_extract_prefixes_and_partial_admit_nonascii_no_panic() {
    use rena_world_store_rdf::{extract_turtle_prefixes, parse_turtle_world};

    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    store
        .init_branch_from_turtle(
            "bellpact119",
            "main",
            b"@prefix bp: <http://example.org/bellpact_ext#> .\nbp:CryptVault bp:lantern_oil \"12.0\"^^<http://www.w3.org/2001/XMLSchema#double> .\n",
            Some(minimal_bundle()),
        )
        .unwrap();

    let bad_ttl = concat!(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n",
        "@prefix bp: <http://example.org/bellpact_ext#> .\n",
        "bp:CryptVault bp:lantern_oil 12.0 .\n",
        "prefix_foo:bar rdfs:label \"ascii curie starting with prefix\"@zh .\n",
        "碑文:癸水归槽 rdfs:comment \"沈砚在窖底反砌青石碑末发现浅刻八字听钟九响癸水归槽\"@zh .\n",
        "绳:窖底引绳 rdfs:comment \"钟绳带窖泥腥穿过地板从窖底引上已沉七寸\"@zh .\n",
    );

    let extracted = extract_turtle_prefixes(bad_ttl);
    assert!(!extracted.prefixes.contains_key("prefix_foo"));
    let parse_err = parse_turtle_world(bad_ttl.as_bytes()).unwrap_err();
    assert!(matches!(parse_err, SpiError::ParseError(_)));

    let err = store
        .partial_admit_turtle(
            "bellpact119",
            "main",
            None,
            bad_ttl,
            "op-119-bad",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap_err();
    assert!(matches!(err, SpiError::ParseError(_)));

    let ok_ttl = concat!(
        "@prefix 碑文: <http://example.org/stele#> .\n",
        "PREFIX 机关: <http://example.org/mech#>\n",
        "碑文:癸水归槽 机关:触发 \"九响\"@zh .\n",
    );
    let ok_prefixes = extract_turtle_prefixes(ok_ttl);
    assert_eq!(
        ok_prefixes.prefixes.get("碑文").map(String::as_str),
        Some("http://example.org/stele#")
    );
    let ok_res = store
        .partial_admit_turtle(
            "bellpact119",
            "main",
            None,
            ok_ttl,
            "op-119-ok",
            &PerspectiveSpec::Omniscient,
            &BTreeSet::new(),
        )
        .unwrap();
    assert_eq!(ok_res.committed_count, 1);
}
