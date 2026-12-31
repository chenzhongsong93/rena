//! ON-HDS L5b Progressive & Living Ontology v2 Meta-Compiler: L0 outline extraction,
//! SHA-256 verification, isomorphic draft compilation, and W3C 1.2 `MetaBindings` closure compilation.

use rena_world_spi::{PluginKind, PluginManifest, RenaPlugin, PLUGIN_CONTRACT_V1};

pub mod compile;
pub mod meta_compile;
pub mod model;
pub mod mount;

pub use compile::{anonymize_draft, compile_isomorphic_draft};
pub use meta_compile::{
    compile_meta_bindings, compile_meta_bindings_checked, detect_removed_rmeta_primitive,
};
pub use model::{
    CompiledWorldPackage, DraftAssertion, DraftDimensions, DraftEpistemicEntry, DraftFlowSpec,
    DraftPerturbation, DraftPerturbationEvent, DraftStockSpec, DraftThresholdSpec,
    ExpectedClaimSpec, IsomorphicBenchmarkDraft, L0ExtractionSummary, PrivateChapterRef,
    PrivateCorpusMount, ProgressiveLevel, VerifiedPrivateMount,
};
pub use mount::{extract_l0_outline, load_and_verify_private_mount};

/// Progressive L0->L1/L2 & W3C 1.2 meta-vocabulary compiler capability descriptor (`rena.compiler.progressive`).
#[derive(Debug, Default, Clone, Copy)]
pub struct ProgressiveWorldCompiler;

impl RenaPlugin for ProgressiveWorldCompiler {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.compiler.progressive".into(),
            group: "compiler".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Domain-neutral progressive L0-to-L2 compiler, SHA-256 mount verifier, alpha-anonymizer, and rmeta closure compiler".into(),
            capabilities: vec![
                "world-compiler".into(),
                "progressive-l0-l2".into(),
                "meta-bindings-v2".into(),
                "alpha-anonymize".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}
