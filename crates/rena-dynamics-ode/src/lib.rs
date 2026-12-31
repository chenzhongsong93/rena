//! Open-dimensional, topology-lifted hybrid RK4 + zero-crossing solver plugin (L5b).

pub mod aux_dag;
pub mod boundary;
mod compile_match;
pub mod compiler;
pub mod delay;
mod delay_lower;
pub mod det_math;
pub mod dim_check;
pub mod expr;
mod expr_ast;
pub mod expr_eval;
mod expr_lexer;
pub mod integrator;
mod integrator_plan;
mod rk45;
pub mod slicer;
mod slot_compile;
mod slot_eval;
mod slot_ir;
pub mod st_derive;
mod st_leverage;
mod st_loops;
mod st_quads;
pub mod threshold;

use compiler::compile_dynamics;
use integrator::integrate_segment;
use rena_rdf::term::Quad;
use rena_world_spi::{
    CompiledDynamics, ContinuousSnapshot, DiagnosticItem, DynamicsKernel, FlowTemplate,
    IntegrationBudget, IntegrationSegment, MechanismBundle, PluginKind, PluginManifest, PrefixMap,
    RenaPlugin, SpiResult, ThresholdRule, WorldView, PLUGIN_CONTRACT_V1,
};
use st_derive::derive_st_quads;
use st_leverage::check_calibrated_upgrade_consistency;

/// Pure capability descriptor metadata exposed by built-in ODE integrators (`#58`).
#[derive(Debug, Clone, PartialEq)]
pub struct OdeSolverCapability {
    pub solver_id: &'static str,
    pub display_name: &'static str,
    pub version: &'static str,
    pub bit_exact_deterministic: bool,
    pub supports_zero_crossing: bool,
    pub supports_erlang_delay_up_to_order: u8,
    pub supports_dimensional_check: bool,
    pub requires_unit_closure: bool,
    pub default_rel_tol: Option<f64>,
    pub default_abs_tol: Option<f64>,
    pub hard_max_substeps: usize,
    pub summary: &'static str,
}

/// Default hybrid dynamical system kernel implementing SPI `DynamicsKernel`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Rk4HybridDynamicsKernel;

impl Rk4HybridDynamicsKernel {
    pub const fn rk4_capability() -> OdeSolverCapability {
        OdeSolverCapability {
            solver_id: "rena.solver.ode_rk4.v1",
            display_name: "Fixed-Step 4th-Order Runge-Kutta Hybrid Solver",
            version: "0.12.0",
            bit_exact_deterministic: true,
            supports_zero_crossing: true,
            supports_erlang_delay_up_to_order: 6,
            supports_dimensional_check: true,
            requires_unit_closure: true,
            default_rel_tol: None,
            default_abs_tol: None,
            hard_max_substeps: 100_000,
            summary: "Fixed-step 4th-order Runge-Kutta hybrid solver over flat slot buffers with Erlang delay1..6 and bisection root finding",
        }
    }

    pub const fn rk45_capability() -> OdeSolverCapability {
        OdeSolverCapability {
            solver_id: "rena.solver.ode_rk45.v1",
            display_name: "Adaptive Dormand-Prince RK45 Hybrid Solver",
            version: "0.12.0",
            bit_exact_deterministic: false,
            supports_zero_crossing: true,
            supports_erlang_delay_up_to_order: 6,
            supports_dimensional_check: true,
            requires_unit_closure: true,
            default_rel_tol: Some(1e-6),
            default_abs_tol: Some(1e-9),
            hard_max_substeps: 100_000,
            summary: "Adaptive Dormand-Prince RK45 solver using deterministic det_math, Erlang delay1..6, and bisection zero-crossing",
        }
    }
}

impl RenaPlugin for Rk4HybridDynamicsKernel {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.dynamics.ode".into(),
            group: "dynamics".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary:
                "Open-dimensional, topology-lifted RK4 hybrid dynamics and zero-crossing solver"
                    .into(),
            capabilities: vec![
                "dynamics-kernel".into(),
                "dynamics:ode-rk4".into(),
                "zero-crossing".into(),
                "dimensional-check".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}

impl DynamicsKernel for Rk4HybridDynamicsKernel {
    fn compile_from_view(
        &self,
        view: &dyn WorldView,
        templates: &[FlowTemplate],
        rules: &[ThresholdRule],
    ) -> SpiResult<CompiledDynamics> {
        compile_dynamics(view, templates, rules)
    }

    fn integrate_until(
        &self,
        system: &CompiledDynamics,
        state: &ContinuousSnapshot,
        horizon: f64,
        budget: &IntegrationBudget,
    ) -> SpiResult<IntegrationSegment> {
        integrate_segment(system, state, horizon, budget)
    }

    fn derive_schema_inferred(
        &self,
        bundle: &MechanismBundle,
        prefixes: &PrefixMap,
    ) -> SpiResult<Vec<Quad>> {
        derive_st_quads(bundle, prefixes)
    }

    fn validate_calibrated_upgrade(
        &self,
        old: &MechanismBundle,
        new: &MechanismBundle,
        prefixes: &PrefixMap,
    ) -> SpiResult<Vec<DiagnosticItem>> {
        check_calibrated_upgrade_consistency(old, new, prefixes)
    }
}
