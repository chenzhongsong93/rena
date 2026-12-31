//! Issue `#195`（`RENA-QUERY-I195-02`）原位 Seekable WCOJ（Leapfrog Triejoin + Morsel 并行）。
//!
//! - 直接面向 `DiskGraph` 压缩冷段与 `hot_ins/hot_del` 运行 $O(\text{depth})$ 内存的零全边物化多路跃迁连接；
//! - 严守 `@lang` / `TripleTerm`（`3u64 << 61` 与 `4u64 << 61`）安全回退、`TrackingGraph` OCC 隔离与 `max_records` 护栏。

pub(crate) mod order;
pub(crate) mod parallel;

use self::order::{
    compile_seek_wcoj_blueprint, CursorFactory, LevelParticipant, SeekWcojBlueprint,
    WcojPlanOutcome,
};
use self::parallel::{should_use_parallel_wcoj, ParallelSeekWcojStream};
use crate::algebra::{GraphName, TriplePattern, Variable};
use crate::error::ExprError;
use crate::exec::guard::MemoryScopeGuard;
use crate::exec::physical::ConcreteGraph;
use crate::exec::slot::{SlotEvalEnv, SlotRow, SlotVal, SLOT_UNBOUND};
use rena_rdf::term::NamedNode;
use rena_storage::Graph;

pub(crate) struct LevelState {
    participants: Vec<LevelParticipant>,
    cur_keys: Vec<u64>,
    current_match: Option<u64>,
    max_bound: Option<u64>,
}

impl LevelState {
    pub(crate) fn new(participants: Vec<LevelParticipant>) -> Self {
        let len = participants.len();
        Self {
            participants,
            cur_keys: vec![0; len],
            current_match: None,
            max_bound: None,
        }
    }

    fn leapfrog_from(
        &mut self,
        target: u64,
        factory: &dyn CursorFactory,
        mem: &mut MemoryScopeGuard,
        on_step: &mut dyn FnMut() -> Result<(), ExprError>,
    ) -> Result<Option<u64>, ExprError> {
        let m = self.participants.len();
        if m == 0 || self.max_bound.is_some_and(|mx| target > mx) {
            self.current_match = None;
            return Ok(None);
        }
        let Some(mut max_v) = self.participants[0].seek_ge_var(target, factory, mem, on_step)?
        else {
            self.current_match = None;
            return Ok(None);
        };
        if self.max_bound.is_some_and(|mx| max_v > mx) {
            self.current_match = None;
            return Ok(None);
        }
        self.cur_keys[0] = max_v;
        if m == 1 {
            self.current_match = Some(max_v);
            return Ok(Some(max_v));
        }

        for i in 1..m {
            let Some(v) = self.participants[i].seek_ge_var(max_v, factory, mem, on_step)? else {
                self.current_match = None;
                return Ok(None);
            };
            if self.max_bound.is_some_and(|mx| v > mx) {
                self.current_match = None;
                return Ok(None);
            }
            self.cur_keys[i] = v;
            if v > max_v {
                max_v = v;
            }
        }

        let mut i = 0usize;
        let mut matched_in_row = 0usize;
        let mut iters = 0usize;
        while matched_in_row < m {
            iters += 1;
            if iters & 255 == 0 {
                on_step()?;
            }
            if self.cur_keys[i] == max_v {
                matched_in_row += 1;
                i = (i + 1) % m;
            } else {
                let Some(v) = self.participants[i].seek_ge_var(max_v, factory, mem, on_step)?
                else {
                    self.current_match = None;
                    return Ok(None);
                };
                if self.max_bound.is_some_and(|mx| v > mx) {
                    self.current_match = None;
                    return Ok(None);
                }
                self.cur_keys[i] = v;
                if v > max_v {
                    max_v = v;
                    matched_in_row = 1;
                } else {
                    matched_in_row += 1;
                }
                i = (i + 1) % m;
            }
        }
        self.current_match = Some(max_v);
        Ok(Some(max_v))
    }

    fn enter_and_first(
        &mut self,
        assn: &[u64],
        bound_override: Option<(u64, u64)>,
        factory: &dyn CursorFactory,
        mem: &mut MemoryScopeGuard,
        on_step: &mut dyn FnMut() -> Result<(), ExprError>,
    ) -> Result<Option<u64>, ExprError> {
        self.max_bound = bound_override.map(|(_, hi)| hi);
        self.current_match = None;
        for p in &mut self.participants {
            // Level-0 主驱动切片边界作用于全部参与方，杜绝越界无效跳跃
            p.reset_for_prefix(assn, bound_override);
        }
        let first_t = bound_override.map_or(0, |(lo, _)| lo);
        self.leapfrog_from(first_t, factory, mem, on_step)
    }

    fn advance_next(
        &mut self,
        factory: &dyn CursorFactory,
        mem: &mut MemoryScopeGuard,
        on_step: &mut dyn FnMut() -> Result<(), ExprError>,
    ) -> Result<Option<u64>, ExprError> {
        let Some(cur) = self.current_match else {
            return Ok(None);
        };
        let Some(next_t) = cur.checked_add(1) else {
            self.current_match = None;
            return Ok(None);
        };
        self.leapfrog_from(next_t, factory, mem, on_step)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_dfs_step(
    levels: &mut [LevelState],
    num_vars: usize,
    d: &mut usize,
    need_enter: &mut bool,
    assn: &mut [u64],
    level0_bounds: Option<(u64, u64)>,
    factory: &dyn CursorFactory,
    mem: &mut MemoryScopeGuard,
    on_step: &mut dyn FnMut() -> Result<(), ExprError>,
) -> Result<bool, ExprError> {
    loop {
        on_step()?;
        let next_val = if *need_enter {
            let bnd = if *d == 0 { level0_bounds } else { None };
            levels[*d].enter_and_first(assn, bnd, factory, mem, on_step)?
        } else {
            levels[*d].advance_next(factory, mem, on_step)?
        };
        if let Some(v) = next_val {
            assn[*d] = v;
            if *d + 1 == num_vars {
                *need_enter = false;
                return Ok(true);
            }
            *d += 1;
            *need_enter = true;
        } else {
            if *d == 0 {
                return Ok(false);
            }
            *d -= 1;
            *need_enter = false;
        }
    }
}

pub(crate) struct SerialSeekWcoj {
    blueprint: SeekWcojBlueprint,
    levels: Vec<LevelState>,
    assn: Vec<u64>,
    d: usize,
    need_enter: bool,
    exhausted: bool,
    mem: MemoryScopeGuard,
}

impl SerialSeekWcoj {
    fn open<G: Graph>(bp: SeekWcojBlueprint, graph: &G) -> Result<Self, ExprError> {
        let mut levels = Vec::with_capacity(bp.num_vars);
        for specs in &bp.levels {
            let mut parts = Vec::with_capacity(specs.len());
            for sp in specs {
                parts.push(LevelParticipant::instantiate(bp.g_id, sp.clone(), graph)?);
            }
            levels.push(LevelState::new(parts));
        }
        let n = bp.num_vars;
        Ok(Self {
            blueprint: bp,
            levels,
            assn: vec![SLOT_UNBOUND.0; n],
            d: 0,
            need_enter: true,
            exhausted: false,
            mem: MemoryScopeGuard::new(),
        })
    }

    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.exhausted {
            return Ok(false);
        }
        let num_vars = self.blueprint.num_vars;
        // 通过局部借用避免同时可变借用 env 与 self.mem
        let graph = env.graph;
        let state = &mut *env.state;
        let mut step_cb = || -> Result<(), ExprError> {
            let n = state.work_ticks.wrapping_add(1);
            state.work_ticks = n;
            if n & 1023 == 0 {
                let mut cancelled = false;
                crate::exec::guard::check(&mut cancelled)?;
                if !cancelled && crate::exec::physical::WallInstant::now() > state.exec_deadline {
                    return Err(ExprError::ResourceLimit(format!(
                        "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
                        crate::exec::physical::MAX_EXEC_WALLCLOCK
                    )));
                }
            }
            Ok(())
        };
        let matched = run_dfs_step(
            &mut self.levels,
            num_vars,
            &mut self.d,
            &mut self.need_enter,
            &mut self.assn,
            None,
            graph,
            &mut self.mem,
            &mut step_cb,
        )?;
        if !matched {
            self.exhausted = true;
            self.mem.adjust_to(0)?;
            return Ok(false);
        }
        out.clear();
        for (idx, maybe_slot) in self.blueprint.var_slots.iter().enumerate() {
            if let Some(slot) = *maybe_slot {
                out.set(slot, SlotVal(self.assn[idx]));
            }
        }
        env.row_checkpoint()?;
        Ok(true)
    }
}

pub(crate) enum SeekWcojStream {
    Serial(Box<SerialSeekWcoj>),
    Parallel(Box<ParallelSeekWcojStream>),
    Empty,
}

impl SeekWcojStream {
    pub(crate) fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        match self {
            Self::Empty => Ok(false),
            Self::Serial(s) => s.next_row(env, out),
            Self::Parallel(p) => p.next_row(env, out),
        }
    }
}

pub(crate) fn try_open_seek_wcoj_stream<G: Graph>(
    atoms: &[TriplePattern],
    var_order: &[Variable],
    graph_name: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<SeekWcojStream>, ExprError> {
    if var_order.is_empty() || !env.graph.supports_native_seek_wcoj() {
        return Ok(None);
    }
    let single_g_owned: Option<NamedNode> = match env.state.effective_default(graph_name) {
        ConcreteGraph::Empty => return Ok(Some(SeekWcojStream::Empty)),
        ConcreteGraph::Single(opt) => opt.cloned(),
        ConcreteGraph::Complex => return Ok(None),
    };
    let bp = match compile_seek_wcoj_blueprint(
        atoms,
        var_order,
        graph_name,
        single_g_owned.as_ref(),
        env,
    )? {
        WcojPlanOutcome::Empty => return Ok(Some(SeekWcojStream::Empty)),
        WcojPlanOutcome::Fallback => return Ok(None),
        WcojPlanOutcome::Ready(b) => b,
    };

    if let Some(handle) = should_use_parallel_wcoj(&bp, env) {
        if let Some(par) = ParallelSeekWcojStream::open(bp.clone(), handle, env)? {
            return Ok(Some(SeekWcojStream::Parallel(Box::new(par))));
        }
    }
    Ok(Some(SeekWcojStream::Serial(Box::new(
        SerialSeekWcoj::open(bp, env.graph)?,
    ))))
}
