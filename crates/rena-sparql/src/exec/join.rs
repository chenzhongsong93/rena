//! join 算法执行（批 D T4，ADR-D4；深查 08 §10.3 v1 范围）
//!
//! - `IndexNestedLoop`：左行逐行驱动右支执行；右支为 IndexScan 时把左行已绑定变量
//!   原样下推为 `Graph::quads` 过滤条件（"索引"语义，功能详细设计 §3.2）；
//! - `HashBuildLeftProbeRight`：左表建哈希、右表探测（v1 计划器不生成——BGP 折叠
//!   恒为 IndexNestedLoop，本臂为 T5 优化器回填 keys 后启用；接口先行完整）；
//! - `LeapfrogTriejoin`：WCOJ 占位（ADR-D7，v3）——v1 计划器不生成；防御性回退
//!   到嵌套循环，不 panic（不变量 8）。

use crate::algebra::{Expr, GraphName, TriplePattern, Variable};
use crate::error::ExprError;
use crate::exec::guard::{
    estimate_bindings_bytes, estimate_rows_bytes, MemoryScopeGuard, TrackedRows,
};
use crate::exec::physical::{self, ExecCtx, PhysicalOp};
use crate::exec::Bindings;
use rena_rdf::term::Term;
use rena_storage::Graph;
use std::collections::{HashMap, HashSet};

/// join 算法选择（v1 计划器恒生成 IndexNestedLoop；keys 由 T5 优化器回填）
#[derive(Debug, Clone)]
pub enum JoinAlgorithm {
    /// 左表按 keys 建哈希，右表逐行探测
    HashBuildLeftProbeRight { keys: Vec<Variable> },
    /// 左行逐行驱动右支（右支 IndexScan 时已绑定变量下推索引）
    IndexNestedLoop { keys: Vec<Variable> },
    /// v3 WCOJ 占位（ADR-D7）——v1 计划器不生成；执行遇此防御性回退嵌套循环
    LeapfrogTriejoin { variable_order: Vec<Variable> },
}

/// 统一借用/所有权左行抽象：仅在物理执行栈交出所有权时按值消费左行，消除 1:1 连接冗余克隆
pub(crate) enum LeftRow<'a> {
    Borrowed(&'a Bindings),
    Owned(Bindings),
}

impl LeftRow<'_> {
    #[inline]
    pub(crate) fn as_ref(&self) -> &Bindings {
        match self {
            Self::Borrowed(r) => r,
            Self::Owned(r) => r,
        }
    }

    #[inline]
    fn merge_into(self, rrow: Bindings) -> Bindings {
        match self {
            Self::Borrowed(r) => merge(r, &rrow),
            Self::Owned(r) => merge_owned(r, rrow),
        }
    }

    #[inline]
    fn merge_into_ref(self, rrow: &Bindings) -> Bindings {
        match self {
            Self::Borrowed(r) => merge(r, rrow),
            Self::Owned(r) => merge_move_left(r, rrow),
        }
    }

    #[inline]
    pub(crate) fn into_bindings(self) -> Bindings {
        match self {
            Self::Borrowed(r) => r.clone(),
            Self::Owned(r) => r,
        }
    }

    #[inline]
    pub(crate) fn clone_bindings(&self) -> Bindings {
        match self {
            Self::Borrowed(r) => (*r).clone(),
            Self::Owned(r) => r.clone(),
        }
    }
}

fn charge_new_rows_delta(
    mem: &mut MemoryScopeGuard,
    extra_mem: &mut MemoryScopeGuard,
    freed_in: &mut u64,
    produced_out: &mut u64,
    in_bytes: u64,
    new_rows: &[Bindings],
) -> Result<(), ExprError> {
    if !mem.has_lease() {
        return Ok(());
    }
    *freed_in = freed_in.saturating_add(in_bytes);
    *produced_out = produced_out.saturating_add(estimate_rows_bytes(new_rows));
    let accounted = mem
        .total_accounted()
        .saturating_add(extra_mem.total_accounted());
    let needed = mem
        .total_accounted()
        .saturating_sub(*freed_in)
        .saturating_add(*produced_out);
    if needed > accounted {
        extra_mem.charge(needed - accounted)?;
    }
    Ok(())
}

/// 若 `op` 为由纯 `IndexScan` 叶子构成的 `Union` 树（2..=64 支），且每个叶子都至少与
/// `keys` 共享一个变量，则返回从左到右拍平后的叶子列表以支持逐行 INL 探测与流式 `LIMIT` 早停。
pub(crate) fn collect_probeable_union_scans<'a>(
    op: &'a PhysicalOp,
    keys: &[Variable],
) -> Option<Vec<(&'a TriplePattern, &'a GraphName)>> {
    if keys.is_empty() || !matches!(op, PhysicalOp::Union(..)) {
        return None;
    }
    let key_names: HashSet<&str> = keys.iter().map(|k| k.0.as_str()).collect();
    let mut stack = vec![op];
    let mut leaves: Vec<(&'a TriplePattern, &'a GraphName)> = Vec::new();
    while let Some(cur) = stack.pop() {
        match cur {
            PhysicalOp::Union(l, r) => {
                stack.push(r);
                stack.push(l);
            }
            PhysicalOp::IndexScan { pattern, graph } => {
                if leaves.len() >= 64 {
                    return None;
                }
                let mut shares_key = false;
                if let crate::ast::TermPat::Var(v) = &pattern.s {
                    shares_key |= key_names.contains(v.as_str());
                }
                if let crate::ast::TermPat::Var(v) = &pattern.o {
                    shares_key |= key_names.contains(v.as_str());
                }
                if let crate::ast::PredicatePat::Path(crate::ast::PathExpr::Iri(v)) = &pattern.p {
                    if let Some(pvar) = v.strip_prefix('?') {
                        shares_key |= key_names.contains(pvar);
                    }
                }
                match graph {
                    GraphName::Variable(v) => {
                        shares_key |= key_names.contains(v.0.as_str());
                    }
                    GraphName::Enumerate { backfill: Some(h) } => {
                        shares_key |= key_names.contains(h.0.as_str());
                    }
                    _ => {}
                }
                if !shares_key {
                    return None;
                }
                leaves.push((pattern, graph));
            }
            _ => return None,
        }
    }
    (leaves.len() >= 2).then_some(leaves)
}

#[inline]
fn extract_composite_key(row: &Bindings, keys: &[&Variable]) -> Vec<Option<Term>> {
    keys.iter()
        .map(|v| row.get(&v.0).map(physical::canonical_term_for_key))
        .collect()
}

fn execute_hash_join_with_key<K, F, G: Graph>(
    left: &[Bindings],
    rrows: &[Bindings],
    key_of: F,
    ctx: &ExecCtx<'_, G>,
) -> Result<TrackedRows, ExprError>
where
    K: Eq + std::hash::Hash,
    F: Fn(&Bindings) -> K,
{
    // `#148`（H8）：HashJoin build 表扩容前按实际估算字节预扣，退出作用域自动核销
    let mut build_mem = MemoryScopeGuard::new();
    let est_build = (left.len() as u64).saturating_mul(96);
    build_mem.charge(est_build)?;
    let mut hash: HashMap<K, Vec<&Bindings>> = HashMap::with_capacity(left.len());
    for lrow in left {
        ctx.tick_checkpoint()?;
        hash.entry(key_of(lrow)).or_default().push(lrow);
    }
    let mut out_mem = MemoryScopeGuard::new();
    let mut out = Vec::new();
    for rrow in rrows {
        ctx.tick_checkpoint()?;
        if let Some(matches) = hash.get(&key_of(rrow)) {
            for &lrow in matches {
                ctx.tick_checkpoint()?;
                // 防御性：keys 未覆盖全部共享变量时兼容检查兜底，不静默错并
                if compatible_join(lrow, rrow) {
                    ctx.row_checkpoint()?;
                    let merged = merge(lrow, rrow);
                    out_mem.charge(estimate_bindings_bytes(&merged))?;
                    out.push(merged);
                }
            }
        }
    }
    out_mem.flush_pending()?;
    drop(hash);
    drop(build_mem);
    Ok(TrackedRows::new(out, out_mem))
}

/// W3C `UNDEF` 安全的哈希连接：优先选用双侧全绑定键；若键列存在未绑定行（`UNDEF` / `OPTIONAL`），
/// 选用覆盖率最高的单键将 `left` 切分为 `bound_map` + `unbound_vec`（避免旧哈希键把 `None` 与 `Some` 错分桶）。
fn execute_hash_join<G: Graph>(
    left: TrackedRows,
    right_op: &PhysicalOp,
    keys: &[Variable],
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    if left.rows.is_empty() && !physical::op_may_raise_query_error(right_op) {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    // 持 left.mem 执行右支，确保 Join(Group1, Group2) 两支峰值在同一全球池窗口并发受控
    let TrackedRows {
        rows: rrows,
        mem: _right_mem,
    } = physical::execute_guarded_at(right_op, ctx, depth)?;
    let left_rows = &left.rows;
    if left_rows.is_empty() || rrows.is_empty() {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let strict_keys: Vec<&Variable> = keys
        .iter()
        .filter(|k| {
            left_rows.iter().all(|r| r.contains_key(&k.0))
                && rrows.iter().all(|r| r.contains_key(&k.0))
        })
        .collect();
    if strict_keys.len() == 1 {
        let kv = strict_keys[0].0.as_str();
        return execute_hash_join_with_key(
            left_rows,
            &rrows,
            |row| row.get(kv).map(physical::canonical_term_for_key),
            ctx,
        );
    }
    if strict_keys.len() > 1 {
        return execute_hash_join_with_key(
            left_rows,
            &rrows,
            |row| extract_composite_key(row, &strict_keys),
            ctx,
        );
    }

    let best_key = keys
        .iter()
        .map(|k| {
            let lb = left_rows.iter().filter(|r| r.contains_key(&k.0)).count();
            let rb = rrows.iter().filter(|r| r.contains_key(&k.0)).count();
            (k.0.as_str(), lb.saturating_mul(rb))
        })
        .filter(|(_, score)| *score > 0)
        .max_by(|(ka, sa), (kb, sb)| sa.cmp(sb).then_with(|| kb.cmp(ka)))
        .map(|(k, _)| k);

    let Some(kv) = best_key else {
        let mut out_mem = MemoryScopeGuard::new();
        let mut out = Vec::new();
        for lrow in left_rows {
            ctx.tick_checkpoint()?;
            for rrow in &rrows {
                ctx.tick_checkpoint()?;
                if compatible_join(lrow, rrow) {
                    ctx.row_checkpoint()?;
                    let merged = merge(lrow, rrow);
                    out_mem.charge(estimate_bindings_bytes(&merged))?;
                    out.push(merged);
                }
            }
        }
        out_mem.flush_pending()?;
        return Ok(TrackedRows::new(out, out_mem));
    };

    let mut build_mem = MemoryScopeGuard::new();
    build_mem.charge((left_rows.len() as u64).saturating_mul(96))?;
    let mut left_bound: HashMap<Term, Vec<&Bindings>> = HashMap::with_capacity(left_rows.len());
    let mut left_unbound: Vec<&Bindings> = Vec::new();
    for lrow in left_rows {
        ctx.tick_checkpoint()?;
        match lrow.get(kv) {
            Some(t) => left_bound
                .entry(physical::canonical_term_for_key(t))
                .or_default()
                .push(lrow),
            None => left_unbound.push(lrow),
        }
    }
    let mut out_mem = MemoryScopeGuard::new();
    let mut out = Vec::new();
    for rrow in &rrows {
        ctx.tick_checkpoint()?;
        match rrow.get(kv) {
            Some(rt) => {
                let ck = physical::canonical_term_for_key(rt);
                if let Some(matches) = left_bound.get(&ck) {
                    for &lrow in matches {
                        ctx.tick_checkpoint()?;
                        if compatible_join(lrow, rrow) {
                            ctx.row_checkpoint()?;
                            let merged = merge(lrow, rrow);
                            out_mem.charge(estimate_bindings_bytes(&merged))?;
                            out.push(merged);
                        }
                    }
                }
                for &lrow in &left_unbound {
                    ctx.tick_checkpoint()?;
                    if compatible_join(lrow, rrow) {
                        ctx.row_checkpoint()?;
                        let merged = merge(lrow, rrow);
                        out_mem.charge(estimate_bindings_bytes(&merged))?;
                        out.push(merged);
                    }
                }
            }
            None => {
                for lrow in left_rows {
                    ctx.tick_checkpoint()?;
                    if compatible_join(lrow, rrow) {
                        ctx.row_checkpoint()?;
                        let merged = merge(lrow, rrow);
                        out_mem.charge(estimate_bindings_bytes(&merged))?;
                        out.push(merged);
                    }
                }
            }
        }
    }
    out_mem.flush_pending()?;
    Ok(TrackedRows::new(out, out_mem))
}

fn execute_union_inl_join<'a, I, G: Graph>(
    left: I,
    mut left_mem: MemoryScopeGuard,
    branches: &[(&TriplePattern, &GraphName)],
    ctx: &ExecCtx<'_, G>,
) -> Result<TrackedRows, ExprError>
where
    I: IntoIterator<Item = LeftRow<'a>>,
{
    let prepared: Vec<(&TriplePattern, &GraphName, physical::PreparedRightProbe<'_>)> = branches
        .iter()
        .map(|&(pat, g)| (pat, g, physical::prepare_direct_scan_probe(pat, g, ctx)))
        .collect();
    if prepared
        .iter()
        .all(|(_, _, p)| matches!(p, physical::PreparedRightProbe::Empty))
    {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let track = left_mem.has_lease();
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out = Vec::new();
    for lrow in left {
        ctx.tick_checkpoint()?;
        let in_bytes = if track {
            estimate_bindings_bytes(lrow.as_ref())
        } else {
            0
        };
        let row_start = out.len();
        let lr = lrow.as_ref();
        for &(pat, graph, ref probe) in &prepared {
            ctx.tick_checkpoint()?;
            if matches!(probe, physical::PreparedRightProbe::Empty) {
                continue;
            }
            if probe.is_ready() {
                let mut slot = Some(LeftRow::Borrowed(lr));
                if physical::try_probe_direct_row(&mut slot, probe, false, ctx, |row| {
                    out.push(row)
                })? {
                    continue;
                }
            }
            let rrows = physical::execute_scan(pat, graph, ctx, Some(lr), None)?;
            for rrow in rrows {
                ctx.tick_checkpoint()?;
                if compatible_join(lr, &rrow) {
                    ctx.row_checkpoint()?;
                    out.push(merge(lr, &rrow));
                }
            }
        }
        charge_new_rows_delta(
            &mut left_mem,
            &mut extra_mem,
            &mut freed_in,
            &mut produced_out,
            in_bytes,
            &out[row_start..],
        )?;
    }
    if track {
        left_mem.absorb(extra_mem)?;
        left_mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out, left_mem))
}

fn execute_inl_join<'a, I, G: Graph>(
    left: I,
    mut left_mem: MemoryScopeGuard,
    right_op: &PhysicalOp,
    keys: &[Variable],
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError>
where
    I: IntoIterator<Item = LeftRow<'a>>,
{
    let direct_probe = if let PhysicalOp::IndexScan { pattern, graph } = right_op {
        Some(physical::prepare_direct_scan_probe(pattern, graph, ctx))
    } else {
        None
    };
    if matches!(direct_probe, Some(physical::PreparedRightProbe::Empty)) {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let track = left_mem.has_lease();
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out = Vec::new();
    // 批 BF（ADR-BF3）：右支 IndexScan 且带键时，合并只校验 keys 外
    // 共享变量——下推扫描已按左行 keys 变量过滤；无键或非 IndexScan 右支
    // 维持全量兼容检查
    let keyed_scan = !keys.is_empty() && matches!(right_op, PhysicalOp::IndexScan { .. });
    for lrow in left {
        ctx.tick_checkpoint()?;
        let in_bytes = if track {
            estimate_bindings_bytes(lrow.as_ref())
        } else {
            0
        };
        let row_start = out.len();
        let mut lrow_slot = Some(lrow);
        if let Some(ref probe) = direct_probe {
            if probe.is_ready()
                && physical::try_probe_direct_row(&mut lrow_slot, probe, false, ctx, |row| {
                    out.push(row)
                })?
            {
                charge_new_rows_delta(
                    &mut left_mem,
                    &mut extra_mem,
                    &mut freed_in,
                    &mut produced_out,
                    in_bytes,
                    &out[row_start..],
                )?;
                continue;
            }
        }
        let lrow = lrow_slot.expect("unconsumed left row");
        let rrows = match right_op {
            PhysicalOp::IndexScan { pattern, graph } => {
                // join 右支为全量消费点（ADR-Q2-5 白名单外）：cap 恒 None
                physical::execute_scan(pattern, graph, ctx, Some(lrow.as_ref()), None)?
            }
            _ => physical::execute_guarded_at(right_op, ctx, depth)?.rows,
        };
        let mut pending: Option<Bindings> = None;
        for rrow in rrows {
            ctx.tick_checkpoint()?;
            let ok = if keyed_scan {
                compatible_except_keys(lrow.as_ref(), &rrow, keys)
            } else {
                compatible_join(lrow.as_ref(), &rrow)
            };
            if ok {
                if let Some(prev) = pending.replace(rrow) {
                    ctx.row_checkpoint()?;
                    out.push(merge(lrow.as_ref(), &prev));
                }
            }
        }
        if let Some(last_rrow) = pending {
            ctx.row_checkpoint()?;
            out.push(lrow.merge_into(last_rrow));
        }
        charge_new_rows_delta(
            &mut left_mem,
            &mut extra_mem,
            &mut freed_in,
            &mut produced_out,
            in_bytes,
            &out[row_start..],
        )?;
    }
    if track {
        left_mem.absorb(extra_mem)?;
        left_mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out, left_mem))
}

fn execute_unkeyed_right_join<'a, I, G: Graph>(
    has_left: bool,
    left: I,
    mut left_mem: MemoryScopeGuard,
    right_op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError>
where
    I: IntoIterator<Item = LeftRow<'a>>,
{
    if !has_left && !physical::op_may_raise_query_error(right_op) {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let TrackedRows {
        rows: rrows,
        mem: _right_mem,
    } = physical::execute_guarded_at(right_op, ctx, depth)?;
    if !has_left || rrows.is_empty() {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let track = left_mem.has_lease();
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out = Vec::new();
    for lrow in left {
        ctx.tick_checkpoint()?;
        let in_bytes = if track {
            estimate_bindings_bytes(lrow.as_ref())
        } else {
            0
        };
        let row_start = out.len();
        let mut pending: Option<&Bindings> = None;
        for rrow in &rrows {
            ctx.tick_checkpoint()?;
            if compatible_join(lrow.as_ref(), rrow) {
                if let Some(prev) = pending.replace(rrow) {
                    ctx.row_checkpoint()?;
                    out.push(merge(lrow.as_ref(), prev));
                }
            }
        }
        if let Some(last_rrow) = pending {
            ctx.row_checkpoint()?;
            out.push(lrow.merge_into_ref(last_rrow));
        }
        charge_new_rows_delta(
            &mut left_mem,
            &mut extra_mem,
            &mut freed_in,
            &mut produced_out,
            in_bytes,
            &out[row_start..],
        )?;
    }
    if track {
        left_mem.absorb(extra_mem)?;
        left_mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out, left_mem))
}

/// 等值 join：左侧已物化行 × 右侧算子（逐左行执行右支）。
/// 批 J T1：physical::execute Result 化后，右支表达式错误经 `?` 传播
/// （UnknownFunction 查询级；值类型错误在右支内部各落点已按现状回落）
pub fn execute_join<G: Graph>(
    left: &[Bindings],
    right_op: &PhysicalOp,
    alg: &JoinAlgorithm,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    if let PhysicalOp::Service {
        silent,
        endpoint,
        inner,
    } = right_op
    {
        return crate::exec::service::execute_service_join(left, *silent, endpoint, inner, ctx);
    }
    if left.is_empty() && !physical::op_may_raise_query_error(right_op) {
        return Ok(Vec::new());
    }
    execute_join_tracked(TrackedRows::untracked(left.to_vec()), right_op, alg, ctx, 0)
        .map(|t| t.rows)
}

/// 按值消费 `left` 及其作用域内存守卫的等值 join 入口
pub(crate) fn execute_join_tracked<G: Graph>(
    left: TrackedRows,
    right_op: &PhysicalOp,
    alg: &JoinAlgorithm,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    if let PhysicalOp::Service {
        silent,
        endpoint,
        inner,
    } = right_op
    {
        let rows =
            crate::exec::service::execute_service_join(&left.rows, *silent, endpoint, inner, ctx)?;
        drop(left);
        let mut mem = MemoryScopeGuard::new();
        if mem.has_lease() {
            mem.charge(estimate_rows_bytes(&rows))?;
            mem.flush_pending()?;
        }
        return Ok(TrackedRows::new(rows, mem));
    }
    if left.rows.is_empty() && !physical::op_may_raise_query_error(right_op) {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    match alg {
        JoinAlgorithm::IndexNestedLoop { keys } => {
            if let Some(branches) = collect_probeable_union_scans(right_op, keys) {
                return execute_union_inl_join(
                    left.rows.into_iter().map(LeftRow::Owned),
                    left.mem,
                    &branches,
                    ctx,
                );
            }
            if !keys.is_empty() && !matches!(right_op, PhysicalOp::IndexScan { .. }) {
                return execute_hash_join(left, right_op, keys, ctx, depth);
            }
            if keys.is_empty() && !matches!(right_op, PhysicalOp::IndexScan { .. }) {
                let has_left = !left.rows.is_empty();
                return execute_unkeyed_right_join(
                    has_left,
                    left.rows.into_iter().map(LeftRow::Owned),
                    left.mem,
                    right_op,
                    ctx,
                    depth,
                );
            }
            execute_inl_join(
                left.rows.into_iter().map(LeftRow::Owned),
                left.mem,
                right_op,
                keys,
                ctx,
                depth,
            )
        }
        JoinAlgorithm::HashBuildLeftProbeRight { keys } => {
            execute_hash_join(left, right_op, keys, ctx, depth)
        }
        JoinAlgorithm::LeapfrogTriejoin { .. } => execute_join_tracked(
            left,
            right_op,
            &JoinAlgorithm::IndexNestedLoop { keys: vec![] },
            ctx,
            depth,
        ),
    }
}

/// 批 BJ（ADR-BJ2，R2）：LeftJoin 小左行集下推阈值——左行数 ≤ 此值时走
/// 逐左行索引下推点查（每行一次 (g,s,p) 前缀扫描，命中仅数行），避免右支
/// 整桶无绑定物化（桶全量 decode + Bindings 分配；基准 Q2 形态：
/// 12 行左 × 34k 桶 = 右侧 ~10 万行物化占 1.2s）。大左行集走 hash 桶路径
/// （O(L+R)）。两路语义逐字一致（compatible + 过滤表达式 + 无匹配保留左行）。
const LEFT_JOIN_PUSHDOWN_MAX_LEFT: usize = 128;

fn emit_left_join_matches<'a, R, G: Graph>(
    lrow: LeftRow<'a>,
    candidates: R,
    expr: Option<&Expr>,
    ctx: &ExecCtx<'_, G>,
    out: &mut Vec<Bindings>,
) -> Result<(), ExprError>
where
    R: IntoIterator<Item = &'a Bindings>,
{
    if expr.is_none() {
        let mut pending: Option<&'a Bindings> = None;
        for rrow in candidates {
            ctx.tick_checkpoint()?;
            if compatible_join(lrow.as_ref(), rrow) {
                if let Some(prev) = pending.replace(rrow) {
                    ctx.row_checkpoint()?;
                    out.push(merge(lrow.as_ref(), prev));
                }
            }
        }
        ctx.row_checkpoint()?;
        match pending {
            Some(last_rrow) => out.push(lrow.merge_into_ref(last_rrow)),
            None => out.push(lrow.into_bindings()),
        }
        return Ok(());
    }
    let filter_expr = expr.expect("checked Some above");
    let mut matched = false;
    for rrow in candidates {
        ctx.tick_checkpoint()?;
        if compatible_join(lrow.as_ref(), rrow) {
            let merged = merge(lrow.as_ref(), rrow);
            if physical::eval_filter(filter_expr, &merged, ctx)? {
                ctx.row_checkpoint()?;
                out.push(merged);
                matched = true;
            }
        }
    }
    if !matched {
        ctx.row_checkpoint()?;
        out.push(lrow.into_bindings());
    }
    Ok(())
}

fn execute_left_join_buckets_safe<'a, I, G: Graph>(
    left: I,
    mut left_mem: MemoryScopeGuard,
    rrows: &[Bindings],
    kv: &str,
    expr: Option<&Expr>,
    ctx: &ExecCtx<'_, G>,
) -> Result<TrackedRows, ExprError>
where
    I: IntoIterator<Item = LeftRow<'a>>,
{
    let mut right_bound: HashMap<Term, Vec<&Bindings>> =
        HashMap::with_capacity(rrows.len().min(65_536));
    let mut right_unbound: Vec<&Bindings> = Vec::new();
    for rrow in rrows {
        ctx.tick_checkpoint()?;
        match rrow.get(kv) {
            Some(rt) => right_bound
                .entry(physical::canonical_term_for_key(rt))
                .or_default()
                .push(rrow),
            None => right_unbound.push(rrow),
        }
    }
    let track = left_mem.has_lease();
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out = Vec::new();
    for lrow in left {
        ctx.tick_checkpoint()?;
        let in_bytes = if track {
            estimate_bindings_bytes(lrow.as_ref())
        } else {
            0
        };
        let row_start = out.len();
        match lrow.as_ref().get(kv) {
            Some(lt) => {
                let ck = physical::canonical_term_for_key(lt);
                if let Some(cands) = right_bound.get(&ck) {
                    emit_left_join_matches(
                        lrow,
                        cands.iter().copied().chain(right_unbound.iter().copied()),
                        expr,
                        ctx,
                        &mut out,
                    )?;
                } else if !right_unbound.is_empty() {
                    emit_left_join_matches(
                        lrow,
                        right_unbound.iter().copied(),
                        expr,
                        ctx,
                        &mut out,
                    )?;
                } else {
                    ctx.row_checkpoint()?;
                    out.push(lrow.into_bindings());
                }
            }
            None => {
                emit_left_join_matches(lrow, rrows.iter(), expr, ctx, &mut out)?;
            }
        }
        charge_new_rows_delta(
            &mut left_mem,
            &mut extra_mem,
            &mut freed_in,
            &mut produced_out,
            in_bytes,
            &out[row_start..],
        )?;
    }
    if track {
        left_mem.absorb(extra_mem)?;
        left_mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out, left_mem))
}

struct LeftJoinInput<'a, I> {
    len: usize,
    first: Option<&'a Bindings>,
    iter: I,
    mem: MemoryScopeGuard,
}

fn execute_left_join_impl<'a, I, G: Graph>(
    left_input: LeftJoinInput<'a, I>,
    right_op: &PhysicalOp,
    expr: Option<&Expr>,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError>
where
    I: IntoIterator<Item = LeftRow<'a>>,
{
    let LeftJoinInput {
        len: left_len,
        first: left_first,
        iter: left,
        mem: mut left_mem,
    } = left_input;
    if left_len == 0 && !physical::op_may_raise_query_error(right_op) {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let track = left_mem.has_lease();
    if let PhysicalOp::IndexScan { pattern, graph } = right_op {
        let probe = physical::prepare_direct_scan_probe(pattern, graph, ctx);
        if matches!(probe, physical::PreparedRightProbe::Empty) {
            ctx.check_graph_error()?;
            let mut out = Vec::with_capacity(left_len);
            for lrow in left {
                ctx.tick_checkpoint()?;
                ctx.row_checkpoint()?;
                out.push(lrow.into_bindings());
            }
            if track {
                left_mem.adjust_to(estimate_rows_bytes(&out))?;
            }
            return Ok(TrackedRows::new(out, left_mem));
        }
        let direct_selective_pushdown = expr.is_none()
            && left_len > 0
            && match &probe {
                physical::PreparedRightProbe::Ready {
                    g_id, p_ord, sv, ..
                } => {
                    if left_len <= LEFT_JOIN_PUSHDOWN_MAX_LEFT {
                        true
                    } else if left_first.is_some_and(|f| f.contains_key(*sv)) {
                        let c = ctx.graph.count_pred_up_to(*g_id, *p_ord, left_len * 2 + 1);
                        ctx.check_graph_error()?;
                        c.is_some_and(|n| n > left_len * 2)
                    } else {
                        false
                    }
                }
                physical::PreparedRightProbe::ReadyOpenPred { sv, .. } => {
                    left_len <= LEFT_JOIN_PUSHDOWN_MAX_LEFT
                        || left_first.is_some_and(|f| f.contains_key(*sv))
                }
                _ => false,
            };
        if direct_selective_pushdown {
            let mut extra_mem = MemoryScopeGuard::new();
            let mut freed_in = 0u64;
            let mut produced_out = 0u64;
            let mut out = Vec::with_capacity(left_len);
            for lrow in left {
                ctx.tick_checkpoint()?;
                let in_bytes = if track {
                    estimate_bindings_bytes(lrow.as_ref())
                } else {
                    0
                };
                let row_start = out.len();
                let mut lrow_slot = Some(lrow);
                if physical::try_probe_direct_row(&mut lrow_slot, &probe, true, ctx, |row| {
                    out.push(row)
                })? {
                    charge_new_rows_delta(
                        &mut left_mem,
                        &mut extra_mem,
                        &mut freed_in,
                        &mut produced_out,
                        in_bytes,
                        &out[row_start..],
                    )?;
                    continue;
                }
                let lrow = lrow_slot.expect("unconsumed left row");
                let rrows = physical::execute_scan(pattern, graph, ctx, Some(lrow.as_ref()), None)?;
                let mut pending: Option<Bindings> = None;
                for rrow in rrows {
                    ctx.tick_checkpoint()?;
                    if compatible_join(lrow.as_ref(), &rrow) {
                        if let Some(prev) = pending.replace(rrow) {
                            ctx.row_checkpoint()?;
                            out.push(merge(lrow.as_ref(), &prev));
                        }
                    }
                }
                ctx.row_checkpoint()?;
                match pending {
                    Some(last_rrow) => out.push(lrow.merge_into(last_rrow)),
                    None => out.push(lrow.into_bindings()),
                }
                charge_new_rows_delta(
                    &mut left_mem,
                    &mut extra_mem,
                    &mut freed_in,
                    &mut produced_out,
                    in_bytes,
                    &out[row_start..],
                )?;
            }
            if track {
                left_mem.absorb(extra_mem)?;
                left_mem.adjust_to(produced_out)?;
            }
            return Ok(TrackedRows::new(out, left_mem));
        }
        if left_len > 0 && left_len <= LEFT_JOIN_PUSHDOWN_MAX_LEFT {
            // ① 小左行集：逐行下推点查
            let mut extra_mem = MemoryScopeGuard::new();
            let mut freed_in = 0u64;
            let mut produced_out = 0u64;
            let mut out = Vec::new();
            for lrow in left {
                ctx.tick_checkpoint()?;
                let in_bytes = if track {
                    estimate_bindings_bytes(lrow.as_ref())
                } else {
                    0
                };
                let row_start = out.len();
                let rrows = physical::execute_scan(pattern, graph, ctx, Some(lrow.as_ref()), None)?;
                if expr.is_none() {
                    let mut pending: Option<Bindings> = None;
                    for rrow in rrows {
                        ctx.tick_checkpoint()?;
                        if compatible_join(lrow.as_ref(), &rrow) {
                            if let Some(prev) = pending.replace(rrow) {
                                ctx.row_checkpoint()?;
                                out.push(merge(lrow.as_ref(), &prev));
                            }
                        }
                    }
                    ctx.row_checkpoint()?;
                    match pending {
                        Some(last_rrow) => out.push(lrow.merge_into(last_rrow)),
                        None => out.push(lrow.into_bindings()),
                    }
                } else {
                    emit_left_join_matches(lrow, rrows.iter(), expr, ctx, &mut out)?;
                }
                charge_new_rows_delta(
                    &mut left_mem,
                    &mut extra_mem,
                    &mut freed_in,
                    &mut produced_out,
                    in_bytes,
                    &out[row_start..],
                )?;
            }
            if track {
                left_mem.absorb(extra_mem)?;
                left_mem.adjust_to(produced_out)?;
            }
            return Ok(TrackedRows::new(out, left_mem));
        }
    }
    let TrackedRows {
        rows: rrows,
        mem: _right_mem,
    } = physical::execute_guarded_at(right_op, ctx, depth)?;
    if rrows.is_empty() {
        let mut out = Vec::with_capacity(left_len);
        for lrow in left {
            ctx.tick_checkpoint()?;
            ctx.row_checkpoint()?;
            out.push(lrow.into_bindings());
        }
        if track {
            left_mem.adjust_to(estimate_rows_bytes(&out))?;
        }
        return Ok(TrackedRows::new(out, left_mem));
    }
    if left_len > 0 && left_len.saturating_mul(rrows.len()) > 64 {
        if let Some(first) = left_first {
            let rvars = physical::op_output_vars(right_op);
            let best_key = rvars
                .iter()
                .filter(|v| first.contains_key(v.as_str()))
                .map(|v| {
                    let cnt = rrows.iter().filter(|r| r.contains_key(v.as_str())).count();
                    (v.as_str(), cnt)
                })
                .filter(|(_, cnt)| *cnt > 0)
                .max_by(|(va, ca), (vb, cb)| ca.cmp(cb).then_with(|| vb.cmp(va)))
                .map(|(v, _)| v);
            if let Some(kv) = best_key {
                return execute_left_join_buckets_safe(left, left_mem, &rrows, kv, expr, ctx);
            }
        }
    }
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out = Vec::new();
    for lrow in left {
        ctx.tick_checkpoint()?;
        let in_bytes = if track {
            estimate_bindings_bytes(lrow.as_ref())
        } else {
            0
        };
        let row_start = out.len();
        emit_left_join_matches(lrow, rrows.iter(), expr, ctx, &mut out)?;
        charge_new_rows_delta(
            &mut left_mem,
            &mut extra_mem,
            &mut freed_in,
            &mut produced_out,
            in_bytes,
            &out[row_start..],
        )?;
    }
    if track {
        left_mem.absorb(extra_mem)?;
        left_mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out, left_mem))
}

/// LeftJoin（OPTIONAL）：左侧行全保留——右侧有兼容行且（若有）过滤表达式通过则
/// 合并输出；全部不匹配则原样输出左行。
pub fn execute_left_join<G: Graph>(
    left: &[Bindings],
    right_op: &PhysicalOp,
    expr: Option<&Expr>,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    if let PhysicalOp::Service {
        silent,
        endpoint,
        inner,
    } = right_op
    {
        return crate::exec::service::execute_service_left_join(
            left, expr, *silent, endpoint, inner, ctx,
        );
    }
    execute_left_join_impl(
        LeftJoinInput {
            len: left.len(),
            first: left.first(),
            iter: left.iter().map(LeftRow::Borrowed),
            mem: MemoryScopeGuard::new(),
        },
        right_op,
        expr,
        ctx,
        0,
    )
    .map(|t| t.rows)
}

/// 按值消费 `left` 及其作用域内存守卫的 LeftJoin 入口
pub(crate) fn execute_left_join_tracked<G: Graph>(
    left: TrackedRows,
    right_op: &PhysicalOp,
    expr: Option<&Expr>,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    if let PhysicalOp::Service {
        silent,
        endpoint,
        inner,
    } = right_op
    {
        let rows = crate::exec::service::execute_service_left_join(
            &left.rows, expr, *silent, endpoint, inner, ctx,
        )?;
        drop(left);
        let mut mem = MemoryScopeGuard::new();
        if mem.has_lease() {
            mem.charge(estimate_rows_bytes(&rows))?;
            mem.flush_pending()?;
        }
        return Ok(TrackedRows::new(rows, mem));
    }
    let left_len = left.rows.len();
    let left_first = left.rows.first().cloned();
    execute_left_join_impl(
        LeftJoinInput {
            len: left_len,
            first: left_first.as_ref(),
            iter: left.rows.into_iter().map(LeftRow::Owned),
            mem: left.mem,
        },
        right_op,
        expr,
        ctx,
        depth,
    )
}

/// 共享变量取值一致判定
fn compatible_join(a: &Bindings, b: &Bindings) -> bool {
    physical::compatible(a, b)
}

/// 批 BF（ADR-BF3）：跳过 keys 内变量的兼容检查——IndexScan 右支带键
/// 下推时，扫描已按左行 keys 变量过滤（execute_scan 的 Some(lrow) 注入：
/// 键变量位 bind_pat 一致性检查 + 谓语变量位 p_filter），右行在这些键上
/// 必与左行相等；仅校验 keys 外的共享变量（如 GRAPH ?g 图变量——不在
/// bgp_shared_keys 键集内仍逐行校验）。语义等价：keys 变量等值已由扫描
/// 过滤保证（左行未绑定的键变量两检查本都不查）
fn compatible_except_keys(a: &Bindings, b: &Bindings, keys: &[Variable]) -> bool {
    for (k, v) in a {
        if keys.iter().any(|kv| kv.0 == *k) {
            continue;
        }
        if let Some(v2) = b.get(k) {
            if !physical::term_same_term(v, v2) {
                return false;
            }
        }
    }
    true
}

/// 合并两行（右行键覆盖左行同值键——兼容性已保证同键同值，覆盖安全）
fn merge(lrow: &Bindings, rrow: &Bindings) -> Bindings {
    let mut merged = lrow.clone();
    for (k, v) in rrow {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

/// 消费左右两行所有权合并（右行非共享键直接移入左行，零 HashMap/Term 克隆）
fn merge_owned(mut lrow: Bindings, rrow: Bindings) -> Bindings {
    for (k, v) in rrow {
        lrow.entry(k).or_insert(v);
    }
    lrow
}

/// 消费左行所有权并合并右行借用（仅克隆左行缺失的右行键）
fn merge_move_left(mut lrow: Bindings, rrow: &Bindings) -> Bindings {
    for (k, v) in rrow {
        if !lrow.contains_key(k) {
            lrow.insert(k.clone(), v.clone());
        }
    }
    lrow
}
