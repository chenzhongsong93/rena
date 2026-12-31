//! SERVICE 联邦真实执行面（批 CE-A1，ADR-CE2；P3 #4 移门回拉——批 D T4
//! mock 通路退役）。
//!
//! 架构：**零网络红线保持**（rena-sparql 无 HTTP 依赖）——远端调用经
//! [`ServiceExecutor`] trait 注入（ExecConfig.service_executor，同
//! score_registry/embedding_index 注入模式）；HTTP 实现归 rena-fuseki
//! 装配层（Wave 3），测试注入自宿主/Mock 实现。
//!
//! 执行语义：
//! - inner 物理计划**序列化回 SPARQL 文本**（`service_serialize` 子集；
//!   不可序列化形态 fail-closed Err——能力边界错误，SILENT 不吞，SPQ-264）；
//! - executor 调用错误 / 未注入 executor：SILENT → **单位空解**（单行零
//!   绑定 Bindings——W3C service6/7 语义锚：与外层 join 后外层行存活、
//!   远端变量未绑）；非 SILENT → Err 上抛（SPQ-257~261）；
//! - 远端结果与外层行按共享变量兼容 join（`physical::compatible` +
//!   merge，远端独有变量进结果行，SPQ-271）；
//! - 变量端点（`SERVICE ?ep`）：逐外层行解析（NamedNode 绑定 → 该行作
//!   下推源单次调用；未绑定/非 IRI → SILENT 存活 / 非 SILENT Err，SPQ-266/267）；
//! - VALUES 有界变量下推（恒不劣才注入，SPQ-268~270）：inner 产出变量中
//!   被**全部**外层行绑定且绑定值为 IRI/字面量者，去重投影注入
//!   `VALUES (?v…) {…}`——上限 256 行 / 1024 值，超上限不注入（退化为
//!   无下推调用 + 本地 join，语义逐字等价）。
//!
//! join 接线：Join 右支 Service → `execute_service_join`（join.rs 顶特判）；
//! LeftJoin 右支 Service → `execute_service_left_join`（OPTIONAL 面）；其余
//! 位置（Union 臂/顶层/左支）→ `execute_service` 单身份行路径。

use crate::algebra::Expr;
use crate::ast::TermPat;
use crate::error::ExprError;
use crate::exec::physical::{self, ExecCtx, PhysicalOp};
use crate::exec::service_serialize::serialize_body;
use crate::exec::Bindings;
use rena_rdf::serializer::canonical::write_term_canonical;
use rena_rdf::term::Term;
use rena_storage::Graph;
use std::collections::HashSet;

/// 远端 SPARQL 端点执行器（注入面——rena-sparql 零网络红线：HTTP 实现归
/// 装配层 rena-fuseki；w3c runner/测试注入自宿主实现）。
///
/// 契约：`query` 为完整 `SELECT * WHERE { … }` 文本（inner 子集序列化 +
/// 可选 VALUES 下推段）；返回远端求值绑定行。Err = 远端不可达/远端拒绝
/// （语义由调用点按 SILENT 裁决）。
pub trait ServiceExecutor: Send + Sync {
    fn execute(&self, endpoint: &str, query: &str) -> Result<Vec<Bindings>, ExprError>;
}

/// VALUES 下推行数上限（去重后投影行；超上限不注入 = 恒不劣回退）
pub(crate) const PUSHDOWN_MAX_ROWS: usize = 256;
/// VALUES 下推总值数上限（变量数 × 行数；超上限不注入）
pub(crate) const PUSHDOWN_MAX_VALUES: usize = 1024;

/// executor 调用单点：未注入 / 调用 Err 按 SILENT 语义裁决
/// （SILENT → 单位空解；非 SILENT → Err 上抛）
fn call_executor<G: Graph>(
    silent: bool,
    endpoint: &str,
    query: &str,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    let Some(exec) = ctx.service_executor else {
        if silent {
            return Ok(vec![Bindings::new()]);
        }
        return Err(ExprError::Value(format!(
            "SERVICE 未注入 ServiceExecutor（fail-closed：拒绝静默空结果）: {endpoint}"
        )));
    };
    match exec.execute(endpoint, query) {
        Ok(rows) => Ok(rows),
        Err(e) => {
            if silent {
                // SILENT 吞远端调用错误 → 单位空解（W3C service6/7 锚）
                Ok(vec![Bindings::new()])
            } else {
                Err(e)
            }
        }
    }
}

/// VALUES 下推段构造（恒不劣判据全满足才返回 Some）：
/// 变量 ∈ inner 可静态枚举产出集（Project/Group 边界保守放弃）∧ 被全部
/// 外层行绑定 ∧ 绑定值为 IRI/字面量（bnode 标签跨文档不保真、triple term
/// 注入面不收——保守排除）；去重投影行 ≤256 且 变量数×行数 ≤1024
fn pushdown_values(inner: &PhysicalOp, left: &[Bindings]) -> Option<String> {
    if left.is_empty() {
        return None;
    }
    let mut produced = HashSet::new();
    let mut ok = true;
    physical::phys_produce_vars(inner, &mut produced, &mut ok);
    if !ok {
        return None;
    }
    let mut vars: Vec<String> = produced
        .into_iter()
        .filter(|v| {
            left.iter().all(|r| {
                matches!(
                    r.get(v),
                    Some(Term::NamedNode(_)) | Some(Term::Literal { .. })
                )
            })
        })
        .collect();
    vars.sort();
    if vars.is_empty() {
        return None;
    }
    // 外层行投影去重（首见序保持——多重集语义无重复注入价值）
    let mut seen: HashSet<Vec<Term>> = HashSet::new();
    let mut rows: Vec<Vec<Term>> = Vec::new();
    for r in left {
        let tup: Vec<Term> = vars
            .iter()
            .map(|v| r.get(v).cloned().expect("全绑判据已检"))
            .collect();
        if seen.insert(tup.clone()) {
            rows.push(tup);
        }
    }
    if rows.len() > PUSHDOWN_MAX_ROWS || rows.len() * vars.len() > PUSHDOWN_MAX_VALUES {
        return None;
    }
    // 规范空白形态（SPQ-268/269 断言锚）：`VALUES (?a ?b) { (<x> <y>) … }`——
    // 变量空格分隔无尾挂、行间空格、行内项空格分隔无尾挂
    let vars_text: Vec<String> = vars.iter().map(|v| format!("?{v}")).collect();
    let mut s = format!("VALUES ({}) {{", vars_text.join(" "));
    for tup in &rows {
        let mut cells: Vec<String> = Vec::new();
        for t in tup {
            let mut buf: Vec<u8> = Vec::new();
            write_term_canonical(t, &mut buf)
                .map_err(|e| ExprError::Value(format!("VALUES 下推项写出失败: {e}")))
                .ok()?;
            cells.push(String::from_utf8(buf).ok()?);
        }
        s.push_str(&format!(" ({})", cells.join(" ")));
    }
    s.push_str(" }");
    Some(s)
}

/// 完整远端查询文本装配：inner 序列化体 + 可选 VALUES 下推段。
/// **序列化失败 = 能力边界 Err，SILENT 不吞**（fail-closed——半序列化
/// 静默退化会把「不支持」变成「错误结果」，SPQ-264 锁）
fn build_query_text(
    body: &str,
    inner: &PhysicalOp,
    left: &[Bindings],
) -> Result<String, ExprError> {
    let values = pushdown_values(inner, left).unwrap_or_default();
    if values.is_empty() {
        Ok(format!("SELECT * WHERE {{ {body} }}"))
    } else {
        Ok(format!("SELECT * WHERE {{ {body} {values} }}"))
    }
}

/// 序列化 inner 一次（变量端点逐行路径复用同一体——下推段逐行注入）
fn serialize_inner(inner: &PhysicalOp) -> Result<String, ExprError> {
    serialize_body(inner)
}

/// 兼容 join 合并（右行键覆盖左行同值键——compatible 已保证同键同值）
fn merge_rows(lrow: &Bindings, rrow: &Bindings) -> Bindings {
    let mut merged = lrow.clone();
    for (k, v) in rrow {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

/// 远端行集 × 外层行集兼容 join（共享变量等值合并；行产循环每行 checkpoint）
fn join_rows<G: Graph>(
    left: &[Bindings],
    rows: &[Bindings],
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    let mut out = Vec::new();
    for lrow in left {
        for rrow in rows {
            if physical::compatible(lrow, rrow) {
                ctx.row_checkpoint()?;
                out.push(merge_rows(lrow, rrow));
            }
        }
    }
    Ok(out)
}

/// 独立 SERVICE 求值（顶层/Union 臂/Join 左支）：单身份行为外层
pub fn execute_service<G: Graph>(
    silent: bool,
    endpoint: &TermPat,
    inner: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    execute_service_join(&[Bindings::new()], silent, endpoint, inner, ctx)
}

/// Join 右支 SERVICE：外层行集驱动。常量端点 = 单次调用（下推源 = 全量
/// 左行）+ 兼容 join；变量端点 = 逐行解析（未绑/非 IRI 行按 SILENT 裁决）
pub fn execute_service_join<G: Graph>(
    left: &[Bindings],
    silent: bool,
    endpoint: &TermPat,
    inner: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    match endpoint {
        TermPat::Iri(ep) => {
            if left.is_empty() {
                return Ok(Vec::new());
            }
            let body = serialize_inner(inner)?;
            let text = build_query_text(&body, inner, left)?;
            let rows = call_executor(silent, ep, &text, ctx)?;
            join_rows(left, &rows, ctx)
        }
        TermPat::Var(v) => {
            let body = serialize_inner(inner)?;
            let mut out = Vec::new();
            for lrow in left {
                match lrow.get(v) {
                    Some(Term::NamedNode(ep)) => {
                        let text = build_query_text(&body, inner, std::slice::from_ref(lrow))?;
                        let rows = call_executor(silent, ep.0.as_str(), &text, ctx)?;
                        for rrow in &rows {
                            if physical::compatible(lrow, rrow) {
                                ctx.row_checkpoint()?;
                                out.push(merge_rows(lrow, rrow));
                            }
                        }
                    }
                    // 端点变量未绑定 / 绑非 IRI：SILENT 存活、非 SILENT 报错
                    _ => {
                        if silent {
                            out.push(lrow.clone());
                        } else {
                            return Err(ExprError::Value(format!(
                                "SERVICE 端点变量 ?{v} 未绑定 IRI（非 SILENT 拒绝求值）"
                            )));
                        }
                    }
                }
            }
            Ok(out)
        }
        _ => {
            if silent {
                Ok(left.to_vec())
            } else {
                Err(ExprError::Value(
                    "SERVICE 端点非 IRI/变量形态（非 SILENT 拒绝求值）".to_string(),
                ))
            }
        }
    }
}

/// LeftJoin 右支 SERVICE（OPTIONAL 面）：右侧命中行合并 + 过滤表达式
/// 求值（活动图经调用方影子 ctx 携带——同 join::execute_left_join 口径）；
/// 全不匹配保留左行
pub fn execute_service_left_join<G: Graph>(
    left: &[Bindings],
    expr: Option<&Expr>,
    silent: bool,
    endpoint: &TermPat,
    inner: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    // 共享合并逻辑：rows = 远端行集；逐左行找兼容行 → expr 过滤 → 合并；
    // 无命中 → 左行原样保留
    let left_join_merge = |left: &[Bindings],
                           rows: &[Bindings],
                           ctx: &ExecCtx<'_, G>|
     -> Result<Vec<Bindings>, ExprError> {
        let mut out = Vec::new();
        for lrow in left {
            let mut matched = false;
            for rrow in rows {
                if physical::compatible(lrow, rrow) {
                    let merged = merge_rows(lrow, rrow);
                    let keep = match expr {
                        None => true,
                        Some(e) => physical::eval_filter(e, &merged, ctx)?,
                    };
                    if keep {
                        ctx.row_checkpoint()?;
                        out.push(merged);
                        matched = true;
                    }
                }
            }
            if !matched {
                out.push(lrow.clone());
            }
        }
        Ok(out)
    };
    match endpoint {
        TermPat::Iri(ep) => {
            if left.is_empty() {
                return Ok(Vec::new());
            }
            let body = serialize_inner(inner)?;
            let text = build_query_text(&body, inner, left)?;
            let rows = call_executor(silent, ep, &text, ctx)?;
            left_join_merge(left, &rows, ctx)
        }
        TermPat::Var(v) => {
            let body = serialize_inner(inner)?;
            let mut out = Vec::new();
            for lrow in left {
                match lrow.get(v) {
                    Some(Term::NamedNode(ep)) => {
                        let text = build_query_text(&body, inner, std::slice::from_ref(lrow))?;
                        let rows = call_executor(silent, ep.0.as_str(), &text, ctx)?;
                        let merged = left_join_merge(std::slice::from_ref(lrow), &rows, ctx)?;
                        out.extend(merged);
                    }
                    _ => {
                        if silent {
                            out.push(lrow.clone());
                        } else {
                            return Err(ExprError::Value(format!(
                                "SERVICE 端点变量 ?{v} 未绑定 IRI（非 SILENT 拒绝求值）"
                            )));
                        }
                    }
                }
            }
            Ok(out)
        }
        _ => {
            if silent {
                Ok(left.to_vec())
            } else {
                Err(ExprError::Value(
                    "SERVICE 端点非 IRI/变量形态（非 SILENT 拒绝求值）".to_string(),
                ))
            }
        }
    }
}
