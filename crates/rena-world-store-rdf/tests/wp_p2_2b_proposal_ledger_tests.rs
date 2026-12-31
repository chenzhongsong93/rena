use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset};
use rena_world_spi::{
    branch_proposals_graph_iri, sha256_hex, IntentKind, IntentQuad, IntentRecord, MechanismBundle,
    PerspectiveSpec, ProposalDecideAction, ProposalDecideRequest, ProposalPayload,
    ProposalQueryFilter, ProposalRecord, ProposalStatus, ProposalSubmitRequest, ProposalWorkAction,
    SpiError, StepReceiptMeta, WorldCommitEnvelope, WorldDelta, WorldStore, KERNEL_VERSION,
};
use rena_world_store_rdf::{DynRdfProposalExt, ProposalWorkUpdate, RdfWorldStore};
use std::collections::BTreeMap;
use std::sync::Arc;
use tempfile::tempdir;

fn seed_ttl() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:p22b:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice a ex:Actor ; ex:role "investigator" .
ex:tank ex:water "100.0"^^xsd:double ; ex:status ex:Normal .
"#
}

fn simple_stage_payload(ttl: &str) -> ProposalPayload {
    ProposalPayload::StageTurtle {
        perspective: PerspectiveSpec::Omniscient,
        turtle: Some(ttl.to_string()),
        revealed_claims: Vec::new(),
        aliases: BTreeMap::new(),
        partial_admit: false,
        extra_roots: Vec::new(),
    }
}

fn single_triple_delta(world: &str, branch: &str, pred: &str, obj: &str) -> WorldDelta {
    let s = Term::NamedNode(NamedNode::new("urn:test:p22b:alice"));
    let p = NamedNode::new(pred);
    let o = Term::NamedNode(NamedNode::new(obj));
    WorldDelta {
        world_id: world.to_string(),
        branch_id: branch.to_string(),
        quad_inserts: vec![Quad::triple(s, p, o)],
        ..Default::default()
    }
}

fn advance_branch_head(
    store: &RdfWorldStore<MemoryDataset>,
    world: &str,
    branch: &str,
    expected_head: &str,
    op_id: &str,
    note_uri: &str,
) -> String {
    let delta = single_triple_delta(world, branch, "urn:test:p22b:noted", note_uri);
    let intent = IntentRecord {
        seq: 0,
        operation_id: op_id.to_string(),
        actor: Some("urn:test:p22b:system".into()),
        cause: format!("advance:{op_id}"),
        kernel_version: KERNEL_VERSION.to_string(),
        kind: IntentKind::Mutate {
            deletes: Vec::new(),
            inserts: delta
                .quad_inserts
                .iter()
                .map(IntentQuad::from_quad)
                .collect(),
            cognition_adds: Vec::new(),
        },
        reveal_cursor: None,
        inherited: false,
        effects: None,
    };
    let env = WorldCommitEnvelope::from_delta(
        delta,
        StepReceiptMeta {
            operation_id: op_id.to_string(),
            actor: Some("urn:test:p22b:system".into()),
            cause: format!("advance:{op_id}"),
        },
    )
    .with_intent(intent);
    store
        .commit_envelope(&expected_head.to_string(), &env)
        .unwrap()
        .new_head
}

fn work_verify_ok(observed_head: &str, anchored_at: &str) -> ProposalWorkUpdate {
    ProposalWorkUpdate {
        action: ProposalWorkAction::Verify,
        anchored_at: anchored_at.to_string(),
        actor: Some("verifier".into()),
        observed_base_head: observed_head.to_string(),
        verified_ok: true,
        diagnostics: Vec::new(),
        rehearsal_summary: None,
    }
}

#[test]
fn t01_t02_t03_t04_proposals_ledger_isolation_8states_priority_and_revert() {
    // FIPS 180-4 SHA-256 vector sanity check for dependency-free spi hash.
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(Arc::clone(&ds));
    let world = "wprop";
    let world_id = world.to_string();
    let branch = "main";
    let branch_id = branch.to_string();
    let h0 = store
        .init_branch_from_turtle(
            &world_id,
            &branch_id,
            seed_ttl(),
            Some(MechanismBundle::default()),
        )
        .unwrap();

    // T-02: Submit Draft -> head_digest unchanged.
    let p1 = store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-alpha".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueA .\n",
                ),
                idempotency_key: Some("sub-key-1".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T10:00:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(p1.status, ProposalStatus::Draft);
    assert_eq!(p1.base_head, h0);
    assert_eq!(
        store
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .head_digest(),
        &h0,
        "submitting Draft proposal must NEVER change branch head_digest"
    );

    // Submit idempotency: same key + same canonical payload returns original record; different payload fails 409 Conflict.
    let p1_idem = store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: None,
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueA .\n",
                ),
                idempotency_key: Some("sub-key-1".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T10:01:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(p1_idem.proposal_id, "prop-alpha");
    let conflict_sub = store.submit_proposal(
        world,
        branch,
        &ProposalSubmitRequest {
            proposal_id: None,
            payload: simple_stage_payload(
                "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueB .\n",
            ),
            idempotency_key: Some("sub-key-1".into()),
            ttl_seconds: None,
            anchored_at: Some("2026-12-04T10:01:00Z".into()),
            created_by: None,
        },
    );
    assert!(matches!(
        conflict_sub,
        Err(SpiError::ProposalIdempotencyConflict(_))
    ));

    // T-02 & T-03: Draft -> Verified -> Rehearsed -> Approved all keep head_digest == h0.
    let p1 = store
        .apply_proposal_work(
            world,
            branch,
            "prop-alpha",
            &work_verify_ok(&h0, "2026-12-04T10:02:00Z"),
        )
        .unwrap();
    assert_eq!(p1.status, ProposalStatus::Verified);

    let p1 = store
        .apply_proposal_work(
            world,
            branch,
            "prop-alpha",
            &ProposalWorkUpdate {
                action: ProposalWorkAction::Rehearse,
                anchored_at: "2026-12-04T10:03:00Z".into(),
                actor: Some("writer".into()),
                observed_base_head: h0.clone(),
                verified_ok: true,
                diagnostics: Vec::new(),
                rehearsal_summary: Some(serde_json::json!({"webhooks_emitted": 0})),
            },
        )
        .unwrap();
    assert_eq!(p1.status, ProposalStatus::Rehearsed);

    let p1 = store
        .decide_approve_or_reject(
            world,
            branch,
            "prop-alpha",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T10:04:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("looks good".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    assert_eq!(p1.status, ProposalStatus::Approved);
    assert_eq!(
        store
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .head_digest(),
        &h0,
        "Verify/Rehearse/Approve must NOT mutate branch head_digest"
    );

    // Fork branch while prop-alpha exists -> fork starts with empty :proposals!
    store
        .fork_branch(&world.into(), &branch.into(), &"whatif".into())
        .unwrap();
    let fork_props = store
        .query_proposals(world, "whatif", &ProposalQueryFilter::default())
        .unwrap();
    assert!(
        fork_props.is_empty(),
        "forked branch must start with empty :proposals"
    );

    // Delete forked branch cleans up cleanly without impacting main :proposals.
    store
        .submit_proposal(
            world,
            "whatif",
            &ProposalSubmitRequest {
                proposal_id: Some("prop-whatif".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueW .\n",
                ),
                idempotency_key: None,
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T10:04:30Z".into()),
                created_by: None,
            },
        )
        .unwrap();
    store.delete_branch(world, "whatif").unwrap();
    {
        let g = ds.default_graph().unwrap();
        let whatif_pg = NamedNode::new(branch_proposals_graph_iri(world, "whatif"));
        assert_eq!(
            g.quads_in_graph(&whatif_pg, None, None, None).count(),
            0,
            "delete_branch must remove :proposals subgraph"
        );
    }

    // T-01: Commit prop-alpha atomically -> check :state updated -> revert_commit(exec_id) restores :state while retaining :proposals!
    let delta_alpha =
        single_triple_delta(world, branch, "urn:test:p22b:found", "urn:test:p22b:clueA");
    let committed = store
        .commit_proposal(
            world,
            branch,
            "prop-alpha",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T10:05:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("commit alpha".into()),
                idempotency_key: Some("commit-key-alpha".into()),
            },
            &h0,
            &delta_alpha,
            &StepReceiptMeta {
                operation_id: "commit-key-alpha".into(),
                actor: Some("admin".into()),
                cause: "proposal:prop-alpha".into(),
            },
        )
        .unwrap();
    assert_eq!(committed.status, ProposalStatus::Committed);
    let exec_alpha = committed
        .committed_exec_id
        .clone()
        .expect("exec_id present");
    let h1 = committed
        .committed_head
        .clone()
        .expect("committed_head present");
    assert_ne!(h1, h0);

    // T-04 Priority Rule 1: Advance head EVEN FURTHER AND go past expires_at, then retry Commit with commit_idempotency_key ->
    // MUST return original Committed record immediately (no false Stale / Expired)!
    let h2 = advance_branch_head(
        &store,
        world,
        branch,
        &h1,
        "direct-advance-1",
        "urn:test:p22b:adv1",
    );
    let replay_after_drift = store
        .commit_proposal(
            world,
            branch,
            "prop-alpha",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-05T00:00:00Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: Some("commit-key-alpha".into()),
            },
            &h2,
            &WorldDelta::default(),
            &StepReceiptMeta {
                operation_id: "commit-key-alpha".into(),
                actor: Some("admin".into()),
                cause: "replay".into(),
            },
        )
        .unwrap();
    assert_eq!(
        replay_after_drift.committed_exec_id.as_deref(),
        Some(exec_alpha.as_str())
    );
    assert_eq!(replay_after_drift.status, ProposalStatus::Committed);

    // Reusing the SAME commit idempotency key on a DIFFERENT proposal -> 409 ProposalIdempotencyConflict.
    let conflict_commit_key = store.commit_proposal(
        world,
        branch,
        "prop-other",
        &ProposalDecideRequest {
            action: ProposalDecideAction::Commit,
            anchored_at: Some("2026-12-04T10:06:00Z".into()),
            decided_by: Some("admin".into()),
            reason: None,
            idempotency_key: Some("commit-key-alpha".into()),
        },
        &h2,
        &WorldDelta::default(),
        &StepReceiptMeta {
            operation_id: "commit-key-alpha".into(),
            actor: Some("admin".into()),
            cause: "conflict".into(),
        },
    );
    assert!(matches!(
        conflict_commit_key,
        Err(SpiError::ProposalIdempotencyConflict(_))
    ));

    // Verify :proposals subgraph physically holds the Committed RDF record bypassing :state!
    {
        let g = ds.default_graph().unwrap();
        let main_pg = NamedNode::new(branch_proposals_graph_iri(world, branch));
        assert!(
            g.quads_in_graph(&main_pg, None, None, None)
                .next()
                .is_some(),
            ":proposals named graph must hold persistent RDF triples"
        );
    }

    // Use a fresh branch "revcheck" to test clean commit -> revert_commit(exec_id) exact roundtrip!
    store
        .fork_branch(&world_id, &branch_id, &"revcheck".into())
        .unwrap();
    let rc_h0 = store
        .snapshot(&world.into(), &"revcheck".into())
        .unwrap()
        .head_digest()
        .clone();
    store
        .submit_proposal(
            world,
            "revcheck",
            &ProposalSubmitRequest {
                proposal_id: Some("prop-rev".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:clue ex:c1 .\n",
                ),
                idempotency_key: None,
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T11:00:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    store
        .apply_proposal_work(
            world,
            "revcheck",
            "prop-rev",
            &work_verify_ok(&rc_h0, "2026-12-04T11:01:00Z"),
        )
        .unwrap();
    store
        .decide_approve_or_reject(
            world,
            "revcheck",
            "prop-rev",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T11:02:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("ok".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    let delta_rev =
        single_triple_delta(world, "revcheck", "urn:test:p22b:clue", "urn:test:p22b:c1");
    let rc_comm = store
        .commit_proposal(
            world,
            "revcheck",
            "prop-rev",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T11:03:00Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: Some("k-rev".into()),
            },
            &rc_h0,
            &delta_rev,
            &StepReceiptMeta {
                operation_id: "k-rev".into(),
                actor: Some("admin".into()),
                cause: "proposal:prop-rev".into(),
            },
        )
        .unwrap();
    let rc_exec = rc_comm.committed_exec_id.clone().unwrap();
    let rr = store
        .revert_commit(
            &world.into(),
            &"revcheck".into(),
            &rc_exec,
            Some("admin"),
            Some("2026-12-04T11:04:00Z"),
        )
        .unwrap();
    assert_eq!(rr.restored_head, rc_h0);
    let kept: Vec<ProposalRecord> = store
        .query_proposals(
            world,
            "revcheck",
            &ProposalQueryFilter {
                proposal_id: Some("prop-rev".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].status,
        ProposalStatus::Committed,
        "revert_commit must NOT erase :proposals audit ledger"
    );
    assert_eq!(kept[0].committed_exec_id.as_deref(), Some(rc_exec.as_str()));

    // T-03 & T-04 Priority Rules 2 & 3 on branch main (now at h2):
    // Create prop-stale, approve at h2, advance head to h3 -> lazy Stale -> Reverify refreshes base_head -> Re-approve -> Commit.
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-stale".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueS .\n",
                ),
                idempotency_key: None,
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T12:00:00Z".into()),
                created_by: None,
            },
        )
        .unwrap();
    store
        .apply_proposal_work(
            world,
            branch,
            "prop-stale",
            &work_verify_ok(&h2, "2026-12-04T12:01:00Z"),
        )
        .unwrap();
    store
        .decide_approve_or_reject(
            world,
            branch,
            "prop-stale",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T12:02:00Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: None,
            },
        )
        .unwrap();
    let h3 = advance_branch_head(
        &store,
        world,
        branch,
        &h2,
        "adv-before-stale",
        "urn:test:p22b:adv2",
    );
    // Read-only query with anchored_at sees Stale lazily!
    let projected_stale = store
        .query_proposals(
            world,
            branch,
            &ProposalQueryFilter {
                proposal_id: Some("prop-stale".into()),
                anchored_at: Some("2026-12-04T12:03:00Z".into()),
                status: Some(ProposalStatus::Stale),
            },
        )
        .unwrap();
    assert_eq!(projected_stale.len(), 1);
    assert_eq!(projected_stale[0].status, ProposalStatus::Stale);

    // Attempt commit while stale -> 409 ProposalStale + persists Stale.
    let stale_err = store.commit_proposal(
        world,
        branch,
        "prop-stale",
        &ProposalDecideRequest {
            action: ProposalDecideAction::Commit,
            anchored_at: Some("2026-12-04T12:03:00Z".into()),
            decided_by: Some("admin".into()),
            reason: None,
            idempotency_key: None,
        },
        &h2,
        &WorldDelta::default(),
        &StepReceiptMeta {
            operation_id: "stale-commit".into(),
            actor: Some("admin".into()),
            cause: "stale".into(),
        },
    );
    assert!(matches!(stale_err, Err(SpiError::ProposalStale { .. })));

    // Reverify refreshes base_head to h3 & moves Stale -> Verified.
    let reverified = store
        .apply_proposal_work(
            world,
            branch,
            "prop-stale",
            &ProposalWorkUpdate {
                action: ProposalWorkAction::Reverify,
                anchored_at: "2026-12-04T12:04:00Z".into(),
                actor: Some("writer".into()),
                observed_base_head: h3.clone(),
                verified_ok: true,
                diagnostics: Vec::new(),
                rehearsal_summary: None,
            },
        )
        .unwrap();
    assert_eq!(reverified.status, ProposalStatus::Verified);
    assert_eq!(reverified.base_head, h3);

    // Rule 2 (`Expired > Stale`): when BOTH head drifted AND anchored_at >= expires_at, Expired wins over Stale!
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-exp-vs-stale".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueE .\n",
                ),
                idempotency_key: None,
                ttl_seconds: Some(60),
                anchored_at: Some("2026-12-04T12:05:00Z".into()),
                created_by: None,
            },
        )
        .unwrap();
    let h4 = advance_branch_head(
        &store,
        world,
        branch,
        &h3,
        "adv-exp-stale",
        "urn:test:p22b:adv3",
    );
    let lazy_exp = store
        .query_proposals(
            world,
            branch,
            &ProposalQueryFilter {
                proposal_id: Some("prop-exp-vs-stale".into()),
                anchored_at: Some("2026-12-04T12:06:00Z".into()),
                status: None,
            },
        )
        .unwrap();
    assert_eq!(
        lazy_exp[0].status,
        ProposalStatus::Expired,
        "Expired must take precedence over Stale"
    );
    let exp_err = store.apply_proposal_work(
        world,
        branch,
        "prop-exp-vs-stale",
        &work_verify_ok(&h4, "2026-12-04T12:06:00Z"),
    );
    assert!(matches!(exp_err, Err(SpiError::ProposalExpired { .. })));

    // Terminal states (Committed, Expired, Rejected) reject Reverify / Approve / Reject / Commit.
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-rej".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:clueR .\n",
                ),
                idempotency_key: None,
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T12:07:00Z".into()),
                created_by: None,
            },
        )
        .unwrap();
    let rej = store
        .decide_approve_or_reject(
            world,
            branch,
            "prop-rej",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Reject,
                anchored_at: Some("2026-12-04T12:08:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("no spoilers".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    assert_eq!(rej.status, ProposalStatus::Rejected);
    for terminal_id in ["prop-alpha", "prop-exp-vs-stale", "prop-rej"] {
        let rev_attempt = store.apply_proposal_work(
            world,
            branch,
            terminal_id,
            &ProposalWorkUpdate {
                action: ProposalWorkAction::Reverify,
                anchored_at: "2026-12-04T12:09:00Z".into(),
                actor: None,
                observed_base_head: h4.clone(),
                verified_ok: true,
                diagnostics: Vec::new(),
                rehearsal_summary: None,
            },
        );
        assert!(
            rev_attempt.is_err(),
            "terminal proposal '{terminal_id}' must not resurrect via Reverify"
        );
    }
}

#[test]
fn t05_disk_dataset_cold_restart_preserves_proposals_losslessly() {
    let dir = tempdir().unwrap();
    let world = "diskprop";
    let branch = "main";
    let base_head = {
        let ds = Arc::new(DiskDataset::open(dir.path(), 4).unwrap());
        let store = RdfWorldStore::new(ds);
        let h0 = store
            .init_branch_from_turtle(world, branch, seed_ttl(), Some(MechanismBundle::default()))
            .unwrap();
        store
            .submit_proposal(
                world,
                branch,
                &ProposalSubmitRequest {
                    proposal_id: Some("prop-disk-1".into()),
                    payload: simple_stage_payload(
                        "@prefix ex: <urn:test:p22b:> .\nex:alice ex:found ex:diskClue .\n",
                    ),
                    idempotency_key: Some("disk-idem-1".into()),
                    ttl_seconds: Some(7200),
                    anchored_at: Some("2026-12-04T08:00:00Z".into()),
                    created_by: Some("alice".into()),
                },
            )
            .unwrap();
        store
            .apply_proposal_work(
                world,
                branch,
                "prop-disk-1",
                &work_verify_ok(&h0, "2026-12-04T08:01:00Z"),
            )
            .unwrap();
        h0
    };

    // Reopen on disk in a brand-new store instance.
    let ds2 = Arc::new(DiskDataset::open(dir.path(), 4).unwrap());
    let store2 = RdfWorldStore::new(ds2);
    let recs = store2
        .query_proposals(
            world,
            branch,
            &ProposalQueryFilter {
                proposal_id: Some("prop-disk-1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(recs.len(), 1);
    let rec = &recs[0];
    assert_eq!(rec.status, ProposalStatus::Verified);
    assert_eq!(rec.base_head, base_head);
    assert_eq!(rec.idempotency_key.as_deref(), Some("disk-idem-1"));
    assert_eq!(rec.ttl_seconds, 7200);
    assert_eq!(rec.expires_at, "2026-12-04T10:00:00Z");
    assert_eq!(rec.created_by.as_deref(), Some("alice"));
}

#[test]
fn t03_rdf_apply_delta_and_commit_cas_reject_empty_or_duplicate_event_id_atomically() {
    use rena_world_spi::CommittedEvent;
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    let world = "wrdfev".to_string();
    let branch = "main".to_string();
    let h0 = store
        .init_branch_from_turtle(
            &world,
            &branch,
            seed_ttl(),
            Some(MechanismBundle::default()),
        )
        .unwrap();

    let mk_ev = |id: &str| CommittedEvent {
        event_id: id.into(),
        kind: "action:Channel".into(),
        time: 0.0,
        target_entity: "urn:test:p22b:alice".into(),
        ..Default::default()
    };
    let d1 = WorldDelta {
        world_id: world.clone(),
        branch_id: branch.clone(),
        quad_inserts: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:test:p22b:alice")),
            NamedNode::new("urn:test:p22b:mark"),
            Term::NamedNode(NamedNode::new("urn:test:p22b:one")),
        )],
        events: vec![mk_ev("act:Channel:0")],
        ..Default::default()
    };
    let h1 = store
        .commit_cas(
            &h0,
            &d1,
            &StepReceiptMeta {
                operation_id: "rdf-ev-1".into(),
                actor: None,
                cause: "ok".into(),
            },
        )
        .unwrap()
        .new_head;

    for (label, evs) in [
        ("dup-existing", vec![mk_ev("act:Channel:0")]),
        ("empty-id", vec![mk_ev("  ")]),
        (
            "intra-dup",
            vec![
                mk_ev("act:Channel:0.s000002"),
                mk_ev("act:Channel:0.s000002"),
            ],
        ),
    ] {
        let bad = WorldDelta {
            world_id: world.clone(),
            branch_id: branch.clone(),
            new_time: Some(5.0),
            quad_inserts: vec![Quad::triple(
                Term::NamedNode(NamedNode::new("urn:test:p22b:alice")),
                NamedNode::new("urn:test:p22b:poison"),
                Term::NamedNode(NamedNode::new("urn:test:p22b:bad")),
            )],
            events: evs,
            ..Default::default()
        };
        let err = store
            .commit_cas(
                &h1,
                &bad,
                &StepReceiptMeta {
                    operation_id: label.into(),
                    actor: None,
                    cause: label.into(),
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, SpiError::PolicyError(_)),
            "case {label} expected PolicyError, got {err:?}"
        );
        let snap = store.snapshot(&world, &branch).unwrap();
        let meta = store.branch_metadata(&world, &branch).unwrap();
        assert_eq!(meta.head_digest, h1);
        assert_eq!(snap.head_digest(), &h1);
        assert_eq!(snap.current_time(), 0.0);
        assert_eq!(snap.events().len(), 1);
    }
}
