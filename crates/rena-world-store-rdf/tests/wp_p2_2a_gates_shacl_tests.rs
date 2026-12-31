use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset};
use rena_world_spi::{
    branch_gates_graph_iri, GateUpdate, MechanismBundle, ObservabilityLevel, ObservabilityRule,
    SpiError, StepReceiptMeta, WorldDelta, WorldStore, WriteGate, WriteGateMode,
};
use rena_world_store_rdf::RdfWorldStore;
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::tempdir;

fn parity_ttl() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:p22a:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
ex:loc1 a ex:Location .
ex:alice a ex:Actor ; ex:stationedAt ex:loc1 .
ex:bob a ex:Actor ; ex:stationedAt ex:loc1 .
ex:vault a ex:Vault ; ex:status ex:Sealed .
"#
}

fn n(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn t_n(iri: &str) -> Term {
    Term::NamedNode(n(iri))
}

fn lit_str(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

#[test]
fn rdf_gates_lifecycle_2a_2b_revert_fork_delete_and_disk_reopen() {
    let dir = tempdir().unwrap();
    let w = "wgates".to_string();
    let main_b = "main".to_string();
    let alt_b = "alt".to_string();

    let s_vault = t_n("urn:test:p22a:vault");
    let p_secret = n("urn:test:p22a:note");
    let o_secret = lit_str("alpha");
    let gate_key = (s_vault.clone(), p_secret.clone(), o_secret.clone());

    let head_after_fork_and_revert = {
        let ds = Arc::new(DiskDataset::open(dir.path(), 0).unwrap());
        let store = RdfWorldStore::new(Arc::clone(&ds));
        let h0 = store
            .init_branch_from_turtle(&w, &main_b, parity_ttl(), None)
            .unwrap();

        // 1. Covert write -> :gates holds {alice}.
        let r1 = store
            .commit_cas(
                &h0,
                &WorldDelta {
                    world_id: w.clone(),
                    branch_id: main_b.clone(),
                    new_time: Some(1.0),
                    quad_inserts: vec![Quad::triple(
                        s_vault.clone(),
                        p_secret.clone(),
                        o_secret.clone(),
                    )],
                    gate_updates: vec![GateUpdate::Set(WriteGate {
                        subject: s_vault.clone(),
                        predicate: p_secret.clone(),
                        object: o_secret.clone(),
                        mode: WriteGateMode::Covert,
                        observers: BTreeSet::from(["urn:test:p22a:alice".into()]),
                    })],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "g1".into(),
                    actor: Some("ex:alice".into()),
                    cause: "covert".into(),
                },
            )
            .unwrap();

        let snap1 = store.snapshot(&w, &main_b).unwrap();
        assert_eq!(snap1.write_gates().len(), 1);
        assert_eq!(
            snap1.write_gates()[0].observers,
            BTreeSet::from(["urn:test:p22a:alice".into()])
        );

        // 2. Rule 2a same-value write unions bob, then revert restores {alice} exact prior gate.
        let r2 = store
            .commit_cas(
                &r1.new_head,
                &WorldDelta {
                    world_id: w.clone(),
                    branch_id: main_b.clone(),
                    new_time: Some(2.0),
                    gate_updates: vec![GateUpdate::UnionObservers {
                        key: gate_key,
                        observers: BTreeSet::from(["urn:test:p22a:bob".into()]),
                    }],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "g2".into(),
                    actor: Some("ex:bob".into()),
                    cause: "union".into(),
                },
            )
            .unwrap();
        let snap2 = store.snapshot(&w, &main_b).unwrap();
        assert_eq!(
            snap2.write_gates()[0].observers,
            BTreeSet::from(["urn:test:p22a:alice".into(), "urn:test:p22a:bob".into()])
        );

        let exec2 = r2.exec_id.unwrap();
        let rev = store
            .revert_commit(&w, &main_b, &exec2, Some("ex:admin"), None)
            .unwrap();
        assert_eq!(rev.restored_head, r1.new_head);
        let snap_rev = store.snapshot(&w, &main_b).unwrap();
        assert_eq!(
            snap_rev.write_gates()[0].observers,
            BTreeSet::from(["urn:test:p22a:alice".into()])
        );

        // 3. Rule 2b: same-value covert write on existing public triple refuses gate creation.
        let pub_gate = WriteGate {
            subject: t_n("urn:test:p22a:vault"),
            predicate: n("urn:test:p22a:status"),
            object: t_n("urn:test:p22a:Sealed"),
            mode: WriteGateMode::Covert,
            observers: BTreeSet::from(["urn:test:p22a:alice".into()]),
        };
        let r3 = store
            .commit_cas(
                &rev.restored_head,
                &WorldDelta {
                    world_id: w.clone(),
                    branch_id: main_b.clone(),
                    gate_updates: vec![GateUpdate::Set(pub_gate)],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "g3".into(),
                    actor: None,
                    cause: "2b-public-refuse".into(),
                },
            )
            .unwrap();
        let snap3 = store.snapshot(&w, &main_b).unwrap();
        assert_eq!(snap3.write_gates().len(), 1);
        assert_eq!(snap3.write_gates()[0].predicate.0, "urn:test:p22a:note");

        // 4. Fork copies :gates; delete on alt drops alt's :state gate and delete_branch drops alt's :gates graph.
        let h_alt = store.fork_branch(&w, &main_b, &alt_b).unwrap();
        assert_ne!(h_alt, r3.new_head);
        let alt_snap0 = store.snapshot(&w, &alt_b).unwrap();
        assert_eq!(alt_snap0.write_gates(), snap3.write_gates());

        let _r_del = store
            .commit_cas(
                &h_alt,
                &WorldDelta {
                    world_id: w.clone(),
                    branch_id: alt_b.clone(),
                    quad_deletes: vec![Quad::triple(s_vault, p_secret, o_secret)],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "g4".into(),
                    actor: None,
                    cause: "delete-state".into(),
                },
            )
            .unwrap();
        assert!(store.snapshot(&w, &alt_b).unwrap().write_gates().is_empty());
        assert_eq!(store.snapshot(&w, &main_b).unwrap().write_gates().len(), 1);

        store.delete_branch(&w, &alt_b).unwrap();
        let g = ds.default_graph().unwrap();
        let alt_gate_gn = n(&branch_gates_graph_iri(&w, &alt_b));
        assert_eq!(g.quads_in_graph(&alt_gate_gn, None, None, None).count(), 0);
        drop(g);
        r3.new_head
    };

    // 5. Cold DiskDataset reopen preserves :gates and head_digest.
    let ds2 = Arc::new(DiskDataset::open(dir.path(), 0).unwrap());
    let store2 = RdfWorldStore::new(ds2);
    let snap_reopen = store2.snapshot(&w, &main_b).unwrap();
    assert_eq!(snap_reopen.head_digest(), &head_after_fork_and_revert);
    assert_eq!(snap_reopen.write_gates().len(), 1);
    assert_eq!(
        snap_reopen.write_gates()[0].observers,
        BTreeSet::from(["urn:test:p22a:alice".into()])
    );
}

#[test]
fn declarative_shacl_gate_enforces_three_observability_rules() {
    let store = RdfWorldStore::new(Arc::new(MemoryDataset::new(0)));
    let w = "w_shacl";

    // Rule 1: cog:worldTruth requires rdf:type cog:Claim (also rejects urn:rena:sys:* carrying cog:worldTruth).
    let bad_claim_ttl = br#"
@prefix ex: <urn:test:sh:> .
@prefix cog: <urn:rena:cognition:> .
ex:fakeClaim cog:worldTruth "T" .
"#;
    assert!(matches!(
        store.init_branch_from_turtle(w, "main", bad_claim_ttl, None),
        Err(SpiError::AdmissionDenied(_))
    ));
    let bad_sys_ttl = br#"
@prefix cog: <urn:rena:cognition:> .
<urn:rena:sys:fake> cog:worldTruth "T" .
"#;
    assert!(matches!(
        store.init_branch_from_turtle(w, "main", bad_sys_ttl, None),
        Err(SpiError::AdmissionDenied(_))
    ));

    // Rule 2: Contradictory Public + Private rejected both in set_schema_turtle and init_branch_from_turtle.
    let bad_schema = br#"
@prefix ex: <urn:test:sh:> .
@prefix cog: <urn:rena:cognition:> .
ex:pin cog:observability "public" , "private" .
"#;
    assert!(matches!(
        store.set_schema_turtle(w, bad_schema),
        Err(SpiError::AdmissionDenied(_))
    ));

    let pub_schema = br#"
@prefix ex: <urn:test:sh:> .
@prefix cog: <urn:rena:cognition:> .
ex:pin cog:observability "public" .
"#;
    store.set_schema_turtle(w, pub_schema).unwrap();
    let conflict_bundle = MechanismBundle {
        observability: vec![ObservabilityRule {
            target_class: None,
            predicate: "urn:test:sh:pin".into(),
            level: ObservabilityLevel::Private,
        }],
        ..MechanismBundle::default()
    };
    let clean_ttl = br#"
@prefix ex: <urn:test:sh:> .
ex:v a ex:Vault .
"#;
    assert!(matches!(
        store.init_branch_from_turtle(w, "main", clean_ttl, Some(conflict_bundle)),
        Err(SpiError::AdmissionDenied(_))
    ));

    // Rule 3: observability_v1_shacl = true rejects unbacked static Private predicate and admits with cog:Claim(aboutPredicate) or cog:visibleTo.
    let w3 = "w_shacl_r3".to_string();
    let b3 = "main".to_string();
    let priv_schema = br#"
@prefix ex: <urn:test:sh3:> .
@prefix cog: <urn:rena:cognition:> .
ex:secretPin cog:observability "private" .
"#;
    store.set_schema_turtle(&w3, priv_schema).unwrap();
    let strict_bundle = MechanismBundle {
        observability_v1_shacl: true,
        ..MechanismBundle::default()
    };

    let unbacked_ttl = br#"
@prefix ex: <urn:test:sh3:> .
ex:vault ex:secretPin "9999" .
"#;
    assert!(matches!(
        store.init_branch_from_turtle(&w3, &b3, unbacked_ttl, Some(strict_bundle.clone())),
        Err(SpiError::AdmissionDenied(_))
    ));

    let backed_by_claim_ttl = br#"
@prefix ex: <urn:test:sh3:> .
@prefix cog: <urn:rena:cognition:> .
ex:vault ex:secretPin "9999" .
ex:claimPin a cog:Claim ;
    cog:about ex:vault ;
    cog:aboutPredicate ex:secretPin ;
    cog:worldTruth "F" .
"#;
    store
        .init_branch_from_turtle(&w3, &b3, backed_by_claim_ttl, Some(strict_bundle))
        .unwrap();
    let snap = store.snapshot(&w3, &b3).unwrap();
    assert!(snap
        .state_quads()
        .iter()
        .any(|q| q.p.0 == "urn:test:sh3:secretPin"));
}
