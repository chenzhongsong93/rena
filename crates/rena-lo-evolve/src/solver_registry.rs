//! 确定性求解器注册与能力发现（`GET /lo/solvers` · `#58` · `0 HashMap`）。

use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_lo_spi::{LoError, LoResult, SolverDescriptor, SolverDeterminismGrade, SolverDomainKind};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const SOLVER_ID_DISCRETE: &str = "rena.solver.discrete_event.v1";
pub const SOLVER_ID_ODE_RK4: &str = "rena.solver.ode_rk4.v1";
pub const SOLVER_ID_ODE_RK45: &str = "rena.solver.ode_rk45.v1";

pub trait SolverBackend: Send + Sync {
    fn descriptor(&self) -> &SolverDescriptor;
}

struct BuiltinSolver {
    desc: SolverDescriptor,
}

impl SolverBackend for BuiltinSolver {
    fn descriptor(&self) -> &SolverDescriptor {
        &self.desc
    }
}

/// 确定性有序求解器注册表（唯一容器为 `BTreeMap`）。
pub struct SolverRegistry {
    solvers: BTreeMap<String, Arc<dyn SolverBackend>>,
}

impl Default for SolverRegistry {
    fn default() -> Self {
        Self::with_builtin_deterministic_solvers().expect("builtin solvers must validate")
    }
}

impl SolverRegistry {
    pub fn with_builtin_deterministic_solvers() -> LoResult<Self> {
        let mut solvers: BTreeMap<String, Arc<dyn SolverBackend>> = BTreeMap::new();
        let discrete = SolverDescriptor {
            solver_id: SOLVER_ID_DISCRETE.into(),
            display_name: "Super-Dense Discrete Event Queue".into(),
            version: "0.12.0".into(),
            domain: SolverDomainKind::DiscreteEvent,
            determinism: SolverDeterminismGrade::BitExactDeterministic,
            supports_zero_crossing: false,
            supports_erlang_delay_up_to_order: 0,
            supports_dimensional_check: true,
            requires_unit_closure: false,
            supports_c2_envelope_split: true,
            default_rel_tol: None,
            default_abs_tol: None,
            hard_max_substeps: 65_536,
            hard_max_branches: 64,
            summary: "Super-dense cancellable discrete event queue with deterministic tie-breaking and C2 modal envelope splitting".into(),
        };
        solvers.insert(
            discrete.solver_id.clone(),
            Arc::new(BuiltinSolver { desc: discrete }),
        );

        for cap in [
            Rk4HybridDynamicsKernel::rk4_capability(),
            Rk4HybridDynamicsKernel::rk45_capability(),
        ] {
            let desc = SolverDescriptor {
                solver_id: cap.solver_id.into(),
                display_name: cap.display_name.into(),
                version: cap.version.into(),
                domain: SolverDomainKind::ContinuousOde,
                determinism: if cap.bit_exact_deterministic {
                    SolverDeterminismGrade::BitExactDeterministic
                } else {
                    SolverDeterminismGrade::ToleranceBoundedDeterministic
                },
                supports_zero_crossing: cap.supports_zero_crossing,
                supports_erlang_delay_up_to_order: cap.supports_erlang_delay_up_to_order,
                supports_dimensional_check: cap.supports_dimensional_check,
                requires_unit_closure: cap.requires_unit_closure,
                supports_c2_envelope_split: false,
                default_rel_tol: cap.default_rel_tol,
                default_abs_tol: cap.default_abs_tol,
                hard_max_substeps: cap.hard_max_substeps,
                hard_max_branches: 1,
                summary: cap.summary.into(),
            };
            solvers.insert(desc.solver_id.clone(), Arc::new(BuiltinSolver { desc }));
        }

        let reg = Self { solvers };
        reg.boot_self_check()?;
        Ok(reg)
    }

    pub fn boot_self_check(&self) -> LoResult<()> {
        if self.solvers.is_empty() {
            return Err(LoError::BootSelfCheckFailed(
                "SolverRegistry must register at least one deterministic solver".into(),
            ));
        }
        for (k, v) in &self.solvers {
            if k != &v.descriptor().solver_id || v.descriptor().hard_max_substeps == 0 {
                return Err(LoError::BootSelfCheckFailed(format!(
                    "invalid solver registration for '{k}'"
                )));
            }
        }
        Ok(())
    }

    pub fn list_descriptors(&self) -> Vec<SolverDescriptor> {
        self.solvers
            .values()
            .map(|s| s.descriptor().clone())
            .collect()
    }

    pub fn get(&self, solver_id: &str) -> Option<&Arc<dyn SolverBackend>> {
        self.solvers.get(solver_id)
    }
}
