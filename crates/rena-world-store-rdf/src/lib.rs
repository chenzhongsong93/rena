//! Production native-RDF `WorldStore` plugin (L5b) backed by `rena-storage` & `rena-sparql`.

pub mod action_bridge;
pub mod alias;
pub mod branch_cow;
pub mod branch_gates;
pub mod branch_meta;
pub mod branch_proposals;
pub mod branch_prov;
pub mod branch_schema;
mod chassis_bridge;
pub mod codec;
mod context_facts;
mod context_view;
pub mod dyn_store;
pub mod dyn_store_ext;
pub mod dyn_store_proposals;
pub mod ec_emit;
mod gc;
pub mod graph_io;
pub mod quarantine;
mod quarantine_codec;
pub mod rag_bridge;
pub mod schema_rdf;
pub mod scratch;
pub mod shacl_gate;
pub mod shacl_mech;
pub mod sparql_view;
pub mod store;
mod store_tx;
mod store_tx_canonize;
mod store_tx_lifecycle;
pub mod store_tx_proposals;
mod store_tx_proposals_commit;

pub use action_bridge::{
    action_schema_to_simulation_facet, decode_action_schemas_from_rdf_action_types,
    project_action_schemas_as_rdf_action_types, simulation_facet_to_action_schema,
};
pub use alias::{
    branch_aliases_graph_iri, filter_scoped_aliases, normalize_cognition_with_aliases,
    normalize_iri_with_aliases, normalize_parsed_world_with_aliases, normalize_term_with_aliases,
    EntityAliasIndex,
};
pub use codec::{
    double_literal, extract_turtle_prefixes, parse_turtle_world, plain_literal, term_identity,
};
pub use dyn_store::DynRdfWorldStore;
pub use dyn_store_ext::DynRdfContextExt;
pub use dyn_store_proposals::DynRdfProposalExt;
pub use quarantine::{branch_quarantine_graph_iri, PartialAdmitResult, QuarantineRecord};
pub use rag_bridge::{
    ensure_online_context_allowed, ensure_online_write_allowed, AliasResolution, WorldContextFact,
    WorldContextNode, WorldContextRequest, WorldContextResult, WorldDiagError,
};
pub use scratch::{RdfScratchWorld, RdfWorldSnapshot};
pub use sparql_view::{CowOverlayDataset, CowOverlayGraph};
pub use store::RdfWorldStore;
pub use store_tx_proposals::ProposalWorkUpdate;
