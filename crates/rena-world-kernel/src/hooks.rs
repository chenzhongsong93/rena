use crate::pipeline::WorldKernel;
use rena_rdf::term::Term;
use rena_world_spi::{
    AdmissionHook, CommitReceipt, HeadDigest, PluginCaller, SpiError, SpiResult, StepContext,
    WorldCommitEnvelope, WorldDelta, XSD_DOUBLE,
};
use std::cell::RefCell;

thread_local! {
    static ACTIVE_CALLER: RefCell<Option<PluginCaller>> = const { RefCell::new(None) };
}

/// RAII thread-local caller scope attaching gateway `PluginCaller` through synchronous kernel/engine calls.
pub struct ActiveCallerGuard {
    prev: Option<PluginCaller>,
}

impl Drop for ActiveCallerGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_CALLER.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Pushes `caller` onto the current thread-local scope until the returned guard is dropped.
pub fn enter_active_caller(caller: Option<PluginCaller>) -> ActiveCallerGuard {
    let prev = ACTIVE_CALLER.with(|cell| cell.replace(caller));
    ActiveCallerGuard { prev }
}

/// Executes `f` under a temporary RAII caller scope, automatically restoring prior state even on panic.
pub fn with_active_caller<R>(caller: Option<PluginCaller>, f: impl FnOnce() -> R) -> R {
    let _guard = enter_active_caller(caller);
    f()
}

/// Returns the active gateway `PluginCaller` on this thread, if any.
pub fn current_active_caller() -> Option<PluginCaller> {
    ACTIVE_CALLER.with(|cell| cell.borrow().clone())
}

impl WorldKernel {
    /// Evaluates every registered `AdmissionHook` on `ctx` + `proposed`, injecting active TLS caller if absent.
    pub fn run_admission_hooks(&self, ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()> {
        let mut effective = ctx.clone();
        if effective.caller.is_none() {
            effective.caller = current_active_caller();
        }
        self.run_before_hooks(&effective)?;
        self.run_after_hooks(&effective, proposed)
    }

    /// Runs full `AdmissionHook` chain on an arbitrary [`WorldCommitEnvelope`] before `WorldStore::commit_envelope`.
    pub fn commit_envelope_guarded(
        &self,
        expected_head: &HeadDigest,
        envelope: &WorldCommitEnvelope,
        operation_id: &str,
    ) -> SpiResult<CommitReceipt> {
        let ctx = StepContext {
            world_id: envelope.delta.world_id.clone(),
            branch_id: envelope.delta.branch_id.clone(),
            expected_head: expected_head.clone(),
            actor: envelope.receipt_meta.actor.clone(),
            operation_id: if operation_id.trim().is_empty() {
                "guarded-envelope".to_string()
            } else {
                operation_id.to_string()
            },
            caller: current_active_caller(),
        };
        self.run_admission_hooks(&ctx, &envelope.delta)?;
        self.store.commit_envelope(expected_head, envelope)
    }
}

/// Built-in admission guard rejecting non-finite numbers and blank identifiers before commit.
#[derive(Debug, Default, Clone, Copy)]
pub struct FiniteValueAdmissionHook;

impl AdmissionHook for FiniteValueAdmissionHook {
    fn before_step(&self, ctx: &StepContext) -> SpiResult<()> {
        if ctx.world_id.trim().is_empty() || ctx.branch_id.trim().is_empty() {
            return Err(SpiError::AdmissionDenied(
                "world_id and branch_id must be non-empty".into(),
            ));
        }
        if ctx.operation_id.trim().is_empty() {
            return Err(SpiError::AdmissionDenied(
                "operation_id must be non-empty for idempotent admission".into(),
            ));
        }
        Ok(())
    }

    fn after_step(&self, _ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()> {
        if let Some(t) = proposed.new_time {
            if !t.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "proposed branch time must be finite, got {t}"
                )));
            }
        }
        for q in &proposed.quad_inserts {
            if let Term::Literal(lit) = &q.o {
                if lit.datatype.as_ref().is_some_and(|d| d.0 == XSD_DOUBLE) {
                    let parsed = lit.lexical.parse::<f64>().map_err(|_| {
                        SpiError::NonFiniteNumber(format!(
                            "invalid xsd:double literal '{}'",
                            lit.lexical
                        ))
                    })?;
                    if !parsed.is_finite() {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "non-finite xsd:double literal '{}'",
                            lit.lexical
                        )));
                    }
                }
            }
        }
        for (tid, st) in &proposed.threshold_updates {
            if !st.last_value.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "threshold {tid} last_value must be finite"
                )));
            }
        }
        for ev in &proposed.events {
            if !ev.time.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "event {} timestamp must be finite",
                    ev.event_id
                )));
            }
        }
        Ok(())
    }
}
