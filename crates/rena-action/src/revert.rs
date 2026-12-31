//! revert —— 撤销/revert（批 CE，P3 #11 回拉③；批 AN lib.rs v3 项
//! 「撤销/revert」回拉落地）。
//!
//! ## 数据基础：审计图自足（深查 01 §4.2 布局即回滚数据源）
//!
//! 每次提交的审计条目（`urn:rena:sys:audit` 图）已携带：`rena:edit`（Insert
//! 的 after，quoted triple）+ `rena:before`（Delete 捕获的 before 值）+ 头部
//! （actionType/version/tenant/submittedBy/status）+ 参数区。revert **不从
//! 日志/快照重建**——审计即自足数据源：
//!
//! ```text
//! read_audit(exec_id)        审计图解析 → AuditEntry（头部 + after/before 集）
//! build_inverse_editset      Insert↔Delete 互换 → 逆编辑集
//! check_chain_consistency    after 仍在 ∧ before 仍缺（否则 409 冲突清单）
//! submit_revert              版本验证+持门管线应用逆编辑集 + revert 自身入审计
//! ```
//!
//! ## 链一致性（任务书钉版）
//!
//! revert 只在「原执行的净效果仍在且未被覆盖」时合法：所有 after-quad 当前
//! **仍在**且所有 before-quad 当前**仍缺**——任一违例 →
//! `ActionError::RevertConflict`（Err 携带逐条冲突 quad 清单，HTTP 409）。
//! 这等价于「该执行是这些 quad 的最后一次写者」的充分判据（中间若被改动，
//! after 缺失或 before 复现必居其一）。
//!
//! ## 已知边界（如实登记）
//!
//! - **命名图编辑 revert 受限**：审计 quoted triple 是 (s,p,o) 三员形态——
//!   编辑的图名不进审计（批 AN 模块注释登记的 v2 已知限）。revert 的链校验
//!   与逆编辑应用均在**默认图视图**上进行：命名图编辑的 after-quad 在默认图
//!   查无 → 恒 RevertConflict **fail-closed 拒绝**（不静默错删默认图同形态
//!   quad）。命名图 revert 归审计图名面扩展后续批。
//! - revert 递归深度 1（revert 的 revert = 对新 exec 再 revert，自然支持；
//!   任意深度链折叠 = 原文外不做）。

use crate::audit::fresh_exec_id;
use crate::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use crate::error::ActionError;
use crate::executor::ActionContext;
use crate::vocab;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};

/// 审计条目（revert 数据源——read_audit 解析产物）
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    /// 执行 IRI（审计条目主语）
    pub exec_id: NamedNode,
    /// 原 ActionType IRI（rena:actionType）
    pub action_type: NamedNode,
    /// 原 ActionType 版本（rena:actionTypeVersion）
    pub action_type_version: u64,
    /// 提交者（rena:submittedBy；None = 匿名——revert 继承面）
    pub submitted_by: Option<Term>,
    /// after 集（rena:edit quoted triple 展开——原 Insert 面）
    pub after: Vec<Quad>,
    /// before 集（rena:before quoted triple 展开——原 Delete 捕获的旧值）
    pub before: Vec<Quad>,
}

/// 审计图读侧（audit.rs 写侧对偶）：从 `urn:rena:sys:audit` 图解析 exec 条目。
///
/// - 条目缺失（主语无任何语句 / 缺 actionType / 缺 status）→
///   `AuditEntryNotFound`（404 语义——不存在与不可解析同口径，不泄漏图结构）；
/// - 编辑区 quoted triple 形态（Term::Triple 三员）逐条展开为 g=None 的
///   Quad（命名图边界见模块注释）；非 quoted 形态的 edit/before 语句跳过
///   （前向兼容——不认识的语句形态不破坏可读面）。
pub fn read_audit<G: Graph>(graph: &G, exec_id: &NamedNode) -> Result<AuditEntry, ActionError> {
    let audit_g = NamedNode::new(vocab::AUDIT_GRAPH);
    let exec = Term::NamedNode(exec_id.clone());
    let quads: Vec<Quad> = graph
        .quads_in_graph(&audit_g, Some(&exec), None, None)
        .collect();
    if quads.is_empty() {
        return Err(ActionError::AuditEntryNotFound(exec_id.0.clone()));
    }
    let find_one =
        |p: &NamedNode| -> Option<&Term> { quads.iter().find(|q| q.p == *p).map(|q| &q.o) };
    let action_type = match find_one(&vocab::rena(vocab::P_ACTION_TYPE)) {
        Some(Term::NamedNode(n)) => n.clone(),
        _ => {
            return Err(ActionError::AuditEntryNotFound(format!(
                "{}（缺 rena:actionType 头部）",
                exec_id.0
            )))
        }
    };
    // status 缺席 = 半条目（不应存在——审计与数据同事务）→ 同 NotFound 口径
    if find_one(&vocab::rena(vocab::P_STATUS)).is_none() {
        return Err(ActionError::AuditEntryNotFound(format!(
            "{}（缺 rena:status 头部）",
            exec_id.0
        )));
    }
    let action_type_version = match find_one(&vocab::rena(vocab::P_ACTION_TYPE_VERSION)) {
        Some(Term::Literal(l)) => l.lexical.parse::<u64>().map_err(|_| {
            ActionError::AuditEntryNotFound(format!("{}（actionTypeVersion 词法非法）", exec_id.0))
        })?,
        _ => {
            return Err(ActionError::AuditEntryNotFound(format!(
                "{}（缺 rena:actionTypeVersion 头部）",
                exec_id.0
            )))
        }
    };
    let submitted_by = find_one(&vocab::rena(vocab::P_SUBMITTED_BY)).cloned();
    let mut after: Vec<Quad> = Vec::new();
    let mut before: Vec<Quad> = Vec::new();
    let p_edit = vocab::rena(vocab::P_EDIT);
    let p_before = vocab::rena(vocab::P_BEFORE);
    let p_quad_edit = vocab::rena(vocab::P_QUAD_EDIT);
    let p_quad_before = vocab::rena(vocab::P_QUAD_BEFORE);
    let p_asserts = vocab::rena(vocab::P_ASSERTS);
    for q in &quads {
        if q.p == p_edit || q.p == p_before {
            let bucket = if q.p == p_edit {
                &mut after
            } else {
                &mut before
            };
            if let Term::Triple(tt) = &q.o {
                bucket.push(Quad {
                    g: None,
                    s: tt.s().clone(),
                    p: tt.p.clone(),
                    o: tt.o().clone(),
                });
            }
        } else if q.p == p_quad_edit || q.p == p_quad_before {
            let bucket = if q.p == p_quad_edit {
                &mut after
            } else {
                &mut before
            };
            if let Term::Triple(outer) = &q.o {
                if outer.p == p_asserts {
                    if let (Term::NamedNode(gn), Term::Triple(inner)) = (outer.s(), outer.o()) {
                        bucket.push(Quad {
                            g: Some(gn.clone()),
                            s: inner.s().clone(),
                            p: inner.p.clone(),
                            o: inner.o().clone(),
                        });
                    }
                }
            }
        }
    }
    Ok(AuditEntry {
        exec_id: exec_id.clone(),
        action_type,
        action_type_version,
        submitted_by,
        after,
        before,
    })
}

/// 逆编辑集构造（Insert↔Delete 互换——after → Delete、before → Insert；
/// 应用序保持「先删后插」（管线第⑥阶段同序，净效果 = 恢复原状）。
///
/// provenance 标记 = `Function("revert:{exec_id}")`（审计溯源可辨 revert 来源）。
pub fn build_inverse_editset(entry: &AuditEntry) -> EditSet {
    let prov = EditProvenance {
        source: EditSource::Function(format!("revert:{}", entry.exec_id.0)),
        params: Vec::new(),
    };
    let mut out = EditSet::new();
    for q in &entry.after {
        out.push(QuadEdit::Delete(q.clone()), prov.clone());
    }
    for q in &entry.before {
        out.push(QuadEdit::Insert(q.clone()), prov.clone());
    }
    out
}

/// 链一致性校验（任务书钉版）：所有 after-quad 当前**仍在**且所有
/// before-quad 当前**仍缺**——违例逐条收集进冲突清单（Err 携带）。
///
/// 校验视图 = 调用方给的读视图（生产 = 默认图；quoted triple 三员形态的
/// 图位边界见模块注释）。存在性判定 = (s,p,o) 三点查。
pub fn check_chain_consistency<G: Graph>(graph: &G, entry: &AuditEntry) -> Result<(), ActionError> {
    let mut conflicts: Vec<Quad> = Vec::new();
    let present = |q: &Quad| match &q.g {
        Some(gn) => graph
            .quads_in_graph(gn, Some(&q.s), Some(&q.p), Some(&q.o))
            .next()
            .is_some(),
        None => graph
            .quads(Some(&q.s), Some(&q.p), Some(&q.o))
            .next()
            .is_some(),
    };
    for q in &entry.after {
        if !present(q) {
            conflicts.push(q.clone());
        }
    }
    for q in &entry.before {
        if present(q) {
            conflicts.push(q.clone());
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(ActionError::RevertConflict { conflicts })
    }
}

/// revert 审计四元组（revert 自身入审计——actionType = `rena:RevertAction`
/// 合成个体 + `rena:reverts <原 exec_id>` 链 + submittedBy 继承 + 逆编辑集
/// before/after 照常记录）。
pub fn revert_audit_quads(
    new_exec_id: &NamedNode,
    entry: &AuditEntry,
    cx: &ActionContext,
    inverse: &EditSet,
    status: &crate::executor::ExecStatus,
) -> Vec<Quad> {
    revert_audit_quads_at(new_exec_id, entry, cx, inverse, status, None)
}

/// 带可选外部定锚时间戳的 revert 审计四元组构造。
pub fn revert_audit_quads_at(
    new_exec_id: &NamedNode,
    entry: &AuditEntry,
    cx: &ActionContext,
    inverse: &EditSet,
    status: &crate::executor::ExecStatus,
    submitted_at: Option<&str>,
) -> Vec<Quad> {
    let mut out = crate::audit::audit_quads_at(
        new_exec_id,
        &vocab::rena(vocab::T_REVERT_ACTION),
        entry.action_type_version,
        cx,
        &[],
        inverse,
        status,
        None,
        submitted_at,
    );
    out.push(Quad {
        g: Some(NamedNode::new(vocab::AUDIT_GRAPH)),
        s: Term::NamedNode(new_exec_id.clone()),
        p: vocab::rena(vocab::P_REVERTS),
        o: Term::NamedNode(entry.exec_id.clone()),
    });
    out
}

/// 批 CE（P3 #11 回拉③）：revert 写路径 = **版本验证 + 持门校验/应用**
/// （并发规范 §5 一票否决面——write_quads_validated 同模式等价论证见
/// executor::submit_revert 注释）。本函数是「读侧物化」段（乐观重试循环
/// 每轮调用）：读审计 → 逆编辑集 → 链校验。
pub fn rematerialize_revert<G: Graph>(
    graph: &G,
    exec_id: &NamedNode,
) -> Result<(AuditEntry, EditSet), ActionError> {
    let entry = read_audit(graph, exec_id)?;
    let inverse = build_inverse_editset(&entry);
    inverse.validate()?;
    check_chain_consistency(graph, &entry)?;
    Ok((entry, inverse))
}

/// revert 执行内的审计写入辅助（管线第⑦阶段同位）：逆编辑集应用后
/// 同事务写 revert 审计。`exec_id` 由调用方生成（fresh_exec_id 单源）。
pub fn revert_exec_id() -> NamedNode {
    fresh_exec_id()
}

/// Dataset 读视图取用（submit_revert 循环内复用——默认图）
pub(crate) fn default_graph_of<D: Dataset>(ds: &D) -> Result<D::G, ActionError> {
    ds.default_graph()
        .map_err(|e| ActionError::Storage(e.to_string()))
}
