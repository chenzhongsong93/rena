//! Object-safe trait, CoW query/branch helpers, and plugin manifest wrapper for `RdfWorldStore<D>`.

use crate::branch_cow::{drop_branch_graphs, list_world_branch_names};
use crate::branch_meta::{load_cow_meta, CowBranchMeta};
use crate::branch_schema::decode_branch_schema_anchor;
use crate::codec::double_literal;
use crate::sparql_view::CowOverlayDataset;
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, WriteTx};
use rena_world_spi::{
    BranchMetadata, BranchQuotaPolicy, HeadDigest, MechanismBundle, PluginKind, PluginManifest,
    PrefixMap, RenaPlugin, SpiError, SpiResult, StepReceiptMeta, WorldDelta, WorldStore, WorldView,
    PLUGIN_CONTRACT_V1,
};
use std::collections::BTreeMap;
use std::sync::Arc;

impl<D: Dataset> RdfWorldStore<D> {
    fn exec_select_on_overlay(
        &self,
        sparql: &str,
        scoped: Option<(&str, &str)>,
    ) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        let q =
            parse_query(sparql).map_err(|e| SpiError::ParseError(format!("sparql parse: {e}")))?;
        let alg = algebra::translate(&q)
            .map_err(|e| SpiError::ParseError(format!("sparql translate: {e}")))?;
        let overlay = CowOverlayDataset::open(self.dataset.as_ref(), scoped)?;
        let res = execute_query(&overlay, &alg)
            .map_err(|e| SpiError::Storage(format!("sparql exec: {e}")))?;
        match res {
            QueryResult::Select(rows) => {
                Ok(rows.into_iter().map(|m| m.into_iter().collect()).collect())
            }
            other => Err(SpiError::ParseError(format!(
                "expected SELECT query result, got {other:?}"
            ))),
        }
    }

    pub fn query_select(&self, sparql: &str) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        self.exec_select_on_overlay(sparql, None)
    }

    pub fn query_select_in_branch(
        &self,
        world: &str,
        branch: &str,
        sparql: &str,
    ) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        self.exec_select_on_overlay(sparql, Some((world, branch)))
    }

    pub fn overwrite_double_property(
        &self,
        world_id: &str,
        branch_id: &str,
        subject: &str,
        predicate: &str,
        value: f64,
    ) -> SpiResult<HeadDigest>
    where
        D: Send + Sync + 'static,
        D::G: Send + Sync,
    {
        if !value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "override property value must be finite, got {value}"
            )));
        }
        let snap = self.load_snapshot(world_id, branch_id)?;
        let s = Term::NamedNode(NamedNode::new(snap.prefixes.expand(subject)));
        let p = NamedNode::new(snap.prefixes.expand(predicate));
        let deletes = snap
            .object_values(subject, predicate)
            .into_iter()
            .map(|o| Quad::triple(s.clone(), p.clone(), o))
            .collect();
        let delta = WorldDelta {
            world_id: world_id.to_string(),
            branch_id: branch_id.to_string(),
            quad_deletes: deletes,
            quad_inserts: vec![Quad::triple(s, p, Term::Literal(double_literal(value)))],
            ..WorldDelta::default()
        };
        let receipt = self.commit_cas(
            &snap.head_digest,
            &delta,
            &StepReceiptMeta {
                operation_id: format!("override:{subject}:{predicate}"),
                actor: None,
                cause: "scenario_override".into(),
            },
        )?;
        Ok(receipt.new_head)
    }

    pub fn list_branches(&self, world: &str) -> SpiResult<Vec<BranchMetadata>> {
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for b in list_world_branch_names(&g, world) {
            if let Ok(meta) = load_cow_meta(&g, world, &b) {
                let has_mech = self.has_mechanisms(&g, &meta)?;
                out.push(meta.into_public(has_mech));
            }
        }
        Ok(out)
    }

    pub fn branch_metadata(&self, world: &str, branch: &str) -> SpiResult<BranchMetadata> {
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let meta = load_cow_meta(&g, world, branch)?;
        let has_mech = self.has_mechanisms(&g, &meta)?;
        Ok(meta.into_public(has_mech))
    }

    pub fn delete_branch(&self, world: &str, branch: &str) -> SpiResult<()> {
        let _guard = self
            .cas_lock
            .lock()
            .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let meta = load_cow_meta(&g, world, branch)?;
        let mut tx = self
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        drop_branch_graphs(&g, tx.as_mut(), world, branch, &meta)?;
        drop(g);
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
        Ok(())
    }

    fn has_mechanisms(&self, g: &D::G, meta: &CowBranchMeta) -> SpiResult<bool> {
        if meta.schema_digest.is_some() {
            return Ok(true);
        }
        Ok(
            decode_branch_schema_anchor(g, &meta.world_id, &meta.branch_id, None)?.is_some()
                || self
                    .world_defaults
                    .read()
                    .map(|d| d.contains_key(&meta.world_id))
                    .unwrap_or(false),
        )
    }
}

/// Object-safe dynamic RDF `WorldStore` consumed by `WorldEngine`.
pub trait DynRdfWorldStore:
    WorldStore
    + RenaPlugin
    + crate::dyn_store_ext::DynRdfContextExt
    + crate::dyn_store_proposals::DynRdfProposalExt
    + Send
    + Sync
{
    fn set_mechanisms(&self, world_id: &str, bundle: MechanismBundle) -> SpiResult<()>;
    fn query_select(&self, sparql: &str) -> SpiResult<Vec<BTreeMap<String, Term>>>;
    fn query_select_in_branch(
        &self,
        world: &str,
        branch: &str,
        sparql: &str,
    ) -> SpiResult<Vec<BTreeMap<String, Term>>>;
    fn init_branch_from_turtle(
        &self,
        world_id: &str,
        branch_id: &str,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
    ) -> SpiResult<HeadDigest>;
    #[allow(clippy::too_many_arguments)]
    fn init_branch_with_meta(
        &self,
        world_id: &str,
        branch_id: &str,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
        base_ns: &str,
        prefix: &str,
        inherit_default_graph: bool,
    ) -> SpiResult<HeadDigest>;
    fn overwrite_double_property(
        &self,
        world_id: &str,
        branch_id: &str,
        subject: &str,
        predicate: &str,
        value: f64,
    ) -> SpiResult<HeadDigest>;
    fn list_branches(&self, world: &str) -> SpiResult<Vec<BranchMetadata>>;
    fn branch_metadata(&self, world: &str, branch: &str) -> SpiResult<BranchMetadata>;
    fn delete_branch(&self, world: &str, branch: &str) -> SpiResult<()>;
    fn set_schema_turtle(&self, world_id: &str, ttl_bytes: &[u8]) -> SpiResult<()>;
    fn replace_schema_inferred(
        &self,
        world_id: &str,
        branch_id: &str,
        quads: &[Quad],
    ) -> SpiResult<()>;
    fn branch_ec_quads(&self, world_id: &str, branch_id: &str) -> SpiResult<Vec<Quad>>;
    fn branch_schema_inferred_quads(&self, world_id: &str, branch_id: &str)
        -> SpiResult<Vec<Quad>>;
    fn migrate_branch_schema_v1_to_v2(&self, world_id: &str, branch_id: &str) -> SpiResult<bool>;
    fn load_schema_and_prefixes(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<(PrefixMap, Option<Arc<MechanismBundle>>)>;
    fn ec_holds_at(
        &self,
        world_id: &str,
        branch_id: &str,
        s: &Term,
        p: &NamedNode,
        o: &Term,
        time: f64,
    ) -> SpiResult<bool>;
    fn quota_policy(&self) -> SpiResult<BranchQuotaPolicy>;
    fn set_quota_policy(&self, policy: BranchQuotaPolicy) -> SpiResult<()>;
}

impl<D: Dataset + Send + Sync + 'static> DynRdfWorldStore for RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    fn set_mechanisms(&self, world_id: &str, bundle: MechanismBundle) -> SpiResult<()> {
        RdfWorldStore::set_mechanisms(self, world_id, bundle)
    }

    fn query_select(&self, sparql: &str) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        RdfWorldStore::query_select(self, sparql)
    }

    fn query_select_in_branch(
        &self,
        world: &str,
        branch: &str,
        sparql: &str,
    ) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        RdfWorldStore::query_select_in_branch(self, world, branch, sparql)
    }

    fn init_branch_from_turtle(
        &self,
        world_id: &str,
        branch_id: &str,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
    ) -> SpiResult<HeadDigest> {
        RdfWorldStore::init_branch_from_turtle(self, world_id, branch_id, ttl_bytes, mechanisms)
    }

    fn init_branch_with_meta(
        &self,
        world_id: &str,
        branch_id: &str,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
        base_ns: &str,
        prefix: &str,
        inherit_default_graph: bool,
    ) -> SpiResult<HeadDigest> {
        RdfWorldStore::init_branch_with_meta(
            self,
            world_id,
            branch_id,
            ttl_bytes,
            mechanisms,
            base_ns,
            prefix,
            inherit_default_graph,
        )
    }

    fn overwrite_double_property(
        &self,
        world_id: &str,
        branch_id: &str,
        subject: &str,
        predicate: &str,
        value: f64,
    ) -> SpiResult<HeadDigest> {
        RdfWorldStore::overwrite_double_property(
            self, world_id, branch_id, subject, predicate, value,
        )
    }

    fn list_branches(&self, world: &str) -> SpiResult<Vec<BranchMetadata>> {
        RdfWorldStore::list_branches(self, world)
    }

    fn branch_metadata(&self, world: &str, branch: &str) -> SpiResult<BranchMetadata> {
        RdfWorldStore::branch_metadata(self, world, branch)
    }

    fn delete_branch(&self, world: &str, branch: &str) -> SpiResult<()> {
        RdfWorldStore::delete_branch(self, world, branch)
    }

    fn set_schema_turtle(&self, world_id: &str, ttl_bytes: &[u8]) -> SpiResult<()> {
        RdfWorldStore::set_schema_turtle(self, world_id, ttl_bytes)
    }

    fn replace_schema_inferred(
        &self,
        world_id: &str,
        branch_id: &str,
        quads: &[Quad],
    ) -> SpiResult<()> {
        RdfWorldStore::replace_schema_inferred(self, world_id, branch_id, quads)
    }

    fn branch_ec_quads(&self, world_id: &str, branch_id: &str) -> SpiResult<Vec<Quad>> {
        RdfWorldStore::branch_ec_quads(self, world_id, branch_id)
    }

    fn branch_schema_inferred_quads(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<Vec<Quad>> {
        RdfWorldStore::branch_schema_inferred_quads(self, world_id, branch_id)
    }

    fn migrate_branch_schema_v1_to_v2(&self, world_id: &str, branch_id: &str) -> SpiResult<bool> {
        RdfWorldStore::migrate_branch_schema_v1_to_v2(self, world_id, branch_id)
    }

    fn load_schema_and_prefixes(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<(PrefixMap, Option<Arc<MechanismBundle>>)> {
        RdfWorldStore::load_schema_and_prefixes(self, world_id, branch_id)
    }

    fn ec_holds_at(
        &self,
        world_id: &str,
        branch_id: &str,
        s: &Term,
        p: &NamedNode,
        o: &Term,
        time: f64,
    ) -> SpiResult<bool> {
        if !time.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "ec_holds_at time must be finite, got {time}"
            )));
        }
        let ec = RdfWorldStore::build_event_calculus(self, world_id, branch_id)?;
        let clean = if time == 0.0 { 0.0 } else { time };
        let key = (s.clone(), Term::NamedNode(p.clone()), o.clone());
        Ok(ec.holds_at(&key, rena_owl::ec::engine::f64_key(clean)))
    }

    fn quota_policy(&self) -> SpiResult<BranchQuotaPolicy> {
        RdfWorldStore::quota_policy(self)
    }

    fn set_quota_policy(&self, policy: BranchQuotaPolicy) -> SpiResult<()> {
        RdfWorldStore::set_quota_policy(self, policy)
    }
}

impl<D: Dataset + Send + Sync + 'static> RenaPlugin for RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.store.rdf".into(),
            group: "storage".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Native RDF multi-named-graph WorldStore backed by rena-storage and SPARQL"
                .into(),
            capabilities: vec![
                "world-store".into(),
                "world-store:rdf".into(),
                "sparql-query".into(),
                "disk-persistence".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}
