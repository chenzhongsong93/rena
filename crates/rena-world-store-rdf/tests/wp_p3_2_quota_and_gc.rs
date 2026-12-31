use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::MemoryDataset;
use rena_world_spi::{
    BranchGcRequest, BranchQuotaPolicy, PerspectiveSpec, ProposalDecideAction,
    ProposalDecideRequest, ProposalPayload, ProposalQueryFilter, ProposalStatus,
    ProposalSubmitRequest, ProposalWorkAction, SpiError, StepReceiptMeta, WorldDelta, WorldStore,
    DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH, DEFAULT_MAX_BRANCHES_PER_DATASET,
    DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES,
};
use rena_world_store_rdf::{DynRdfProposalExt, ProposalWorkUpdate, RdfWorldStore};
use std::collections::BTreeMap;
use std::sync::Arc;

fn seed_ttl() -> &'static [u8] {
    br#"@prefix ex: <urn:test:quota:> .
ex:alice a ex:Actor ; ex:role "investigator" .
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
    WorldDelta {
        world_id: world.to_string(),
        branch_id: branch.to_string(),
        quad_inserts: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:test:quota:alice")),
            NamedNode::new(pred),
            Term::NamedNode(NamedNode::new(obj)),
        )],
        ..Default::default()
    }
}

#[test]
fn wp_p3_2_default_quota_policy_and_zero_rejection() {
    let def = BranchQuotaPolicy::default();
    assert_eq!(
        def.max_branches_per_dataset,
        DEFAULT_MAX_BRANCHES_PER_DATASET
    );
    assert_eq!(DEFAULT_MAX_BRANCHES_PER_DATASET, 64);
    assert_eq!(
        def.max_active_proposals_per_branch,
        DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH
    );
    assert_eq!(DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH, 256);
    assert_eq!(def.max_payload_bytes, DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES);
    assert_eq!(DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES, 2 * 1024 * 1024);
    def.validate().expect("default quota valid");

    for bad in [
        BranchQuotaPolicy {
            max_branches_per_dataset: 0,
            ..def
        },
        BranchQuotaPolicy {
            max_active_proposals_per_branch: 0,
            ..def
        },
        BranchQuotaPolicy {
            max_payload_bytes: 0,
            ..def
        },
    ] {
        assert!(matches!(bad.validate(), Err(SpiError::PolicyError(_))));
    }
}

#[test]
fn wp_p3_2_branch_and_payload_quotas_prevent_dirty_writes() {
    let ds = Arc::new(MemoryDataset::new(1));
    let policy = BranchQuotaPolicy {
        max_branches_per_dataset: 2,
        max_active_proposals_per_branch: 4,
        max_payload_bytes: 256,
    };
    let store = RdfWorldStore::with_quota_policy(ds, policy).expect("valid quota");
    let world = "wquota";

    // Oversized turtle payload rejected before any branch graphs are created.
    let huge_ttl = format!("@prefix ex: <urn:test:quota:> .\n# {}\n", "x".repeat(300));
    let too_big = store.init_branch_from_turtle(world, "main", huge_ttl.as_bytes(), None);
    assert!(matches!(too_big, Err(SpiError::PayloadTooLarge(_))));
    assert!(store.list_branches(world).unwrap().is_empty());

    store
        .init_branch_from_turtle(world, "main", seed_ttl(), None)
        .unwrap();
    store
        .fork_branch(&world.to_string(), &"main".to_string(), &"b1".to_string())
        .unwrap();
    assert_eq!(store.list_branches(world).unwrap().len(), 2);

    // 3rd branch (via fork OR init) exceeds max_branches_per_dataset=2 without dirty graphs.
    let err_fork = store.fork_branch(&world.to_string(), &"main".to_string(), &"b2".to_string());
    assert!(matches!(err_fork, Err(SpiError::QuotaExceeded(_))));
    let err_init = store.init_branch_from_turtle(world, "b3", seed_ttl(), None);
    assert!(matches!(err_init, Err(SpiError::QuotaExceeded(_))));
    let names: Vec<String> = store
        .list_branches(world)
        .unwrap()
        .into_iter()
        .map(|b| b.branch_id)
        .collect();
    assert_eq!(names, vec!["b1".to_string(), "main".to_string()]);

    // Deleting a branch frees quota slot cleanly.
    store.delete_branch(world, "b1").unwrap();
    store
        .fork_branch(&world.to_string(), &"main".to_string(), &"b2".to_string())
        .unwrap();
    assert_eq!(store.list_branches(world).unwrap().len(), 2);
}

#[test]
fn wp_p3_2_proposal_quota_idempotency_and_deterministic_gc_isolation() {
    let ds = Arc::new(MemoryDataset::new(1));
    let policy = BranchQuotaPolicy {
        max_branches_per_dataset: 4,
        max_active_proposals_per_branch: 2,
        max_payload_bytes: 512,
    };
    let store = RdfWorldStore::with_quota_policy(ds, policy).expect("valid quota");
    let world = "wgc";
    let branch = "main";
    let h0 = store
        .init_branch_from_turtle(world, branch, seed_ttl(), None)
        .unwrap();

    // Sibling CoW fork that shares :state base must stay untouched by any GC on `main`.
    let sibling_head_before = store
        .fork_branch(&world.to_string(), &branch.to_string(), &"sib".to_string())
        .unwrap();

    // Oversized proposal payload -> PayloadTooLarge and zero :proposals writes.
    let giant_ttl = format!("@prefix ex: <urn:test:quota:> .\n# {}\n", "y".repeat(600));
    let err_big = store.submit_proposal(
        world,
        branch,
        &ProposalSubmitRequest {
            proposal_id: Some("p-big".into()),
            payload: simple_stage_payload(&giant_ttl),
            idempotency_key: Some("k-big".into()),
            ttl_seconds: Some(300),
            anchored_at: Some("2026-12-01T00:00:00Z".into()),
            created_by: Some("writer".into()),
        },
    );
    assert!(matches!(err_big, Err(SpiError::PayloadTooLarge(_))));
    assert!(store
        .query_proposals(world, branch, &ProposalQueryFilter::default())
        .unwrap()
        .is_empty());

    // Submit 2 active proposals (`p1` Draft ttl=60, `p2` Approved ttl=120).
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("p1".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"1\" .\n",
                ),
                idempotency_key: Some("idem-1".into()),
                ttl_seconds: Some(60),
                anchored_at: Some("2026-12-01T00:00:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("p2".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"2\" .\n",
                ),
                idempotency_key: Some("idem-2".into()),
                ttl_seconds: Some(120),
                anchored_at: Some("2026-12-01T00:00:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();

    // Idempotency replay MUST succeed even when active count == limit (2/2).
    let replay = store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("p1".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"1\" .\n",
                ),
                idempotency_key: Some("idem-1".into()),
                ttl_seconds: Some(60),
                anchored_at: Some("2026-12-01T00:00:10Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(replay.proposal_id, "p1");

    // 3rd distinct active proposal exceeds limit=2.
    let full_err = store.submit_proposal(
        world,
        branch,
        &ProposalSubmitRequest {
            proposal_id: Some("p3".into()),
            payload: simple_stage_payload(
                "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"3\" .\n",
            ),
            idempotency_key: Some("idem-3".into()),
            ttl_seconds: Some(600),
            anchored_at: Some("2026-12-01T00:00:20Z".into()),
            created_by: Some("writer".into()),
        },
    );
    assert!(matches!(full_err, Err(SpiError::QuotaExceeded(_))));

    // Verify/Approve & Commit p1 -> Committed does NOT count toward active quota!
    store
        .apply_proposal_work(
            world,
            branch,
            "p1",
            &ProposalWorkUpdate {
                action: ProposalWorkAction::Verify,
                anchored_at: "2026-12-01T00:00:25Z".into(),
                actor: Some("writer".into()),
                observed_base_head: h0.clone(),
                verified_ok: true,
                diagnostics: Vec::new(),
                rehearsal_summary: None,
            },
        )
        .unwrap();
    store
        .decide_approve_or_reject(
            world,
            branch,
            "p1",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-01T00:00:30Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: None,
            },
        )
        .unwrap();
    let p1_committed = store
        .commit_proposal(
            world,
            branch,
            "p1",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-01T00:00:35Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: Some("commit-1".into()),
            },
            &h0,
            &single_triple_delta(world, branch, "urn:test:quota:noted", "urn:test:quota:n1"),
            &StepReceiptMeta {
                operation_id: "commit-1".into(),
                actor: Some("admin".into()),
                cause: "test".into(),
            },
        )
        .unwrap();
    assert_eq!(p1_committed.status, ProposalStatus::Committed);

    // Submit `p3` (ttl=600) and `p4` rejected -> Rejected does not consume active quota.
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("p3".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"3\" .\n",
                ),
                idempotency_key: Some("idem-3".into()),
                ttl_seconds: Some(600),
                anchored_at: Some("2026-12-01T00:00:40Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    // Temporarily raise limit to add p4, reject it, then restore limit=2.
    store
        .set_quota_policy(BranchQuotaPolicy {
            max_active_proposals_per_branch: 3,
            ..policy
        })
        .unwrap();
    store
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("p4-rej".into()),
                payload: simple_stage_payload(
                    "@prefix ex: <urn:test:quota:> .\nex:alice ex:tag \"4\" .\n",
                ),
                idempotency_key: Some("idem-4".into()),
                ttl_seconds: Some(600),
                anchored_at: Some("2026-12-01T00:00:45Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    store
        .decide_approve_or_reject(
            world,
            branch,
            "p4-rej",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Reject,
                anchored_at: Some("2026-12-01T00:00:50Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("rejected".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    store.set_quota_policy(policy).unwrap();

    let head_before_gc = store
        .snapshot(&world.to_string(), &branch.to_string())
        .unwrap()
        .head_digest()
        .clone();

    // Dry-run GC at T+200s (`2026-12-01T00:03:20Z`): p2 expired (`00:02:00Z`), p4 rejected, p1 committed, p3 active.
    let dry = store
        .gc_branch_proposals(
            world,
            branch,
            &BranchGcRequest {
                anchored_at: Some("2026-12-01T00:03:20Z".into()),
                dry_run: true,
                purge_expired: true,
                purge_rejected: true,
            },
        )
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.transitioned_expired, 1);
    assert_eq!(dry.purged_expired, 1);
    assert_eq!(dry.purged_rejected, 1);
    assert_eq!(dry.preserved_committed, 1);
    assert_eq!(dry.remaining_active, 1);
    assert_eq!(
        store
            .query_proposals(world, branch, &ProposalQueryFilter::default())
            .unwrap()
            .len(),
        4,
        "dry_run must mutate nothing"
    );

    // Real GC mark-only (`purge_expired: false, purge_rejected: false`): p2 transitions to Expired & frees slot.
    let mark = store
        .gc_branch_proposals(
            world,
            branch,
            &BranchGcRequest {
                anchored_at: Some("2026-12-01T00:03:20Z".into()),
                dry_run: false,
                purge_expired: false,
                purge_rejected: false,
            },
        )
        .unwrap();
    assert!(!mark.dry_run);
    assert_eq!(mark.transitioned_expired, 1);
    assert_eq!(mark.purged_expired, 0);
    assert_eq!(mark.total_after, 4);
    let rows_after_mark = store
        .query_proposals(world, branch, &ProposalQueryFilter::default())
        .unwrap();
    assert_eq!(
        rows_after_mark
            .iter()
            .find(|r| r.proposal_id == "p2")
            .unwrap()
            .status,
        ProposalStatus::Expired
    );

    // Real GC purge (`purge_expired: true, purge_rejected: true`): purges p2 & p4-rej while preserving Committed p1 & Draft p3.
    let purge = store
        .gc_branch_proposals(
            world,
            branch,
            &BranchGcRequest {
                anchored_at: Some("2026-12-01T00:03:20Z".into()),
                dry_run: false,
                purge_expired: true,
                purge_rejected: true,
            },
        )
        .unwrap();
    assert_eq!(purge.purged_expired, 1);
    assert_eq!(purge.purged_rejected, 1);
    assert_eq!(purge.preserved_committed, 1);
    assert_eq!(purge.remaining_active, 1);
    assert_eq!(purge.total_after, 2);

    let remaining_ids: Vec<String> = store
        .query_proposals(world, branch, &ProposalQueryFilter::default())
        .unwrap()
        .into_iter()
        .map(|r| r.proposal_id)
        .collect();
    assert_eq!(remaining_ids, vec!["p1".to_string(), "p3".to_string()]);

    // Branch head, committed state, and sibling CoW fork MUST remain identical across GC.
    assert_eq!(
        store
            .snapshot(&world.to_string(), &branch.to_string())
            .unwrap()
            .head_digest(),
        &head_before_gc
    );
    assert_eq!(
        store
            .snapshot(&world.to_string(), &"sib".to_string())
            .unwrap()
            .head_digest(),
        &sibling_head_before
    );
}
