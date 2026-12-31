//! Atomic `CommitChassis` bridge recording multi-graph net editsets and branch-isolated reverts (`WP-P2-1`).

use rena_action::chassis::CommitChassis;
use rena_action::edit::EditSource;
use rena_action::error::ActionError;
use rena_action::executor::ActionContext;
use rena_action::revert::read_audit;
use rena_action::vocab::{rena as rena_vocab, T_REVERT_ACTION};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, StorageError, WriteTx};
use rena_world_spi::{SpiError, SpiResult};

/// Forwarding `WriteTx` wrapper capturing every `(is_insert, Quad)` operation inside a single CAS tx.
pub(crate) struct RecordingTx<'a, G: Graph> {
    graph: &'a G,
    inner: &'a mut dyn WriteTx,
    pub ops: Vec<(bool, Quad)>,
}

impl<'a, G: Graph> RecordingTx<'a, G> {
    pub(crate) fn new(graph: &'a G, inner: &'a mut dyn WriteTx) -> Self {
        Self {
            graph,
            inner,
            ops: Vec::new(),
        }
    }
}

impl<G: Graph> WriteTx for RecordingTx<'_, G> {
    fn create_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        self.inner.create_graph(graph)
    }

    fn drop_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        for q in self.graph.quads_in_graph(graph, None, None, None) {
            self.ops.push((false, q));
        }
        self.inner.drop_graph(graph)
    }

    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.ops.push((true, quad.clone()));
        self.inner.insert(quad)
    }

    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.ops.push((false, quad.clone()));
        self.inner.remove(quad)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

fn branch_commit_action_iri(world: &str, branch: &str) -> NamedNode {
    NamedNode::new(format!("urn:rena:world:{world}:branch:{branch}:commit"))
}

fn build_action_context(actor: Option<&str>) -> ActionContext {
    ActionContext {
        submitted_by: actor.map(|a| Term::NamedNode(NamedNode::new(a))),
        ..ActionContext::default()
    }
}

fn map_action_err(err: ActionError) -> SpiError {
    match err {
        ActionError::AuditEntryNotFound(msg) => SpiError::NotFound(msg),
        ActionError::RevertConflict { .. } => SpiError::RevertConflict(err.to_string()),
        other => SpiError::Storage(other.to_string()),
    }
}

/// Computes the strict net-editset against pre-commit graph `g` and writes `urn:rena:sys:audit` inside `tx`.
pub(crate) fn finalize_branch_commit_with_chassis<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    raw_ops: &[(bool, Quad)],
    actor: Option<&str>,
    anchored_at: Option<&str>,
) -> SpiResult<String> {
    let source = EditSource::Function(format!("world_commit:{world}:{branch}"));
    let net_edits = CommitChassis::compute_net_editset_from_ops(g, raw_ops, source);
    let action_iri = branch_commit_action_iri(world, branch);
    let cx = build_action_context(actor);
    let receipt =
        CommitChassis::record_net_audit_in_tx(tx, &action_iri, 1, &cx, &net_edits, anchored_at)
            .map_err(map_action_err)?;
    Ok(receipt.exec_id.0)
}

/// Validates branch isolation and atomically reverts `exec_id` inside caller's CAS-guarded `WriteTx`.
pub(crate) fn revert_branch_commit_tx<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    exec_id: &str,
    actor: Option<&str>,
    anchored_at: Option<&str>,
) -> SpiResult<String> {
    if exec_id.trim().is_empty() {
        return Err(SpiError::ParseError("exec_id must be non-empty".into()));
    }
    let exec_node = NamedNode::new(exec_id);
    let entry = read_audit(g, &exec_node).map_err(map_action_err)?;
    let expected_action = branch_commit_action_iri(world, branch);
    let revert_action = rena_vocab(T_REVERT_ACTION);
    let branch_prefix = format!("urn:rena:world:{world}:branch:{branch}:");
    let foreign_quad = entry.after.iter().chain(entry.before.iter()).find(|q| {
        !q.g.as_ref()
            .is_some_and(|gn| gn.0.starts_with(&branch_prefix))
    });
    let touches_branch_quads = !entry.after.is_empty() || !entry.before.is_empty();
    let allowed_action = entry.action_type == expected_action
        || (entry.action_type == revert_action && touches_branch_quads);
    if !allowed_action || foreign_quad.is_some() {
        return Err(SpiError::PolicyError(format!(
            "exec_id '{exec_id}' does not belong exclusively to branch {world}/{branch}"
        )));
    }
    let cx = build_action_context(actor);
    let (_audit, receipt) =
        CommitChassis::revert_in_tx(g, tx, &exec_node, &cx, anchored_at).map_err(map_action_err)?;
    Ok(receipt.exec_id.0)
}
