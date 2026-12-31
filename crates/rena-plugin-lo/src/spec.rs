//! `lo/v1` GVR 资源与 Wave 2-3 / CEVS-Lite 操作路由规格声明。

use rena_plugin_spi::{ApiOp, HttpVerb, OperationSpec, ResourceScope, ResourceSpec};

pub const OP_SCHEMA_PUT: &str = "lo.v1.schema.put";
pub const OP_SCHEMA_PATCH: &str = "lo.v1.schema.patch";
pub const OP_SCHEMA_GET: &str = "lo.v1.schema.get";
pub const OP_AWAKEN_POST: &str = "lo.v1.awaken.post";
pub const OP_RIPPLE_POST: &str = "lo.v1.ripple.post";
pub const OP_VERIFY_POST: &str = "lo.v1.verify.post";
pub const OP_FEED_GET: &str = "lo.v1.feed.get";
pub const OP_REFS_LIST: &str = "lo.v1.refs.list";
pub const OP_REFS_GET: &str = "lo.v1.refs.get";
pub const OP_REFS_DELETE: &str = "lo.v1.refs.delete";
pub const OP_REFS_FORK: &str = "lo.v1.refs.fork";
pub const OP_REFS_MERGE: &str = "lo.v1.refs.merge";
pub const OP_REFS_REVERT: &str = "lo.v1.refs.revert";
pub const OP_REFS_PROMOTE: &str = "lo.v1.refs.promote";
pub const OP_REFS_RECONCILE: &str = "lo.v1.refs.reconcile";
pub const OP_REFS_SPARQL: &str = "lo.v1.refs.sparql";
pub const OP_REFS_SPARQL_GET: &str = "lo.v1.refs.sparql.get";
pub const OP_COMMIT_POST: &str = "lo.v1.commit.post";
pub const OP_ADMIN_QUOTA_GET: &str = "lo.v1.admin.quota.get";
pub const OP_ADMIN_QUOTA_PUT: &str = "lo.v1.admin.quota.put";
pub const OP_ADMIN_GC_POST: &str = "lo.v1.admin.gc.post";
pub const OP_ADMIN_MARKINGS_GET: &str = "lo.v1.admin.markings.get";
pub const OP_ADMIN_MARKINGS_PUT: &str = "lo.v1.admin.markings.put";
pub const OP_ADMIN_MARKINGS_PATCH: &str = "lo.v1.admin.markings.patch";
pub const OP_MCP_ADMIN_MARKINGS: &str = "lo.v1.mcp.lo_admin_markings";

pub const OP_MCP_SCHEMA: &str = "lo.v1.mcp.lo_schema";
pub const OP_MCP_AWAKEN: &str = "lo.v1.mcp.lo_awaken";
pub const OP_MCP_RIPPLE: &str = "lo.v1.mcp.lo_ripple";
pub const OP_MCP_REFS: &str = "lo.v1.mcp.lo_refs";
pub const OP_MCP_COMMIT: &str = "lo.v1.mcp.lo_commit";
pub const OP_MCP_RECONCILE: &str = "lo.v1.mcp.lo_reconcile";
pub const OP_MCP_FEED: &str = "lo.v1.mcp.lo_feed";
pub const OP_SOLVERS_LIST: &str = "lo.v1.solvers.list";
pub const OP_EVOLVE_POST: &str = "lo.v1.evolve.post";
pub const OP_MCP_EVOLVE: &str = "lo.v1.mcp.lo_evolve";
pub const OP_BOTTLENECK_POST: &str = "lo.v1.bottleneck.post";
pub const OP_EXPLORER_SIMULATE: &str = "lo.v1.explorer.simulate";
pub const OP_MCP_BOTTLENECK: &str = "lo.v1.mcp.lo_bottleneck";
pub const OP_MCP_EXPLORER_SIMULATE: &str = "lo.v1.mcp.lo_explorer_simulate";
pub const OP_MCP_VERIFY: &str = "lo.v1.mcp.lo_verify";
pub const OP_LEDGER_GET: &str = "lo.v1.ledger.get";
pub const OP_LEDGER_RECEIPTS_POST: &str = "lo.v1.ledger.receipts.post";
pub const OP_LEDGER_RECONCILE: &str = "lo.v1.ledger.reconcile";
pub const OP_LEDGER_RECEIPT_RECONCILE: &str = "lo.v1.ledger.receipt.reconcile";
pub const OP_PROPOSALS_EPOCH_LIST: &str = "lo.v1.proposals.epoch.list";
pub const OP_PROPOSALS_EPOCH_GET: &str = "lo.v1.proposals.epoch.get";
pub const OP_PROPOSALS_EPOCH_POST: &str = "lo.v1.proposals.epoch.post";
pub const OP_PROPOSALS_EPOCH_HOLDOUT: &str = "lo.v1.proposals.epoch.holdout";
pub const OP_PROPOSALS_EPOCH_APPROVE: &str = "lo.v1.proposals.epoch.approve";
pub const OP_PROPOSALS_EPOCH_REJECT: &str = "lo.v1.proposals.epoch.reject";
pub const OP_MCP_LEDGER: &str = "lo.v1.mcp.lo_ledger";
pub const OP_MCP_EPOCH_PROPOSAL: &str = "lo.v1.mcp.lo_epoch_proposal";

fn op(
    id: &str,
    resource: &str,
    http_method: HttpVerb,
    path_template: &str,
    acl_op: ApiOp,
    summary: &str,
) -> OperationSpec {
    OperationSpec {
        id: id.into(),
        resource: resource.into(),
        http_method,
        path_template: path_template.into(),
        op: acl_op,
        summary: summary.into(),
        mcp_tool: None,
    }
}

fn res(
    name: &str,
    singular: &str,
    summary: &str,
    subresources: &[&str],
    operations: Vec<OperationSpec>,
) -> ResourceSpec {
    ResourceSpec {
        name: name.into(),
        singular: singular.into(),
        scope: ResourceScope::Both,
        summary: summary.into(),
        subresources: subresources.iter().map(|s| (*s).into()).collect(),
        operations,
    }
}

/// 声明 `lo/v1` 全部 HTTP 资源与 AIP-136 自定义动作路由
pub fn lo_resources() -> Vec<ResourceSpec> {
    vec![
        res(
            "schema",
            "schema",
            "Living Ontology v2 immutable schema epoch & authority lifecycle",
            &[],
            vec![
                op(OP_SCHEMA_PUT, "schema", HttpVerb::Put, "/schema", ApiOp::Admin, "Publish a new immutable Living Ontology schema epoch (full replacement)"),
                op(OP_SCHEMA_PATCH, "schema", HttpVerb::Patch, "/schema", ApiOp::Admin, "Publish a new immutable Living Ontology schema epoch merged from the active epoch"),
                op(OP_SCHEMA_GET, "schema", HttpVerb::Get, "/schema", ApiOp::Read, "Inspect active or historical Living Ontology schema epoch with format negotiation"),
            ],
        ),
        res(
            "awaken",
            "awaken",
            "Unified blindfolded epistemic, SRL ProofPath, and dual-focus PPR query",
            &[],
            vec![op(OP_AWAKEN_POST, "awaken", HttpVerb::Post, "/awaken", ApiOp::Read, "Evaluate epistemic views, SRL rules, signals, convergences, and PPR bridges")],
        ),
        res(
            "ripple",
            "ripple",
            "OP6 isolated CoW wind-tunnel rehearsal for multiple candidate deltas",
            &[],
            vec![op(OP_RIPPLE_POST, "ripple", HttpVerb::Post, "/ripple", ApiOp::Read, "Dry-run candidate deltas with structural clustering and Pareto frontier")],
        ),
        res(
            "solvers",
            "solver",
            "Deterministic solver capability discovery registry",
            &[],
            vec![op(
                OP_SOLVERS_LIST,
                "solvers",
                HttpVerb::Get,
                "/solvers",
                ApiOp::Read,
                "List registered deterministic discrete and continuous solvers",
            )],
        ),
        res(
            "evolve",
            "evolve",
            "Unified super-dense discrete and continuous hybrid evolution",
            &[],
            vec![op(
                OP_EVOLVE_POST,
                "evolve",
                HttpVerb::Post,
                "/evolve",
                ApiOp::Write,
                "Advance hybrid clock over discrete scheduled events and continuous ODE dynamics on a ref",
            )],
        ),
        res(
            "bottleneck",
            "bottleneck",
            "Deterministic MUS / Dominator Cut and 5-way BOUNDED_UNSAT diagnosis",
            &[],
            vec![op(
                OP_BOTTLENECK_POST,
                "bottleneck",
                HttpVerb::Post,
                "/bottleneck",
                ApiOp::Read,
                "Extract RLS pre-projected minimal conflict core and rena-explorer/1 outbound packet",
            )],
        ),
        res(
            "explorer",
            "explorer",
            "Pure synchronous rena-explorer/1 sandbox proposal simulator (Zero Direct Commit)",
            &[],
            vec![op(
                OP_EXPLORER_SIMULATE,
                "explorer",
                HttpVerb::Post,
                "/explorer:simulate",
                ApiOp::Read,
                "Validate an external explorer proposal through five firewall gates in a read-only overlay",
            )],
        ),
        res(
            "verify",
            "verify",
            "CEVS-Lite pure synchronous deterministic verification (anti-self-licensing, Pass-2 refutation, discrete C2, opponent info-set)",
            &[],
            vec![op(OP_VERIFY_POST, "verify", HttpVerb::Post, "/verify", ApiOp::Read, "Run stateless deterministic T-FINAL-08/09/10 verification checks")],
        ),
        res(
            "feed",
            "feed",
            "Strictly monotonic Living Ontology change feed including SPARQL updates",
            &[],
            vec![op(OP_FEED_GET, "feed", HttpVerb::Get, "/feed", ApiOp::Read, "Poll feed events since monotonic generation")],
        ),
        res(
            "refs",
            "ref",
            "Unified canonical, CoW branch, and TTL overlay ref management",
            &["fork", "merge", "revert", "promote", "reconcile", "sparql"],
            vec![
                op(OP_REFS_LIST, "refs", HttpVerb::Get, "/refs", ApiOp::Read, "List canonical, branch, and overlay refs"),
                op(OP_REFS_GET, "refs", HttpVerb::Get, "/refs/{ref}", ApiOp::Read, "Inspect ref metadata and ETag"),
                op(OP_REFS_DELETE, "refs", HttpVerb::Delete, "/refs/{ref}", ApiOp::Write, "Delete an overlay or branch ref"),
                op(OP_REFS_FORK, "refs", HttpVerb::Post, "/refs/{ref}:fork", ApiOp::Write, "Fork an overlay or CoW branch from a base ref"),
                op(OP_REFS_MERGE, "refs", HttpVerb::Post, "/refs/{ref}:merge", ApiOp::Write, "Merge a branch or overlay into a target ref (CAS + Mode U guarded)"),
                op(OP_REFS_REVERT, "refs", HttpVerb::Post, "/refs/{ref}:revert", ApiOp::Write, "Revert uncommitted delta on a branch or overlay"),
                op(OP_REFS_PROMOTE, "refs", HttpVerb::Post, "/refs/{ref}:promote", ApiOp::Write, "Promote a branch into Mode R canonical (CAS guarded)"),
                op(OP_REFS_RECONCILE, "refs", HttpVerb::Post, "/refs/canonical:reconcile", ApiOp::Write, "Idempotently truncate and recompute open lifecycle state to cursor_watermark"),
                op(OP_REFS_SPARQL, "refs", HttpVerb::Post, "/refs/{ref}/sparql", ApiOp::Write, "Apply W3C SPARQL Update delta or query onto a ref"),
                op(OP_REFS_SPARQL_GET, "refs", HttpVerb::Get, "/refs/{ref}/sparql", ApiOp::Read, "Run RLS-filtered read-only SPARQL query on a ref"),
            ],
        ),
        res(
            "commit",
            "commit",
            "CAS-guarded delta or SPARQL Update commit onto a target ref",
            &[],
            vec![op(OP_COMMIT_POST, "commit", HttpVerb::Post, "/commit", ApiOp::Write, "Commit RDF delta onto overlay, branch, or Mode R canonical")],
        ),
        res(
            "ledger",
            "ledger",
            "Persistent linear SparseEnsembleLedger (urn:rena:lo:ledger) and Quine-Duhem reconciliation",
            &["receipts"],
            vec![
                op(OP_LEDGER_GET, "ledger", HttpVerb::Get, "/ledger", ApiOp::Read, "Query RLS-filtered persistent ledger summary, receipts, and residuals"),
                op(OP_LEDGER_RECEIPTS_POST, "ledger", HttpVerb::Post, "/ledger/receipts", ApiOp::Write, "CAS-record a fixed-point prediction receipt in urn:rena:lo:ledger"),
                op(OP_LEDGER_RECONCILE, "ledger", HttpVerb::Post, "/ledger:reconcile", ApiOp::Write, "Reconcile an observation against a prediction receipt without mutating SchemaEpoch"),
                op(OP_LEDGER_RECEIPT_RECONCILE, "ledger", HttpVerb::Post, "/ledger/receipts/{id}:reconcile", ApiOp::Write, "Reconcile an observation by receipt id path alias"),
            ],
        ),
        res(
            "proposals",
            "proposal",
            "EpochChangeProposal holdout validation and Authorized_Commit promotion state machine",
            &["epoch"],
            vec![
                op(OP_PROPOSALS_EPOCH_LIST, "proposals", HttpVerb::Get, "/proposals/epoch", ApiOp::Read, "List EpochChangeProposal items in urn:rena:lo:proposals"),
                op(OP_PROPOSALS_EPOCH_GET, "proposals", HttpVerb::Get, "/proposals/epoch/{id}", ApiOp::Read, "Inspect a single EpochChangeProposal item"),
                op(OP_PROPOSALS_EPOCH_POST, "proposals", HttpVerb::Post, "/proposals/epoch", ApiOp::Write, "Submit a new non-retroactive EpochChangeProposal"),
                op(OP_PROPOSALS_EPOCH_HOLDOUT, "proposals", HttpVerb::Post, "/proposals/epoch/{id}:validate-holdout", ApiOp::Write, "Run disjoint dual-epoch holdout replay validation"),
                op(OP_PROPOSALS_EPOCH_APPROVE, "proposals", HttpVerb::Post, "/proposals/epoch/{id}:approve", ApiOp::Admin, "Approve and atomically publish immutable SchemaEpoch N+1"),
                op(OP_PROPOSALS_EPOCH_REJECT, "proposals", HttpVerb::Post, "/proposals/epoch/{id}:reject", ApiOp::Admin, "Reject an EpochChangeProposal"),
            ],
        ),
        res(
            "admin",
            "admin",
            "Wind-tunnel TTL quota configuration and on-demand GC sweep",
            &["quota", "gc"],
            vec![
                op(OP_ADMIN_QUOTA_GET, "admin", HttpVerb::Get, "/admin/quota", ApiOp::Read, "Read active wind-tunnel TTL and ref quota policy"),
                op(OP_ADMIN_QUOTA_PUT, "admin", HttpVerb::Put, "/admin/quota", ApiOp::Admin, "Update dataset wind-tunnel TTL and ref quota policy"),
                op(OP_ADMIN_GC_POST, "admin", HttpVerb::Post, "/admin/gc", ApiOp::Admin, "Sweep expired overlays and branches for this dataset"),
                op(OP_ADMIN_MARKINGS_GET, "admin", HttpVerb::Get, "/admin/markings", ApiOp::Admin, "Export dataset Mandatory Marking policy"),
                op(OP_ADMIN_MARKINGS_PUT, "admin", HttpVerb::Put, "/admin/markings", ApiOp::Admin, "Atomically replace dataset Mandatory Marking policy"),
                op(OP_ADMIN_MARKINGS_PATCH, "admin", HttpVerb::Patch, "/admin/markings", ApiOp::Admin, "CAS-patch dataset Mandatory Marking policy"),
            ],
        ),
    ]
}
