use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::QueryResult;
use rena_sparql::parser::parse_query;
use rena_storage::{DiskDataset, MemoryDataset};
use rena_world_spi::{
    CanonizeStrategy, CognitionAssertion, FlowEndpoint, FlowMatch, FlowTemplate, HeadDigest,
    IntentKind, IntentQuad, IntentRecord, MechanismBundle, SpiError, StepReceiptMeta, Truth4,
    WorldCommitEnvelope, WorldDelta, WorldStore, KERNEL_VERSION, XSD_DOUBLE,
};
use rena_world_store_rdf::{double_literal, CowOverlayDataset, RdfWorldStore};
use std::collections::BTreeMap;
use std::sync::Arc;
use tempfile::tempdir;

fn seed_turtle() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:p21:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:tank ex:water "100.0"^^xsd:double ; ex:status ex:Normal .
"#
}

fn stock_bundle() -> MechanismBundle {
    MechanismBundle {
        flow_templates: vec![FlowTemplate {
            id: "drain".into(),
            description: "Continuous water outflow".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Tank".into(),
                ..FlowMatch::default()
            },
            outflow: Some(FlowEndpoint {
                target: "tank".into(),
                stock: "ex:water".into(),
            }),
            rate_expression: "5.0".into(),
            rate_unit: "1/day".into(),
            ..FlowTemplate::default()
        }],
        ..MechanismBundle::default()
    }
}

fn mutate_envelope(
    world: &str,
    branch: &str,
    op: &str,
    deletes: Vec<Quad>,
    inserts: Vec<Quad>,
    cognition_adds: Vec<CognitionAssertion>,
    new_time: Option<f64>,
) -> WorldCommitEnvelope {
    let intent = IntentRecord {
        seq: 0,
        operation_id: op.to_string(),
        actor: Some("urn:test:p21:alice".into()),
        cause: format!("mutate:{op}"),
        kernel_version: KERNEL_VERSION.to_string(),
        kind: IntentKind::Mutate {
            deletes: deletes.iter().map(IntentQuad::from_quad).collect(),
            inserts: inserts.iter().map(IntentQuad::from_quad).collect(),
            cognition_adds: cognition_adds.clone(),
        },
        reveal_cursor: None,
        inherited: false,
        effects: None,
    };
    let delta = WorldDelta {
        world_id: world.into(),
        branch_id: branch.into(),
        new_time,
        quad_deletes: deletes,
        quad_inserts: inserts,
        cognition_adds,
        ..WorldDelta::default()
    };
    WorldCommitEnvelope::from_delta(
        delta,
        StepReceiptMeta {
            operation_id: op.to_string(),
            actor: Some("urn:test:p21:alice".into()),
            cause: format!("mutate:{op}"),
        },
    )
    .with_intent(intent)
}

#[test]
fn chassis_multi_graph_commit_revert_disk_cold_reopen_and_conflict_409() {
    let dir = tempdir().unwrap();
    let world = "wchassis".to_string();
    let branch = "main".to_string();

    let (h0, exec1, h1, exec2, rev1) = {
        let ds = Arc::new(DiskDataset::open(dir.path(), 4).unwrap());
        let store = RdfWorldStore::new(ds);
        let h0 = store
            .init_branch_from_turtle(&world, &branch, seed_turtle(), Some(stock_bundle()))
            .unwrap();

        let s = Term::NamedNode(NamedNode::new("urn:test:p21:tank"));
        let p_status = NamedNode::new("urn:test:p21:status");
        let old_status = Term::NamedNode(NamedNode::new("urn:test:p21:Normal"));
        let new_status = Term::NamedNode(NamedNode::new("urn:test:p21:Alert"));
        let cog = CognitionAssertion {
            id: "cog-1".into(),
            holder: "urn:test:p21:alice".into(),
            claim: "urn:test:p21:ClaimLowWater".into(),
            kind: rena_world_spi::EpistemicKind::Belief,
            truth: Truth4::True,
            source: Some("sensor".into()),
            timestamp_key: Some("1.0".into()),
        };
        let env1 = mutate_envelope(
            &world,
            &branch,
            "op-1",
            vec![Quad::triple(s.clone(), p_status.clone(), old_status)],
            vec![Quad::triple(
                s.clone(),
                p_status.clone(),
                new_status.clone(),
            )],
            vec![cog],
            Some(1.0),
        )
        .with_anchored_at(Some("2026-12-04T00:00:01Z".into()));
        let r1 = store.commit_envelope(&h0, &env1).unwrap();
        let exec1 = r1.exec_id.clone().expect("exec_id must be returned");

        let env2 = mutate_envelope(
            &world,
            &branch,
            "op-2",
            vec![Quad::triple(s.clone(), p_status.clone(), new_status)],
            vec![Quad::triple(
                s,
                p_status,
                Term::NamedNode(NamedNode::new("urn:test:p21:Critical")),
            )],
            vec![],
            Some(2.0),
        )
        .with_anchored_at(Some("2026-12-04T00:00:02Z".into()));
        let r2 = store.commit_envelope(&r1.new_head, &env2).unwrap();
        let exec2 = r2.exec_id.clone().unwrap();

        // Reverting older exec1 while exec2 is at tip MUST fail closed with RevertConflict (409).
        let stale_rev = store.revert_commit(&world, &branch, &exec1, None, None);
        assert!(
            matches!(stale_rev, Err(SpiError::RevertConflict(_))),
            "expected RevertConflict when reverting non-tip commit, got {stale_rev:?}"
        );

        // Reverting latest commit exec2 restores h1 & t=1.0 cleanly.
        let rr2 = store
            .revert_commit(
                &world,
                &branch,
                &exec2,
                Some("urn:test:p21:alice"),
                Some("2026-12-04T00:00:03Z"),
            )
            .unwrap();
        assert_eq!(rr2.restored_head, r1.new_head);
        assert_eq!(rr2.restored_time, 1.0);

        // Now exec1 IS at the tip, so reverting exec1 restores h0 & t=0.0 across all graphs!
        let rr1 = store
            .revert_commit(&world, &branch, &exec1, None, Some("2026-12-04T00:00:04Z"))
            .unwrap();
        assert_eq!(rr1.restored_head, h0);
        assert_eq!(rr1.restored_time, 0.0);

        (h0, exec1, r1.new_head, exec2, rr1.revert_exec_id)
    };

    // Cold reopen from disk must preserve reverted state AND support revert-of-revert!
    let ds2 = Arc::new(DiskDataset::open(dir.path(), 4).unwrap());
    let store2 = RdfWorldStore::new(ds2);
    let snap = store2.snapshot(&world, &branch).unwrap();
    assert_eq!(snap.head_digest(), &h0);
    assert_eq!(snap.current_time(), 0.0);
    assert!(store2.branch_intents(&world, &branch).unwrap().is_empty());

    let re_apply = store2
        .revert_commit(&world, &branch, &rev1, None, Some("2026-12-04T00:00:05Z"))
        .unwrap();
    assert_eq!(re_apply.restored_head, h1);
    assert_eq!(re_apply.restored_time, 1.0);
    let snap2 = store2.snapshot(&world, &branch).unwrap();
    assert!(snap2
        .object_values("urn:test:p21:tank", "urn:test:p21:status")
        .contains(&Term::NamedNode(NamedNode::new("urn:test:p21:Alert"))));
    assert!(!snap2.cognition_for(&"urn:test:p21:alice".into()).is_empty());
    let _ = (exec1, exec2);
}

#[test]
fn commit_envelope_enforces_zero_webhook_and_continuous_stock_zero_ec() {
    let ds = Arc::new(MemoryDataset::new(0));
    let store = RdfWorldStore::new(ds);
    let world = "wpolicy".to_string();
    let branch = "main".to_string();
    let h0 = store
        .init_branch_from_turtle(&world, &branch, seed_turtle(), Some(stock_bundle()))
        .unwrap();

    // trigger_webhooks=true must fail closed with PolicyError and leave branch unchanged.
    let mut bad_env = WorldCommitEnvelope::from_delta(
        WorldDelta {
            world_id: world.clone(),
            branch_id: branch.clone(),
            new_time: Some(0.5),
            ..WorldDelta::default()
        },
        StepReceiptMeta {
            operation_id: "webhook-bad".into(),
            actor: None,
            cause: "test".into(),
        },
    );
    bad_env.trigger_webhooks = true;
    assert!(matches!(
        store.commit_envelope(&h0, &bad_env),
        Err(SpiError::PolicyError(_))
    ));
    assert_eq!(store.snapshot(&world, &branch).unwrap().head_digest(), &h0);

    // Continuous stock delta produces zero `ec:*` triples for the stock predicate.
    let s = Term::NamedNode(NamedNode::new("urn:test:p21:tank"));
    let p_water = NamedNode::new("urn:test:p21:water");
    let old_lit = Term::Literal(Literal {
        lexical: "100.0".into(),
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    });
    let stock_delta = WorldDelta {
        world_id: world.clone(),
        branch_id: branch.clone(),
        new_time: Some(1.0),
        quad_deletes: vec![Quad::triple(s.clone(), p_water.clone(), old_lit)],
        quad_inserts: vec![Quad::triple(
            s,
            p_water.clone(),
            Term::Literal(double_literal(95.0)),
        )],
        ..WorldDelta::default()
    };
    let ok_env = WorldCommitEnvelope::from_delta(
        stock_delta,
        StepReceiptMeta {
            operation_id: "cont-step".into(),
            actor: None,
            cause: "continuous_advance".into(),
        },
    );
    let r = store.commit_envelope(&h0, &ok_env).unwrap();
    assert!(r.exec_id.is_some());
    let ec_quads = store.branch_ec_quads(&world, &branch).unwrap();
    assert!(
        ec_quads
            .iter()
            .all(|q| q.o != Term::NamedNode(p_water.clone())),
        "continuous stock must emit zero ec:* fluent triples: {ec_quads:?}"
    );
}

#[test]
fn commit_canonize_dual_parent_provo_and_merge_revert() {
    let ds = Arc::new(MemoryDataset::new(0));
    let store = RdfWorldStore::new(Arc::clone(&ds));
    let world = "wprovo".to_string();
    let main_b = "main".to_string();
    let feat_b = "feat".to_string();

    let h0: HeadDigest = store
        .init_branch_from_turtle(&world, &main_b, seed_turtle(), None)
        .unwrap();
    let fh0 = store.fork_branch(&world, &main_b, &feat_b).unwrap();
    let lineage = store.branch_lineage(&world, &feat_b).unwrap();
    assert_eq!(lineage.parent_branch.as_deref(), Some("main"));
    assert_eq!(lineage.fork_base_head.as_deref(), Some(h0.as_str()));

    let s = Term::NamedNode(NamedNode::new("urn:test:p21:tank"));
    let p_flag = NamedNode::new("urn:test:p21:flag");
    let feat_rec = store
        .commit_envelope(
            &fh0,
            &mutate_envelope(
                &world,
                &feat_b,
                "feat-op",
                vec![],
                vec![Quad::triple(
                    s.clone(),
                    p_flag.clone(),
                    Term::Literal(double_literal(1.0)),
                )],
                vec![],
                None,
            ),
        )
        .unwrap();
    let feat_lineage = store.branch_lineage(&world, &feat_b).unwrap();
    let intents = store.branch_intents(&world, &feat_b).unwrap();
    assert_eq!(intents.len(), 1);

    let main_delta = WorldDelta {
        world_id: world.clone(),
        branch_id: main_b.clone(),
        quad_inserts: vec![Quad::triple(s, p_flag, Term::Literal(double_literal(1.0)))],
        ..WorldDelta::default()
    };
    let merged = store
        .commit_canonize(
            &h0,
            &main_delta,
            &StepReceiptMeta {
                operation_id: "merge-1".into(),
                actor: Some("urn:test:p21:alice".into()),
                cause: "canonize:fast_forward:feat".into(),
            },
            &feat_b,
            &feat_rec.new_head,
            feat_lineage.head_snapshot_iri.as_deref(),
            CanonizeStrategy::FastForward,
            &intents,
            Some("2026-12-04T00:01:00Z"),
        )
        .unwrap();
    let merge_exec = merged.exec_id.clone().unwrap();

    // W3C PROV-O query on main:events must show BOTH main's pre-merge snapshot AND feat's snapshot.
    let q = parse_query(
        "PREFIX prov: <http://www.w3.org/ns/prov#>
         SELECT ?parent WHERE {
           GRAPH <urn:rena:world:wprovo:branch:main:events> {
             ?snap prov:wasDerivedFrom ?parent .
           }
         }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let overlay = CowOverlayDataset::open(ds.as_ref(), Some((&world, &main_b))).unwrap();
    let rows: Vec<BTreeMap<String, Term>> =
        match rena_sparql::exec::execute_query(&overlay, &alg).unwrap() {
            QueryResult::Select(r) => r.into_iter().map(|m| m.into_iter().collect()).collect(),
            other => panic!("unexpected query result {other:?}"),
        };
    let parents: Vec<String> = rows
        .into_iter()
        .filter_map(|m| match m.get("parent") {
            Some(Term::NamedNode(n)) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    assert!(
        parents.iter().any(|p| p.contains(":branch:main:snapshot:")),
        "expected target pre-merge snapshot in prov:wasDerivedFrom, got {parents:?}"
    );
    assert!(
        parents.iter().any(|p| p.contains(":branch:feat:snapshot:")),
        "expected source snapshot in prov:wasDerivedFrom, got {parents:?}"
    );

    // Atomic revert of merge commit restores main to exact h0.
    let rev = store
        .revert_commit(
            &world,
            &main_b,
            &merge_exec,
            None,
            Some("2026-12-04T00:02:00Z"),
        )
        .unwrap();
    assert_eq!(rev.restored_head, h0);
}
