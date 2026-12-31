//! 批 AP（ADR-AP3）：审计 calls 档——ToolCall 审计记录 + 独立小事务写入。
//!
//! 设计圣经：深查 03 §4.3（CoT 审计布局）+ 论证 4（三档可配默认 calls）。
//!
//! **三档语义（v2 落地面）**：
//! - `Off`：零写入（发现端点仍列出 auditLevel=off——档位可见、行为零开销）；
//! - `Calls`：只记调用（本模块全部面）；
//! - `Full`：含保真参数与返回值——**v3 预留，注册期拒绝**（tools.rs 编译期
//!   校验拒 `oag:auditLevel oag:full`，防静默错档：定义者以为在 full 档
//!   实际只记 calls 的错配不可接受，fail-fast 暴露）。
//!
//! **布局（ADR-AP3 钉版：深查 §4.3 精神的 v2 平铺化）**：
//!
//! ```turtle
//! GRAPH <urn:rena:oag:audit> {
//!     :call/{id} a oag:ToolCall ;
//!         oag:tool "search_graph" ;
//!         oag:toolType "data" ;
//!         oag:at "2026-08-27T10:00:00Z"^^xsd:dateTime ;
//!         oag:agent <urn:rena:user:1:alice> ;      # 可选（auth 身份）
//!         oag:tenant 1 ;
//!         oag:callStatus "ok" ;
//!         oag:durationMs 12 ;
//!         oag:receipt "urn:rena:action:exec/..." ; # 可选（ActionTool 回执摘要）
//!         oag:param "queryVector=0.1,0.2,..." .    # 每参数一条（摘要级）
//! }
//! ```
//!
//! - **不用 quoted triple**（v2 简化）：深查 §4.3 的 reifier 形态承载
//!   before/after 语义（数据变更审计）——tools 调用审计无数据变更面，
//!   参数/返回值保真（full 档）才需要 quoted triple，归 v3；
//! - **params 每参数一条 quad**：`oag:param "name=value"` 简单字面量——
//!   calls 档 = 摘要级（论证 4「只记调用」），名字与值概要同在一条；
//! - **独立命名图** `urn:rena:oag:audit`：不影响业务查询性能与 GSPO 扫描
//!   （论证 4 结论），可独立保留策略（TTL 清理归 v3）。
//!
//! **与批 AN action 审计〔同事务〕的语义差异（ADR-AP3 台账落档）**：
//! rena-action 审计与数据编辑**同一事务**（失败同滚——杜绝「有审计无数据」
//! 幽灵记录，深查 01 §5.4/§6.2）；本模块 = **事务外独立小事务**——查询型
//! tool（DataTool）无业务写事务，审计无「与数据同滚」诉求（查询不产生数据
//! 变更）；ActionTool 委托的写事务自带批 AN 同事务审计，本审计记**调用层**
//! 概要（谁在何时经 tools 面调了什么）——两层审计互补不重复。

use crate::vocab;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, TenantId, WriteTx};
use std::sync::atomic::{AtomicU64, Ordering};

/// xsd 词法类型 IRI（rena-shacl shape::xsd_nn 同串——vocab 单源纪律同
/// rena-action action_type.rs：不引 rena-shacl 直接依赖，裸串钉版）
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// 调用 IRI 全局序号（进程内唯一性主锚——rena-action fresh_exec_id 同型）
static CALL_SEQ: AtomicU64 = AtomicU64::new(0);

/// 新调用 IRI：`urn:rena:oag:call/{epoch_nanos}-{seq}`（手滚「时间戳+计数器」，
/// ADR-AN4 同裁决：进程内唯一 + 纳秒前缀缓解多进程碰撞面）
pub fn fresh_call_id() -> NamedNode {
    let seq = CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    NamedNode::new(format!("urn:rena:oag:call/{nanos}-{seq}"))
}

/// 三档审计级别（深查 §4.3/论证 4：`oag:auditLevel` ∈ {off, calls, full}）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditLevel {
    /// 零写入
    Off,
    /// 只记调用（缺省档——论证 4：纯检索高 QPS 场景 full 档放大不可忽略）
    Calls,
    /// 含保真参数与返回值（v3 预留——注册期拒绝，防静默错档）
    Full,
}

impl AuditLevel {
    /// oag:auditLevel 个体 IRI → AuditLevel（oag:off/oag:calls/oag:full 之外
    /// → None——非法值拒绝注册，fail-closed）
    pub fn from_oag_iri(iri: &NamedNode) -> Option<Self> {
        if iri.0 == format!("{}{}", vocab::OAG_NS, vocab::AUDIT_OFF) {
            Some(Self::Off)
        } else if iri.0 == format!("{}{}", vocab::OAG_NS, vocab::AUDIT_CALLS) {
            Some(Self::Calls)
        } else if iri.0 == format!("{}{}", vocab::OAG_NS, vocab::AUDIT_FULL) {
            Some(Self::Full)
        } else {
            None
        }
    }

    /// 档位名（发现端点 JSON / to_quads 序列化消费）
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => vocab::AUDIT_OFF,
            Self::Calls => vocab::AUDIT_CALLS,
            Self::Full => vocab::AUDIT_FULL,
        }
    }
}

/// 一次 tool 调用的审计记录（calls 档——字段摘要级）
#[derive(Debug, Clone)]
pub struct ToolCallAudit {
    /// 工具名（oag:name）
    pub tool: String,
    /// 工具层（"data"|"logic"|"action"——发现端点 "type" 同值）
    pub tool_type: &'static str,
    /// 参数摘要序列（name, 值 Term）——每参数一条 quad
    pub params: Vec<(String, Term)>,
    /// 租户（不变量 5：租户上下文全链路）
    pub tenant: TenantId,
    /// 调用方（auth 层身份 IRI 化；None = 匿名）
    pub agent: Option<Term>,
    /// 调用状态（"ok"|ActionTool 的 "Committed"/"NoOp"|"error"）
    pub status: String,
    /// 调用耗时（毫秒）
    pub duration_ms: u128,
    /// 回执摘要（ActionTool 委托的 exec_id；查询型 tool = None）
    pub receipt: Option<String>,
}

/// 类型化字面量便捷构造
fn typed(lexical: impl Into<String>, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

/// Term 摘要词法（参数摘要 quad 的 value 段）：字面量取词法、IRI 取全串、
/// bnode `_:label`、triple term 递归 `<<s p o>>`
fn term_summary(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(tt) => {
            format!(
                "<<{} <{}> {}>>",
                term_summary(tt.s()),
                tt.p.0,
                term_summary(tt.o())
            )
        }
    }
}

/// ToolCall 审计 quad 构造（全部落 `urn:rena:oag:audit` 图——纯函数，
/// 写入面见 write_tool_call_audit）。
///
/// 字节账（深查 §4.3 口径对照）：头部恒 7 条（type/tool/toolType/at/tenant/
/// callStatus/durationMs）+ agent 可选 1 + receipt 可选 1 + params 每参数
/// 1 条——calls 档 ≈ 8-12 条/次，与深查「10-15 条」同量级。
pub fn tool_call_audit_quads(call_id: &NamedNode, a: &ToolCallAudit) -> Vec<Quad> {
    let g = Some(NamedNode::new(vocab::AUDIT_GRAPH));
    let call = Term::NamedNode(call_id.clone());
    let mut out: Vec<Quad> = Vec::new();
    let mut push = |p: NamedNode, o: Term| {
        out.push(Quad {
            g: g.clone(),
            s: call.clone(),
            p,
            o,
        });
    };

    push(rdf_type(), Term::NamedNode(vocab::oag(vocab::T_TOOL_CALL)));
    push(vocab::oag(vocab::P_TOOL), str_lit(&a.tool));
    push(vocab::oag(vocab::P_TOOL_TYPE), str_lit(a.tool_type));
    push(
        vocab::oag(vocab::P_AT),
        typed(DateTime::now_utc().to_lexical(), XSD_DATETIME),
    );
    if let Some(agent) = &a.agent {
        push(vocab::oag(vocab::P_AGENT), agent.clone());
    }
    push(
        vocab::oag(vocab::P_TENANT),
        typed(a.tenant.to_string(), XSD_INTEGER),
    );
    push(vocab::oag(vocab::P_CALL_STATUS), str_lit(&a.status));
    push(
        vocab::oag(vocab::P_DURATION_MS),
        typed(a.duration_ms.to_string(), XSD_INTEGER),
    );
    if let Some(r) = &a.receipt {
        push(vocab::oag(vocab::P_RECEIPT), str_lit(r));
    }

    // 参数摘要（每参数一条 quad——"name=value" 简单字面量）
    for (name, value) in &a.params {
        push(
            vocab::oag(vocab::P_PARAM_SUMMARY),
            str_lit(&format!("{name}={}", term_summary(value))),
        );
    }

    out
}

/// rdf:type 谓词（rena-rdf 无 rdf 词表常量导出——rena-shacl rdf_nn 同串裸钉）
fn rdf_type() -> NamedNode {
    NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
}

fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// 审计写入（ADR-AP3：**独立小事务**——见模块注释与批 AN 同事务审计的
/// 语义差异）。调用方保证档位 ≠ Off（Off = 零写入不进本函数）。
///
/// 返回调用 IRI；错误 = 存储层错误串（fuseki 端点按 warn 吞结果不吞日志——
/// 查询结果优先于审计侧记录，ADR-AP3 台账钉版）。
pub fn write_tool_call_audit<D: Dataset>(ds: &D, a: &ToolCallAudit) -> Result<NamedNode, String> {
    let call_id = fresh_call_id();
    let quads = tool_call_audit_quads(&call_id, a);
    let mut tx = ds
        .begin_write()
        .map_err(|e| format!("审计事务开启失败: {e}"))?;
    for q in &quads {
        tx.insert(q).map_err(|e| format!("审计写入失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("审计提交失败: {e}"))?;
    Ok(call_id)
}
