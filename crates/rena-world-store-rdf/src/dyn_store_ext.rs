//! Object-safe P1 context, quarantine, and entity-alias subtrait for `DynRdfWorldStore`.

use crate::alias::EntityAliasIndex;
use crate::quarantine::{PartialAdmitResult, QuarantineRecord};
use crate::rag_bridge::{WorldContextRequest, WorldContextResult, WorldDiagError};
use crate::store::RdfWorldStore;
use rena_rdf::term::Quad;
use rena_storage::Dataset;
use rena_world_spi::{
    CognitionAssertion, EpistemicEngine, PerspectiveSpec, ScopedAliasEntry, SpiResult,
};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;

/// P1 `world_context`, `:quarantine`, and `EntityAliasIndex` operations on `RdfWorldStore<D>`.
pub trait DynRdfContextExt: Send + Sync {
    fn world_context(
        &self,
        world: &str,
        branch: &str,
        req: &WorldContextRequest,
        epistemic: Option<&dyn EpistemicEngine>,
        cancel: Option<&AtomicBool>,
    ) -> Result<WorldContextResult, WorldDiagError>;
    #[allow(clippy::too_many_arguments)]
    fn partial_admit_turtle(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        turtle: &str,
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult>;
    #[allow(clippy::too_many_arguments)]
    fn partial_admit_quads_with_cognition(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        candidates: &[Quad],
        cognition_adds: &[CognitionAssertion],
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult>;
    fn read_quarantine(&self, world: &str, branch: &str) -> SpiResult<Vec<QuarantineRecord>>;
    fn load_alias_index(&self, world: &str, branch: &str) -> SpiResult<EntityAliasIndex>;
    fn register_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        pairs: &[(String, String)],
    ) -> SpiResult<EntityAliasIndex>;
    fn resolve_entity_alias(
        &self,
        world: &str,
        branch: &str,
        query: &str,
    ) -> SpiResult<(Option<String>, Vec<String>)>;
    fn register_scoped_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        entries: &[ScopedAliasEntry],
    ) -> SpiResult<usize>;
    fn read_scoped_aliases(&self, world: &str, branch: &str) -> SpiResult<Vec<ScopedAliasEntry>>;
    fn branch_hidden_cognition_tokens(
        &self,
        world: &str,
        branch: &str,
        visible_actor: Option<&str>,
    ) -> SpiResult<BTreeSet<String>>;
}

impl<D: Dataset + Send + Sync + 'static> DynRdfContextExt for RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    fn world_context(
        &self,
        world: &str,
        branch: &str,
        req: &WorldContextRequest,
        epistemic: Option<&dyn EpistemicEngine>,
        cancel: Option<&AtomicBool>,
    ) -> Result<WorldContextResult, WorldDiagError> {
        RdfWorldStore::world_context(self, world, branch, req, epistemic, cancel)
    }

    fn partial_admit_turtle(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        turtle: &str,
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult> {
        Self::partial_admit_turtle(
            self,
            world,
            branch,
            expected_head,
            turtle,
            operation_id,
            perspective,
            hidden_secrets,
        )
    }

    fn partial_admit_quads_with_cognition(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        candidates: &[Quad],
        cognition_adds: &[CognitionAssertion],
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult> {
        Self::partial_admit_quads_with_cognition(
            self,
            world,
            branch,
            expected_head,
            candidates,
            cognition_adds,
            operation_id,
            perspective,
            hidden_secrets,
        )
    }

    fn read_quarantine(&self, world: &str, branch: &str) -> SpiResult<Vec<QuarantineRecord>> {
        RdfWorldStore::read_quarantine(self, world, branch)
    }

    fn load_alias_index(&self, world: &str, branch: &str) -> SpiResult<EntityAliasIndex> {
        RdfWorldStore::load_alias_index(self, world, branch)
    }

    fn register_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        pairs: &[(String, String)],
    ) -> SpiResult<EntityAliasIndex> {
        RdfWorldStore::register_entity_aliases(self, world, branch, pairs)
    }

    fn resolve_entity_alias(
        &self,
        world: &str,
        branch: &str,
        query: &str,
    ) -> SpiResult<(Option<String>, Vec<String>)> {
        RdfWorldStore::resolve_entity_alias(self, world, branch, query)
    }

    fn register_scoped_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        entries: &[ScopedAliasEntry],
    ) -> SpiResult<usize> {
        RdfWorldStore::register_scoped_entity_aliases(self, world, branch, entries)
    }

    fn read_scoped_aliases(&self, world: &str, branch: &str) -> SpiResult<Vec<ScopedAliasEntry>> {
        RdfWorldStore::read_scoped_aliases(self, world, branch)
    }

    fn branch_hidden_cognition_tokens(
        &self,
        world: &str,
        branch: &str,
        visible_actor: Option<&str>,
    ) -> SpiResult<BTreeSet<String>> {
        RdfWorldStore::branch_hidden_cognition_tokens(self, world, branch, visible_actor)
    }
}
