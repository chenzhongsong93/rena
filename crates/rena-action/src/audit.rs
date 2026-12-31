//! 审计条目生成（批 AN，ADR-AN4；深查 01 §4.2 字节级布局）。
//!
//! 审计图 = `urn:rena:sys:audit`（vocab 单源）；一次提交一条 `rena:ActionExecution`
//! 资源（对应 Palantir Action Log 的 Action RID，深查 §2.4.3）。字段照深查 §4.2：
//!
//! ```turtle
//! :exec/{id} a rena:ActionExecution ;
//!     rena:actionType :UpdateChapterWordCount ;
//!     rena:actionTypeVersion 3 ;
//!     rena:tenant 42 ;
//!     rena:submittedBy :user/alice ;
//!     rena:submittedAt "2026-08-26T10:00:00Z"^^xsd:dateTime ;
//!     rena:status rena:Committed ;
//!     rena:param << :exec/{id} rena:paramChapterId 12 >> ;   # 参数（quoted triple）
//!     rena:edit << <ch/12> novel:wordCount 5012 >> ;          # after（quoted triple）
//!     rena:before << <ch/12> novel:wordCount 4800 >> .        # before（quoted triple）
//! ```
//!
//! - **quoted triple 直接构造**：`Term::Triple` + rena-rdf `TripleTerm`——RDF 1.2
//!   通路 P1 批已通（EncodedTerm Triple 臂批 Q2 全链启用），审计与存储零新编码；
//! - **param quoted triple 谓语 = 参数声明的 sh:path IRI**（焦点节点装配同源——
//!   shape 声明 `sh:path rena:paramChapterId` 则审计谓语即 `rena:paramChapterId`，
//!   深查 §4.2 形态一致）；
//! - **rena:edit = Insert 的 after**、**rena:before = Delete 捕获的 before 值**
//!   （QuadEdit::Delete 即被删 quad 本身，ADR-AN1）；
//! - **审计与数据同事务**（深查 §5.4/§6.2：失败同滚，杜绝「有审计无数据/有数据
//!   无审计」幽灵记录）；
//! - 已知限（v2 如实登记，v3 复评）：编辑的图名不进 quoted triple（(s,p,o) 三员
//!   形态，命名图编辑的图名需经 exec 头部/执行上下文解读）；tenant 为数值
//!   （v1 存储 TenantId = u32，深查示例 "proj-42" 字符串形态归多租户字符串化批）。

use crate::edit::{EditSet, QuadEdit};
use crate::executor::{ActionContext, ExecStatus};
use crate::vocab;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_shacl::shape::{rdf_nn, xsd_nn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 执行 IRI 全局序号（进程内唯一性主锚）
static EXEC_SEQ: AtomicU64 = AtomicU64::new(0);

/// 新执行 IRI：`urn:rena:action:exec/{epoch_nanos}-{seq}`。
///
/// 批 AN 裁决（台账 ADR-AN4 落档）：**手滚「时间戳+计数器」**——rena-sparql
/// crypto.rs 的 rand_u64 私有不可跨 crate 复用；uuid v4 会引入 getrandom 传递
/// 依赖（新依赖限纯 Rust 且此处无需密码学随机）。原子计数器保证进程内唯一；
/// 纳秒前缀缓解同主机多进程并发写共享审计图的碰撞面。
pub fn fresh_exec_id() -> NamedNode {
    let seq = EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    NamedNode::new(format!("urn:rena:action:exec/{nanos}-{seq}"))
}

/// 类型化字面量便捷构造
fn typed_literal(lexical: impl Into<String>, datatype: &NamedNode) -> Term {
    Term::Literal(Literal {
        lexical: lexical.into(),
        datatype: Some(datatype.clone()),
        lang: None,
        dir: None,
    })
}

/// 审计四元组构造（全部落 `urn:rena:sys:audit` 图；执行管线第 ⑦ 阶段同事务写入）。
///
/// 字节账（深查 §4.2 最小场景 = 头部 7 + 参数 1 + before/after 2 ≈ 10 条；ACT-007
/// 逐字段锁）：头部恒 6 条 + submittedBy 可选 1 条 + **批 CE：函数路径执行追加
/// `rena:functionVersion` 1 条**（function_version = Some 时）；参数每条 1 条
/// （quoted triple 内嵌三元组作为字典项另计）；编辑每条 1 条（Insert → rena:edit；
/// Delete → rena:before）。
///
/// `param_bindings` = 参数绑定（path IRI, 值）序列——焦点节点装配同源序
/// （Params 插入序，确定性），quoted triple 谓语即参数声明的 sh:path IRI。
///
/// 批 CE（P3 #11 回拉④）：`function_version` = 函数路径实际执行的函数版本
///（(IRI, version) 双键注册表解析结果——calls 档审计记录版本，钉版/最新同源
/// 记录）；模板路径恒 None（无函数调用面）。
#[allow(clippy::too_many_arguments)] // 审计七元组自含（仓内先例 executor.rs:311）
pub fn audit_quads(
    exec_id: &NamedNode,
    action_iri: &NamedNode,
    version: u64,
    cx: &ActionContext,
    param_bindings: &[(NamedNode, Term)],
    edits: &EditSet,
    status: &ExecStatus,
    function_version: Option<u64>,
) -> Vec<Quad> {
    audit_quads_at(
        exec_id,
        action_iri,
        version,
        cx,
        param_bindings,
        edits,
        status,
        function_version,
        None,
    )
}

/// 带可选外部定锚时间戳的审计四元组构造（`WP-P2-1` / `DEC-014` 防 Raft 复制分叉）：
/// - `submitted_at = Some(ts)` 时确定性写入调用方传入的 `xsd:dateTime` 词法；
/// - `q.g == None` 保留 `rena:edit / rena:before << s p o >>`（100% 兼容 `ACT-007`）；
/// - `q.g == Some(gn)` 编码为 `rena:quadEdit / rena:quadBefore << <gn> rena:asserts << s p o >> >>`。
#[allow(clippy::too_many_arguments)]
pub fn audit_quads_at(
    exec_id: &NamedNode,
    action_iri: &NamedNode,
    version: u64,
    cx: &ActionContext,
    param_bindings: &[(NamedNode, Term)],
    edits: &EditSet,
    status: &ExecStatus,
    function_version: Option<u64>,
    submitted_at: Option<&str>,
) -> Vec<Quad> {
    let g = Some(NamedNode::new(vocab::AUDIT_GRAPH));
    let exec = Term::NamedNode(exec_id.clone());
    let mut out: Vec<Quad> = Vec::new();
    let mut push = |p: NamedNode, o: Term| {
        out.push(Quad {
            g: g.clone(),
            s: exec.clone(),
            p,
            o,
        });
    };

    // 头部（深查 §4.2：type/actionType/actionTypeVersion/tenant/submittedBy/
    // submittedAt/status）
    push(
        rdf_nn("type"),
        Term::NamedNode(vocab::rena(vocab::T_ACTION_EXECUTION)),
    );
    push(
        vocab::rena(vocab::P_ACTION_TYPE),
        Term::NamedNode(action_iri.clone()),
    );
    push(
        vocab::rena(vocab::P_ACTION_TYPE_VERSION),
        typed_literal(version.to_string(), &xsd_nn("integer")),
    );
    push(
        vocab::rena(vocab::P_TENANT),
        typed_literal(cx.tenant.to_string(), &xsd_nn("integer")),
    );
    if let Some(user) = &cx.submitted_by {
        push(vocab::rena(vocab::P_SUBMITTED_BY), user.clone());
    }
    let ts_lexical = submitted_at
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DateTime::now_utc().to_lexical());
    push(
        vocab::rena(vocab::P_SUBMITTED_AT),
        typed_literal(ts_lexical, &xsd_nn("dateTime")),
    );
    let status_iri = match status {
        ExecStatus::Committed => vocab::STATUS_COMMITTED,
        // NotAttempted（批量面未尝试标记）结构性不进审计（未执行无提交）——
        // 防御臂归 NoOp 个体（空编辑集等价语义），保持 match 穷尽
        ExecStatus::NoOp | ExecStatus::NotAttempted => vocab::STATUS_NO_OP,
        // Failed 结构性不进审计（失败不 commit 零残留，批 AN 铁律）——防御臂
        ExecStatus::Failed => vocab::STATUS_FAILED,
    };
    push(
        vocab::rena(vocab::P_STATUS),
        Term::NamedNode(vocab::rena(status_iri)),
    );
    // 批 CE（P3 #11 回拉④）：函数路径执行记录实际函数版本（calls 档审计
    // 版本面——钉版提交与最新版提交同源记录）
    if let Some(fv) = function_version {
        push(
            vocab::rena(vocab::P_FUNCTION_VERSION),
            typed_literal(fv.to_string(), &xsd_nn("integer")),
        );
    }

    // 参数（quoted triple：<< exec path value >>——path = 参数声明的 sh:path IRI）
    for (path, value) in param_bindings {
        let qt = Term::Triple(Arc::new(TripleTerm::new(
            exec.clone(),
            path.clone(),
            value.clone(),
        )));
        push(vocab::rena(vocab::P_PARAM), qt);
    }

    // 编辑 before/after（q.g == None 保持 ACT-007；q.g == Some(gn) 使用零碰撞嵌套三元组）
    for e in &edits.edits {
        let (is_insert, q) = match e {
            QuadEdit::Insert(q) => (true, q),
            QuadEdit::Delete(q) => (false, q),
        };
        let inner = Term::Triple(Arc::new(TripleTerm::new(
            q.s.clone(),
            q.p.clone(),
            q.o.clone(),
        )));
        match &q.g {
            None => {
                let p = if is_insert {
                    vocab::rena(vocab::P_EDIT)
                } else {
                    vocab::rena(vocab::P_BEFORE)
                };
                push(p, inner);
            }
            Some(gn) => {
                let p = if is_insert {
                    vocab::rena(vocab::P_QUAD_EDIT)
                } else {
                    vocab::rena(vocab::P_QUAD_BEFORE)
                };
                let outer = Term::Triple(Arc::new(TripleTerm::new(
                    Term::NamedNode(gn.clone()),
                    vocab::rena(vocab::P_ASSERTS),
                    inner,
                )));
                push(p, outer);
            }
        }
    }

    out
}

/// 批 CE（P3 #11 回拉①）：webhook 投递结果审计四元组（**独立小事务**——
/// 投递在 commit 后异步层，结果回写审计图；失败不回滚已提交事务）。
///
/// 形态（quoted triple 主语定位投递目标，与 param/edit 同族）：
/// ```turtle
/// << :exec/{id} rena:webhook <url> >> rena:webhookStatus "ok" .        # 成功
/// << :exec/{id} rena:webhook <url> >> rena:webhookStatus "error: …" .  # 失败原因
/// ```
/// `outcomes` = (url, 投递结果) 逐声明序（与 ActionType 编译的 webhooks 声明
/// 序一致——executor 逐声明投递的同源序）。url 以 IRI 承载（编译期已归一）。
pub fn webhook_status_quads(
    exec_id: &NamedNode,
    outcomes: &[(NamedNode, Result<(), String>)],
) -> Vec<Quad> {
    let g = Some(NamedNode::new(vocab::AUDIT_GRAPH));
    let exec = Term::NamedNode(exec_id.clone());
    let mut out: Vec<Quad> = Vec::with_capacity(outcomes.len());
    for (url, result) in outcomes {
        let subject = Term::Triple(Arc::new(TripleTerm::new(
            exec.clone(),
            vocab::rena(vocab::P_WEBHOOK),
            Term::NamedNode(url.clone()),
        )));
        let status = match result {
            Ok(()) => "ok".to_string(),
            Err(reason) => format!("error: {reason}"),
        };
        out.push(Quad {
            g: g.clone(),
            s: subject,
            p: vocab::rena(vocab::P_WEBHOOK_STATUS),
            o: Term::Literal(Literal {
                lexical: status,
                datatype: None,
                lang: None,
                dir: None,
            }),
        });
    }
    out
}
