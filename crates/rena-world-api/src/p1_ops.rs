use crate::facade::{StoreBackend, WorldEngine};
use rena_dynamics_ode::slicer::{analyze_backward_slice_with_prefixes, BackwardSliceReport};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{MechanismBundle, PrefixMap, SpiError, SpiResult};

impl WorldEngine {
    pub(crate) fn try_sync_branch_schema_inferred(&self, world: &str, branch: &str) {
        let StoreBackend::Rdf(ref s) = self.backend else {
            return;
        };
        let Ok(view) = s.snapshot(&world.to_string(), &branch.to_string()) else {
            return;
        };
        let Some(bundle) = view.mechanisms() else {
            return;
        };
        if let Ok(quads) = self
            .dynamics
            .derive_schema_inferred(bundle, view.prefixes())
        {
            let _ = s.replace_schema_inferred(world, branch, &quads);
        }
    }

    pub fn set_schema_turtle(&self, world: &str, turtle: &[u8]) -> SpiResult<()> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "schema SHACL/RDFS registration requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(s) => s.set_schema_turtle(world, turtle),
        }
    }

    pub fn derive_schema_inferred_for_bundle(
        &self,
        bundle: &MechanismBundle,
        prefixes: &PrefixMap,
    ) -> SpiResult<Vec<Quad>> {
        self.dynamics.derive_schema_inferred(bundle, prefixes)
    }

    pub fn sync_branch_schema_inferred(&self, world: &str, branch: &str) -> SpiResult<Vec<Quad>> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(&world.to_string(), &branch.to_string())?;
        let bundle = view
            .mechanisms()
            .ok_or_else(|| SpiError::NotFound("world branch missing MechanismBundle".into()))?;
        let quads = self
            .dynamics
            .derive_schema_inferred(bundle, view.prefixes())?;
        if let StoreBackend::Rdf(s) = &self.backend {
            s.replace_schema_inferred(world, branch, &quads)?;
        }
        Ok(quads)
    }

    pub fn analyze_backward_slice(
        &self,
        world: &str,
        branch: &str,
        extra_roots: &[String],
    ) -> SpiResult<BackwardSliceReport> {
        match &self.backend {
            StoreBackend::Rdf(s) => {
                let (prefixes, maybe_bundle) = s.load_schema_and_prefixes(world, branch)?;
                let bundle = maybe_bundle.ok_or_else(|| {
                    SpiError::NotFound("world branch missing MechanismBundle".into())
                })?;
                analyze_backward_slice_with_prefixes(&bundle, &prefixes, extra_roots)
            }
            StoreBackend::Mem(_) => {
                let store = self.backend.as_world_store();
                let view = store.snapshot(&world.to_string(), &branch.to_string())?;
                let bundle = view.mechanisms().ok_or_else(|| {
                    SpiError::NotFound("world branch missing MechanismBundle".into())
                })?;
                analyze_backward_slice_with_prefixes(bundle, view.prefixes(), extra_roots)
            }
        }
    }

    pub fn branch_ec_quads(&self, world: &str, branch: &str) -> SpiResult<Vec<Quad>> {
        match &self.backend {
            StoreBackend::Mem(_) => Ok(Vec::new()),
            StoreBackend::Rdf(s) => s.branch_ec_quads(world, branch),
        }
    }

    pub fn branch_schema_inferred_quads(&self, world: &str, branch: &str) -> SpiResult<Vec<Quad>> {
        match &self.backend {
            StoreBackend::Mem(_) => Ok(Vec::new()),
            StoreBackend::Rdf(s) => s.branch_schema_inferred_quads(world, branch),
        }
    }

    pub fn migrate_branch_schema_v1_to_v2(&self, world: &str, branch: &str) -> SpiResult<bool> {
        match &self.backend {
            StoreBackend::Mem(_) => Ok(false),
            StoreBackend::Rdf(s) => s.migrate_branch_schema_v1_to_v2(world, branch),
        }
    }

    pub fn ec_holds_at(
        &self,
        world: &str,
        branch: &str,
        s: &Term,
        p: &NamedNode,
        o: &Term,
        time: f64,
    ) -> SpiResult<bool> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "EventCalculus query requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(st) => st.ec_holds_at(world, branch, s, p, o, time),
        }
    }
}
