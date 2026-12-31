//! TDD suite for WP-P2-1 CommitChassis, named-graph rena:quadEdit/quadBefore,
//! anchored timestamps, net-diff disjointness, and DiskDataset cold reopen revert.

use rena_action::audit::{audit_quads_at, fresh_exec_id};
use rena_action::chassis::CommitChassis;
use rena_action::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use rena_action::error::ActionError;
use rena_action::executor::{ActionContext, ExecStatus};
use rena_action::revert::{check_chain_consistency, read_audit};
use rena_action::vocab;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::shape::xsd_nn;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const EX: &str = "https://ex.dev/p2-1/";
const G_STATE: &str = "urn:rena:world:w1:branch:b1:state";
const G_META: &str = "urn:rena:world:w1:branch:b1:meta";
const G_SCHEMA: &str = "urn:rena:world:w1:branch:b1:schema";
const G_EVENTS: &str = "urn:rena:world:w1:branch:b1:events";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rena_act_p2_1_{tag}_{}_{}_{}",
            std::process::id(),
            nanos,
            seq
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(&format!("{EX}{local}")))
}

fn lit_str(v: &str) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn cx() -> ActionContext {
    ActionContext {
        tenant: 1,
        submitted_by: Some(iri("user/director")),
    }
}

fn q_named(g: &str, s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: Some(nn(g)),
        s: iri(s),
        p: nn(&format!("{EX}{p}")),
        o: lit_str(o),
    }
}

fn q_default(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(iri(s), nn(&format!("{EX}{p}")), lit_str(o))
}

type QuadKey = (Option<NamedNode>, Term, NamedNode, Term);

fn qkey(q: &Quad) -> QuadKey {
    (q.g.clone(), q.s.clone(), q.p.clone(), q.o.clone())
}

fn snapshot_all_quads<D: Dataset>(ds: &D, graphs: &[&str]) -> BTreeSet<QuadKey> {
    let g = ds.default_graph().expect("default graph");
    let mut set: BTreeSet<QuadKey> = g.quads(None, None, None).map(|q| qkey(&q)).collect();
    for gn in graphs {
        set.extend(
            g.quads_in_graph(&nn(gn), None, None, None)
                .map(|q| qkey(&q)),
        );
    }
    set
}

#[test]
fn act_p2_1_unnamed_preserves_act007_and_named_uses_nested_quad_edit() {
    let exec_id = fresh_exec_id();
    let mut es = EditSet::new();
    let prov = EditProvenance {
        source: EditSource::Function("test:chassis".into()),
        params: vec![],
    };
    es.push(
        QuadEdit::Delete(q_default("hero", "hp", "10")),
        prov.clone(),
    );
    es.push(
        QuadEdit::Insert(q_default("hero", "hp", "20")),
        prov.clone(),
    );
    es.push(
        QuadEdit::Delete(q_named(G_STATE, "hero", "loc", "camp")),
        prov.clone(),
    );
    es.push(QuadEdit::Insert(q_named(G_META, "meta", "rev", "2")), prov);

    let audit = audit_quads_at(
        &exec_id,
        &vocab::rena(vocab::T_WORLD_COMMIT),
        1,
        &cx(),
        &[],
        &es,
        &ExecStatus::Committed,
        None,
        Some("2026-12-04T00:00:00Z"),
    );

    assert!(audit.iter().any(|q| {
        q.p == vocab::rena(vocab::P_BEFORE)
            && matches!(&q.o, Term::Triple(tt) if tt.p == nn(&format!("{EX}hp")))
    }));
    assert!(audit.iter().any(|q| {
        q.p == vocab::rena(vocab::P_EDIT)
            && matches!(&q.o, Term::Triple(tt) if tt.p == nn(&format!("{EX}hp")))
    }));
    assert!(audit.iter().any(|q| {
        q.p == vocab::rena(vocab::P_QUAD_BEFORE)
            && matches!(&q.o, Term::Triple(outer)
                if outer.s() == &Term::NamedNode(nn(G_STATE))
                && outer.p == vocab::rena(vocab::P_ASSERTS)
                && matches!(outer.o(), Term::Triple(inner) if inner.p == nn(&format!("{EX}loc"))))
    }));
    assert!(audit.iter().any(|q| {
        q.p == vocab::rena(vocab::P_QUAD_EDIT)
            && matches!(&q.o, Term::Triple(outer)
                if outer.s() == &Term::NamedNode(nn(G_META))
                && outer.p == vocab::rena(vocab::P_ASSERTS)
                && matches!(outer.o(), Term::Triple(inner) if inner.p == nn(&format!("{EX}rev"))))
    }));
}

#[test]
fn act_p2_1_multi_named_graph_atomic_commit_revert_and_conflict_409() {
    let ds = MemoryDataset::new(1);
    let graphs = [G_STATE, G_META, G_SCHEMA, G_EVENTS];
    let seed_quads = vec![
        q_default("global", "title", "Guandu"),
        q_named(G_STATE, "army", "grain", "100"),
        q_named(G_META, "branch", "head", "h1"),
        q_named(G_SCHEMA, "rule1", "kind", "flow"),
        q_named(G_EVENTS, "snap1", "kind", "init"),
    ];
    {
        let mut tx = ds.begin_write().unwrap();
        for gn in graphs {
            let _ = tx.create_graph(&nn(gn));
        }
        for q in &seed_quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    let before_snap = snapshot_all_quads(&ds, &graphs);

    let raw_deletes = vec![
        q_default("global", "title", "Guandu"),
        q_named(G_STATE, "army", "grain", "100"),
        q_named(G_META, "branch", "head", "h1"),
    ];
    let raw_inserts = vec![
        q_default("global", "title", "Guandu-v2"),
        q_named(G_STATE, "army", "grain", "85"),
        q_named(G_META, "branch", "head", "h2"),
        q_named(G_SCHEMA, "rule1", "weight", "0.75"),
        q_named(G_EVENTS, "snap2", "kind", "step"),
    ];
    let receipt = CommitChassis::commit_edits(
        &ds,
        &vocab::rena(vocab::T_WORLD_COMMIT),
        1,
        &cx(),
        &raw_deletes,
        &raw_inserts,
        EditSource::Function("wp_p2_1:step".into()),
        Some("2026-12-04T01:02:03Z"),
    )
    .expect("commit_edits succeeds");
    assert_eq!(receipt.status, ExecStatus::Committed);

    let after_snap = snapshot_all_quads(&ds, &graphs);
    assert_ne!(after_snap, before_snap);
    assert!(after_snap.contains(&qkey(&q_named(G_SCHEMA, "rule1", "weight", "0.75"))));
    assert!(after_snap.contains(&qkey(&q_named(G_EVENTS, "snap2", "kind", "step"))));

    let revert_receipt =
        CommitChassis::revert(&ds, &receipt.exec_id, &cx(), Some("2026-12-04T01:03:00Z"))
            .expect("revert restores all 4 named graphs + default graph");
    assert_eq!(revert_receipt.status, ExecStatus::Committed);
    assert_eq!(snapshot_all_quads(&ds, &graphs), before_snap);

    // Commit again and tamper only G_SCHEMA -> revert must return RevertConflict & keep all graphs untouched.
    let receipt2 = CommitChassis::commit_edits(
        &ds,
        &vocab::rena(vocab::T_WORLD_COMMIT),
        1,
        &cx(),
        &[],
        &[q_named(G_SCHEMA, "rule2", "kind", "thresh")],
        EditSource::Function("wp_p2_1:patch".into()),
        Some("2026-12-04T01:04:00Z"),
    )
    .unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&q_named(G_SCHEMA, "rule2", "kind", "thresh"))
            .unwrap();
        tx.commit().unwrap();
    }
    let tampered_snap = snapshot_all_quads(&ds, &graphs);
    let err = CommitChassis::revert(&ds, &receipt2.exec_id, &cx(), None)
        .expect_err("tampered named graph must fail revert with RevertConflict");
    assert!(
        matches!(err, ActionError::RevertConflict { ref conflicts } if conflicts.contains(&q_named(G_SCHEMA, "rule2", "kind", "thresh"))),
        "unexpected error: {err:?}"
    );
    assert_eq!(snapshot_all_quads(&ds, &graphs), tampered_snap);
}

#[test]
fn act_p2_1_net_diff_eliminates_redundant_self_conflict() {
    let ds = MemoryDataset::new(1);
    let graphs = [G_STATE, G_META];
    {
        let mut tx = ds.begin_write().unwrap();
        let _ = tx.create_graph(&nn(G_META));
        let _ = tx.create_graph(&nn(G_STATE));
        tx.insert(&q_named(G_META, "branch", "head", "h1")).unwrap();
        tx.insert(&q_named(G_STATE, "camp", "morale", "50"))
            .unwrap();
        tx.commit().unwrap();
    }
    let before = snapshot_all_quads(&ds, &graphs);

    // Redundant raw ops: delete missing + delete-then-reinsert identical + insert existing
    let raw_deletes = vec![
        q_named(G_META, "branch", "missing", "nope"),
        q_named(G_META, "branch", "head", "h1"),
        q_named(G_STATE, "camp", "morale", "50"),
    ];
    let raw_inserts = vec![
        q_named(G_META, "branch", "head", "h1"), // unchanged re-insert!
        q_named(G_STATE, "camp", "morale", "50"), // unchanged re-insert!
        q_named(G_STATE, "camp", "morale", "65"), // genuine insert
    ];

    let receipt = CommitChassis::commit_edits(
        &ds,
        &vocab::rena(vocab::T_WORLD_COMMIT),
        1,
        &cx(),
        &raw_deletes,
        &raw_inserts,
        EditSource::Function("wp_p2_1:net".into()),
        Some("2026-12-04T02:00:00Z"),
    )
    .unwrap();

    let g = ds.default_graph().unwrap();
    let entry = read_audit(&g, &receipt.exec_id).unwrap();
    let before_set: BTreeSet<QuadKey> = entry.before.iter().map(qkey).collect();
    let after_set: BTreeSet<QuadKey> = entry.after.iter().map(qkey).collect();
    assert!(
        before_set.is_disjoint(&after_set),
        "net_before and net_after must be disjoint: before={before_set:?}, after={after_set:?}"
    );
    assert_eq!(entry.after, vec![q_named(G_STATE, "camp", "morale", "65")]);
    assert!(entry.before.is_empty());
    check_chain_consistency(&g, &entry).expect("no self conflict");

    CommitChassis::revert(&ds, &receipt.exec_id, &cx(), None).unwrap();
    assert_eq!(snapshot_all_quads(&ds, &graphs), before);
}

#[test]
fn act_p2_1_anchored_timestamp_determinism() {
    let ds = MemoryDataset::new(1);
    let r = CommitChassis::commit_edits(
        &ds,
        &vocab::rena(vocab::T_WORLD_COMMIT),
        1,
        &cx(),
        &[],
        &[q_named(G_STATE, "s", "p", "1")],
        EditSource::Function("wp_p2_1:time".into()),
        Some("2026-12-04T12:34:56Z"),
    )
    .unwrap();
    let g = ds.default_graph().unwrap();
    let aq: Vec<Quad> = g
        .quads_in_graph(
            &nn(vocab::AUDIT_GRAPH),
            Some(&Term::NamedNode(r.exec_id)),
            Some(&vocab::rena(vocab::P_SUBMITTED_AT)),
            None,
        )
        .collect();
    assert_eq!(aq.len(), 1);
    assert_eq!(
        aq[0].o,
        Term::Literal(Literal {
            lexical: "2026-12-04T12:34:56Z".into(),
            datatype: Some(xsd_nn("dateTime")),
            lang: None,
            dir: None,
        })
    );
}

#[test]
fn act_p2_1_disk_dataset_cold_reopen_named_graph_revert() {
    let dir = TempDirGuard::new("disk");
    let graphs = [G_STATE, G_META, G_SCHEMA, G_EVENTS];
    let exec_id;
    let before_snap;
    {
        let ds = DiskDataset::open(&dir.0, 1).unwrap();
        {
            let mut tx = ds.begin_write().unwrap();
            for gn in graphs {
                tx.create_graph(&nn(gn)).unwrap();
            }
            tx.insert(&q_named(G_STATE, "n1", "val", "10")).unwrap();
            tx.insert(&q_named(G_META, "m1", "head", "h0")).unwrap();
            tx.commit().unwrap();
        }
        before_snap = snapshot_all_quads(&ds, &graphs);

        let receipt = CommitChassis::commit_edits(
            &ds,
            &vocab::rena(vocab::T_WORLD_COMMIT),
            1,
            &cx(),
            &[
                q_named(G_STATE, "n1", "val", "10"),
                q_named(G_META, "m1", "head", "h0"),
            ],
            &[
                q_named(G_STATE, "n1", "val", "20"),
                q_named(G_META, "m1", "head", "h1"),
                q_named(G_SCHEMA, "s1", "kind", "flow"),
                q_named(G_EVENTS, "e1", "kind", "step"),
            ],
            EditSource::Function("wp_p2_1:disk".into()),
            Some("2026-12-04T03:00:00Z"),
        )
        .unwrap();
        exec_id = receipt.exec_id;
        ds.checkpoint().unwrap();
    }

    // Cold reopen: verify nested Term::Triple survived and revert across all 4 graphs works.
    {
        let ds = DiskDataset::open(&dir.0, 1).unwrap();
        let g = ds.default_graph().unwrap();
        let entry = read_audit(&g, &exec_id).expect("read nested audit after cold reopen");
        assert_eq!(entry.before.len(), 2);
        assert_eq!(entry.after.len(), 4);
        CommitChassis::revert(&ds, &exec_id, &cx(), Some("2026-12-04T03:01:00Z")).unwrap();
        ds.checkpoint().unwrap();
    }

    // Second cold reopen: verify exact restoration.
    {
        let ds = DiskDataset::open(&dir.0, 1).unwrap();
        assert_eq!(snapshot_all_quads(&ds, &graphs), before_snap);
    }
}
