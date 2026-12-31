//! 批 AO（ADR-AO3）：bulk-insert 批量写入——单事务全 Insert 编辑集。
//!
//! 设计圣经：深查 03 §4.2（批量写入的事务字节流程）/§6.2（失败模式）。
//! v2 最小面裁决（范围铁律——§10.2 件 3 的裁剪）：
//! - **单事务**：解析全部 quads → EditSet（全 Insert）→ 复用 rena-action
//!   EditSet 校验（`MAX_EDIT_SET` 100k 上限 / 非法 quad 拒绝——literal 主语
//!   等，**不静默丢弃**，深查 01 §6.1 硬约束）→ tx.insert 全量 → commit；
//!   任一失败 → 不 commit（drop 即回滚）→ **零残留**；
//! - **幂等**：INSERT 已存在三元组 = no-op（SPARQL 集合语义——重复提交/
//!   网络重试安全，深查 §3.4）；幂等键 `oag:batchId`（深查 §6.2「重复
//!   提交」行）与 atomic/best_effort 两档（§6.2 首行）归 v3；
//! - **annotations**（多候选置信度/来源注解，深查 §4.2 冲突处理）v2 **不做**
//!   留 v3——多候选不覆盖语义与 confidence 布局属自演化轮（深查 §10.2 件 6）；
//! - **HNSW 增量**：v2 不做——`hnsw_cache` 世代惰性对齐机制（批 AK ADR-AK3）
//!   天然兜底：批量写后 rena:embedding 三元组计数变化，下次查询世代不匹配
//!   即重建回填（写热路径零锁零扫的既有语义，**代码零改动**——台账写明衔接）；
//! - **provenance**：`EditSource` 无 Bulk 变体（rena-action 公开面缺口，
//!   不越界改——ADR-AO3 降级裁决）——复用 `Function("urn:rena:oag:bulk-insert")`
//!   标签承载溯源（provenance 内容自由面，审计不消费 bulk 路径）。
//!
//! 消费方：rena-fuseki `POST /dataset/{ds}/oag/bulk-insert` 端点
//! （action_http.rs——Content-Type 分派复用 GSP parser_for_content_type）。

use rena_action::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use rena_action::ActionError;
use rena_rdf::term::Quad;
use rena_storage::{Dataset, WriteTx};

/// bulk-insert 编辑溯源标签（EditSource::Function 载荷——见模块注释降级裁决）
pub const BULK_SOURCE: &str = "urn:rena:oag:bulk-insert";

/// 批量写入：quads 全量 → EditSet（全 Insert）→ 校验 → 单事务提交。
///
/// 返回 = 编辑集条数（**applied 口径**：已存在三元组幂等 no-op 也计入——
/// 集合语义，无「实际新增」区分面）；错误 = ActionError 原样传播（HTTP 层
/// 映射：EditSetTooLarge → 413 / IllegalEdit → 400 / Storage → 500）。
pub fn bulk_insert<D: Dataset>(ds: &D, quads: Vec<Quad>) -> Result<usize, ActionError> {
    // ① 编辑集构造（全 Insert；provenance 对齐不变量由 push 维持）
    let mut edit_set = EditSet::new();
    for q in quads {
        edit_set.push(
            QuadEdit::Insert(q),
            EditProvenance {
                source: EditSource::Function(BULK_SOURCE.to_string()),
                params: Vec::new(),
            },
        );
    }
    // ② EditSet 校验（上限 100k + 非法 quad——rena-action 单源，ADR-AO1 面
    // 与 action 端点同一校验器：批量写与行为写共享编辑集纪律）
    edit_set.validate()?;
    // ③ 单事务应用（失败路径 = drop 不 commit 即回滚——数据零残留）
    let mut tx = ds
        .begin_write()
        .map_err(|e| ActionError::Storage(e.to_string()))?;
    bulk_insert_tx(tx.as_mut(), &edit_set)?;
    tx.commit()
        .map_err(|e| ActionError::Storage(e.to_string()))?;
    Ok(edit_set.len())
}

/// 批 AX（ADR-AX2）：tx 注入式应用（EditSet 校验后的 tx.insert 循环——不
/// commit，调用方持事务；fuseki 推理挂载组合路径消费：bulk_insert_tx 后
/// apply_reasoning_write 同事务注入物化再 commit）。返回应用条数。
pub fn bulk_insert_tx(
    tx: &mut dyn rena_storage::WriteTx,
    edit_set: &EditSet,
) -> Result<usize, ActionError> {
    for e in &edit_set.edits {
        if let QuadEdit::Insert(q) = e {
            tx.insert(q)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
    }
    Ok(edit_set.len())
}
