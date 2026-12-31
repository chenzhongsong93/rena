//! 批 BY（ADR-BY1~BY3）：流式摄入——StreamSource trait + 摄入管线 +
//! offset/死信控制图。设计圣经：`specs/2026-09-04-batchby-stream-ingestion-design/spec.md`。
//!
//! 范围钉版（引擎层三件，Kafka 适配/CLI/e2e 归装配层批次）：
//! - **StreamSource trait**（ADR-BY1）：引擎零网络依赖——适配器（rskafka 等）
//!   在装配层实现本 trait，引擎只消费 `poll_batch` 拉批；
//! - **摄入管线**（ADR-BY2）：`StreamIngestor::run_batch`——poll → 按配置格式
//!   解析（NTriples/Turtle star 解析器族，rena-rdf 复用零新格式）→ 毒消息
//!   死信（不阻断流）→ **单个 begin_write** 内：合法 quad + 死信 quad + 游标
//!   推进 quad 三点维护 + 可选推理 hook → commit；任一失败 = drop 不 commit
//!   即整批 abort 全滚（含游标——重拉重放安全，RDF 插入集合语义幂等）；
//! - **恢复语义**（ADR-BY3）：每批先读控制图游标（与数据**同事务**推进 =
//!   exactly-once 核心——崩溃窗口内「数据与游标同生共死」）；无游标按
//!   `from` 取值（Earliest=0 缺省诚实口径 / Latest=source.latest_offset()
//!   若无则 0）。
//!
//! 命名图布局（sys 命名空间与 action 审计图 `urn:rena:sys:audit` 同族先例）：
//! - `urn:rena:sys:stream:{name}` 控制图——游标单点
//!   `<urn:rena:sys:stream:{name}:cursor>` 挂 offset（下一条待消费 =
//!   本批最大 offset+1）/records（累计处理条数）/updatedAt（epoch millis）；
//! - `urn:rena:sys:stream:{name}:deadletter` 死信图——每条毒消息一个确定性
//!   条目节点 `...:deadletter:{offset}` 挂 offset/sourceCursor/error/payload
//!   （词法截断 512B）。条目四元组全确定性（无时刻字段）：重放同 offset
//!   产出同 quad 集合，insert 幂等下零重复（崩溃重放安全的死信面表述）。
//!
//! 游标推进粒度注记：v1 单点游标（offset 取批内最大值+1——spec §1.1-④
//! 跨分区全序不保，RDF 集合语义下顺序无关）；StreamRecord.cursor 键入死信
//! 条目供诊断，多分区每键独立游标归需求驱动（spec §5 登记面）。
//!
//! 写路径并发纪律：摄入走 begin_write 单写者门（S5 不变量）；控制图/死信图
//! 由本流名独占写入（命名空间所有权——游标「读出旧值→事务内 remove+insert」
//! 的两段形态在该所有权不变量下无并发修改面；其他写者不触碰 sys 流图）。

use crate::dataset::{epoch_millis, Dataset, Graph, WriteTx};
use rena_rdf::parser::ntriples_star::NTriplesStarParser;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::marker::PhantomData;

// ============ 词汇常量单源（仿 RENA_EMBEDDING 先例——装配层/测试两侧零漂移） ============

/// 流摄入 sys 命名空间前缀（图 IRI 布局：`{STREAM_NS}:{name}` 控制图 /
/// `{STREAM_NS}:{name}:deadletter` 死信图）
pub const STREAM_NS: &str = "urn:rena:sys:stream";
/// 谓语词汇前缀（rena.dev 域——RENA_EMBEDDING/rena.dev/oag# 同族）
pub const STREAM_VOCAB: &str = "https://rena.dev/stream#";
/// 游标谓语：下一条待消费 offset（xsd:integer）
pub const P_OFFSET: &str = "https://rena.dev/stream#offset";
/// 游标谓语：累计处理记录数（解析成功 + 死信；低于游标的滤除行不计）
pub const P_RECORDS: &str = "https://rena.dev/stream#records";
/// 游标谓语：游标最近推进时刻（epoch millis，xsd:integer）
pub const P_UPDATED_AT: &str = "https://rena.dev/stream#updatedAt";
/// 死信谓语：记录源内偏移（xsd:integer）
pub const P_DL_OFFSET: &str = "https://rena.dev/stream#deadletterOffset";
/// 死信谓语：记录游标键（Kafka = topic:partition 编码；内存源 = 序号）
pub const P_DL_SOURCE_CURSOR: &str = "https://rena.dev/stream#sourceCursor";
/// 死信谓语：解析错误消息（plain literal）
pub const P_DL_ERROR: &str = "https://rena.dev/stream#error";
/// 死信谓语：原始载荷词法截断（plain literal，≤ [`MAX_DEADLETTER_PAYLOAD`] 字节）
pub const P_DL_PAYLOAD: &str = "https://rena.dev/stream#payload";

/// xsd:integer IRI（游标/死信数值字面量类型——rena-storage 不依赖 rena-shacl
/// 的 xsd_nn 帮助函数，常量就地单源）
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// 死信 payload 词法截断上限（字节，char 边界安全——防巨型毒载荷撑死信图）
pub const MAX_DEADLETTER_PAYLOAD: usize = 512;
/// 摄入批大小缺省（spec §1.3-②：背压自适应批大小归需求驱动，v1 固定参数）
pub const DEFAULT_STREAM_BATCH_SIZE: usize = 500;

/// 控制图 IRI：`urn:rena:sys:stream:{name}`
pub fn control_graph_iri(name: &str) -> NamedNode {
    NamedNode::new(format!("{STREAM_NS}:{name}"))
}

/// 死信图 IRI：`urn:rena:sys:stream:{name}:deadletter`
pub fn deadletter_graph_iri(name: &str) -> NamedNode {
    NamedNode::new(format!("{STREAM_NS}:{name}:deadletter"))
}

/// 游标节点 IRI：`urn:rena:sys:stream:{name}:cursor`（控制图内单点）
pub fn cursor_node_iri(name: &str) -> NamedNode {
    NamedNode::new(format!("{STREAM_NS}:{name}:cursor"))
}

/// 死信条目节点 IRI：`urn:rena:sys:stream:{name}:deadletter:{offset}`
/// （确定性——重放同 offset 产出同节点同 quad 集，幂等锚）
pub fn deadletter_node_iri(name: &str, offset: u64) -> NamedNode {
    NamedNode::new(format!("{STREAM_NS}:{name}:deadletter:{offset}"))
}

/// 流名校验（fail-closed）：非空且不含 ':'——图 IRI 布局段分隔符冲突防护
/// （rena-oag memory.rs 同先例）
fn validate_stream_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains(':') {
        return Err(format!(
            "流名非法（非空且不能包含 ':'，图 IRI 布局段分隔符）：{name:?}"
        ));
    }
    Ok(())
}

// ============ ADR-BY1：StreamSource trait ============

/// 消息流源（引擎零网络依赖——适配器在装配层实现：rena-server rskafka 等）。
/// 对象安全（`Box<dyn StreamSource>` 装配形态）。
pub trait StreamSource: Send {
    /// 拉取一批消息（至多 max 条）；空 = 当前无数据（非 EOF）
    fn poll_batch(&mut self, max: usize) -> Result<Vec<StreamRecord>, String>;
    /// 源当前水位描述（指标/日志用）
    fn describe(&self) -> String;
    /// 当前末端 offset（from=Latest 消费点）。默认 None = 源不支持
    /// （from=Latest 缺省语义退化为 0——从源起点起，诚实口径）
    fn latest_offset(&self) -> Option<u64> {
        None
    }
}

/// 单条流消息
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRecord {
    /// 游标键（Kafka = (topic, partition) 编码；内存源 = 序号）
    pub cursor: String,
    /// 源内偏移（单调序）
    pub offset: u64,
    /// RDF 序列化文本载荷（格式由流配置定）
    pub payload: Vec<u8>,
}

/// 消息载荷格式（v1 配置项定格式——嗅探归需求驱动，spec ①-④）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFormat {
    NTriples,
    Turtle,
}

/// 无游标时的起始消费点（缺省 Earliest——诚实口径，spec §6 风险表）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamFrom {
    #[default]
    Earliest,
    Latest,
}

/// 单批摄入统计（装配层指标/日志记账面——spec ADR-BY5 Prometheus 数据源）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamBatchStats {
    /// 本批 poll 到的记录数（含低于游标被滤除的行——源侧原始口径）
    pub polled: usize,
    /// 本批解析成功的记录数
    pub parsed: usize,
    /// 本批死信记录数（毒消息——不阻断流）
    pub deadlettered: usize,
    /// 本批提交的合法数据 quad 条数（applied 口径：幂等 no-op 也计——
    /// bulk_insert 既有口径先例）
    pub committed: usize,
    /// 本批后游标值（下一条待消费 offset）
    pub cursor_after: u64,
}

/// 推理物化 hook（装配层注入闭包 = 批 AX `apply_reasoning_write` 同型——
/// storage 不依赖 owl，hook 注入保红线 10）。参数 = (dataset, tx, del, ins)：
/// dataset = 本批目标引擎只读引用（推理物化须读当前已提交态——装配层
/// apply_reasoning_write 消费位；run_batch 调用点透传）；流负载形态为纯
/// 插入（v1 不支持流中删除），del 恒空切片；ins = 本批合法 quad。hook 在
/// 同事务内调用、commit 之前——返回 Err = 整批 abort 零残留（含游标不动）。
pub type ReasoningHook<D> =
    Box<dyn FnMut(&D, &mut dyn WriteTx, &[Quad], &[Quad]) -> Result<(), String> + Send>;

// ============ ADR-BY2/BY3：摄入管线 ============

/// 流摄入器：绑定单流名 + 单引擎类型（装配层每流名一个实例一个消费任务）。
pub struct StreamIngestor<D: Dataset> {
    name: String,
    source: Box<dyn StreamSource>,
    format: StreamFormat,
    batch_size: usize,
    from: StreamFrom,
    hook: Option<ReasoningHook<D>>,
    /// 引擎类型标记（D 仅出现于 run_batch 签名——fn(D) 型 PhantomData
    /// 不引入 Send/Sync/Drop 约束）
    _engine: PhantomData<fn(D)>,
}

impl<D: Dataset> StreamIngestor<D> {
    /// 构造（fail-closed 流名校验）。缺省：NTriples 格式 / batch 500 /
    /// from=Earliest / 无推理 hook——with_* 链式覆盖。
    pub fn new(name: &str, source: Box<dyn StreamSource>) -> Result<Self, String> {
        validate_stream_name(name)?;
        Ok(Self {
            name: name.to_string(),
            source,
            format: StreamFormat::NTriples,
            batch_size: DEFAULT_STREAM_BATCH_SIZE,
            from: StreamFrom::Earliest,
            hook: None,
            _engine: PhantomData,
        })
    }

    pub fn with_format(mut self, format: StreamFormat) -> Self {
        self.format = format;
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size;
        self
    }

    pub fn with_from(mut self, from: StreamFrom) -> Self {
        self.from = from;
        self
    }

    pub fn with_reasoning_hook(mut self, hook: ReasoningHook<D>) -> Self {
        self.hook = Some(hook);
        self
    }

    /// 摄入一批：游标恢复 → poll → 滤除低于游标行 → 解析（毒消息死信）→
    /// 单事务（合法 quad + 死信 quad + 游标三点维护 + 推理 hook）→ commit。
    ///
    /// 空批（poll 空）/全滤除且游标已持久无推进 = 零写短路（spec 验收
    /// 「空批零写」）。任何失败 = drop 不 commit 即整批回滚——数据/死信/
    /// 游标同生共死，重拉重放安全（ADR-BY3）。
    pub fn run_batch(&mut self, dataset: &D) -> Result<StreamBatchStats, String> {
        // ① 游标恢复（每批先读控制图——同事务推进的恢复锚；from=Latest
        // 首决断后持久化，防「latest 水位前移丢未消费段」窗口）
        let cur = recover_cursor(dataset, &self.name, self.from, self.source.latest_offset())?;
        let polled = self.source.poll_batch(self.batch_size)?;
        if polled.is_empty() {
            return Ok(StreamBatchStats {
                polled: 0,
                parsed: 0,
                deadlettered: 0,
                committed: 0,
                cursor_after: cur.offset,
            });
        }
        // ② 低于游标的记录滤除（恢复点语义：游标 = 下一条待消费，其下皆已提交；
        // from=Latest 的历史跳过与崩溃重放同走此臂）
        let fresh: Vec<&StreamRecord> = polled.iter().filter(|r| r.offset >= cur.offset).collect();
        // ③ 解析（毒消息 → 死信 quad，不阻断流——spec §1.1-③ 裁决）
        let mut valid: Vec<Quad> = Vec::new();
        let mut dead: Vec<Quad> = Vec::new();
        let mut deadlettered = 0usize;
        for rec in &fresh {
            match parse_payload(self.format, &rec.payload) {
                Ok(qs) => valid.extend(qs),
                Err(e) => {
                    deadlettered += 1;
                    dead.extend(deadletter_quads(&self.name, rec, &e));
                }
            }
        }
        let parsed = fresh.len() - deadlettered;
        // ④ 游标推进 = 本批新鲜记录最大 offset+1（坏行也推进——毒消息不阻断流）
        let next = fresh
            .iter()
            .map(|r| r.offset + 1)
            .max()
            .unwrap_or(cur.offset);
        // 零写短路：无产出且游标无推进且已持久（from=Latest 首决断不在此臂——
        // persisted=false 时必落一次游标，钉死跳过点）
        if valid.is_empty() && dead.is_empty() && next == cur.offset && cur.persisted {
            return Ok(StreamBatchStats {
                polled: polled.len(),
                parsed: 0,
                deadlettered: 0,
                committed: 0,
                cursor_after: cur.offset,
            });
        }
        // ⑤ 单事务写入（begin_write 单写者门；任一 ? 早退 = drop 回滚零残留）
        let mut tx = dataset.begin_write().map_err(|e| e.to_string())?;
        for q in valid.iter().chain(dead.iter()) {
            tx.insert(q).map_err(|e| e.to_string())?;
        }
        // 游标三点维护：remove 旧值（恢复时收集的旧三点全列）→ insert 新值
        for old in &cur.old_quads {
            tx.remove(old).map_err(|e| e.to_string())?;
        }
        let records_total = cur.records + fresh.len() as u64;
        for q in cursor_quads(&self.name, next, records_total) {
            tx.insert(&q).map_err(|e| e.to_string())?;
        }
        // ⑥ 推理物化 hook（同事务、commit 前；Err → 整批 abort 含游标不动）
        if let Some(hook) = self.hook.as_mut() {
            hook(dataset, tx.as_mut(), &[], &valid)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(StreamBatchStats {
            polled: polled.len(),
            parsed,
            deadlettered,
            committed: valid.len(),
            cursor_after: next,
        })
    }
}

/// 游标状态（recover_cursor 产物）
struct CursorState {
    /// 下一条待消费 offset（无记录按 from/ latest_offset 取值）
    offset: u64,
    /// 累计处理记录数（records 谓语持久值；无记录 = 0）
    records: u64,
    /// 游标是否已持久化（false → 本批必落一次——from=Latest 首决断钉死）
    persisted: bool,
    /// 游标节点既有 quad 全列（事务内 remove+insert 单点替换的 remove 源）
    old_quads: Vec<Quad>,
}

/// 游标恢复：读控制图游标单点（offset/records 持久值 + 旧 quad 全列）。
/// 无游标 → `from`：Earliest=0 / Latest=latest_offset（源不支持则 0）。
fn recover_cursor<D: Dataset>(
    dataset: &D,
    name: &str,
    from: StreamFrom,
    latest_offset: Option<u64>,
) -> Result<CursorState, String> {
    let g = dataset.default_graph().map_err(|e| e.to_string())?;
    let cg = control_graph_iri(name);
    let cursor = Term::NamedNode(cursor_node_iri(name));
    let old_quads: Vec<Quad> = g.quads_in_graph(&cg, Some(&cursor), None, None).collect();
    // 单点语义（正常路径单值；防御多值取最大——cursor 谓语只由本管线维护）
    let mut offset: Option<u64> = None;
    let mut records = 0u64;
    for q in &old_quads {
        let Term::Literal(l) = &q.o else {
            continue;
        };
        if let Ok(v) = l.lexical.parse::<u64>() {
            if q.p.0 == P_OFFSET {
                offset = Some(offset.map_or(v, |o| o.max(v)));
            } else if q.p.0 == P_RECORDS {
                records = records.max(v);
            }
        }
    }
    let start = match offset {
        Some(o) => o,
        None => match from {
            StreamFrom::Earliest => 0,
            StreamFrom::Latest => latest_offset.unwrap_or(0),
        },
    };
    Ok(CursorState {
        offset: start,
        records,
        persisted: offset.is_some(),
        old_quads,
    })
}

/// payload 解析（star 解析器族——RDF 1.2 严格超集，GSP 装载面同分派先例；
/// 1.1 语料逐字兼容）。任一 quad 解析失败 = 整记录毒消息（调用方落死信）。
fn parse_payload(format: StreamFormat, payload: &[u8]) -> Result<Vec<Quad>, String> {
    let parser: &dyn RdfParser = match format {
        StreamFormat::NTriples => &NTriplesStarParser,
        StreamFormat::Turtle => &TurtleStarParser,
    };
    let mut out = Vec::new();
    for res in parser.parse(payload) {
        out.push(res.map_err(|e| format!("RDF parse: {e}"))?);
    }
    Ok(out)
}

/// 死信 quad 四条组（offset/sourceCursor/error/payload 截断 512B）——
/// 全确定性（无时刻字段），重放同 offset 产出同 quad 集 = 幂等零重复
fn deadletter_quads(name: &str, rec: &StreamRecord, err: &str) -> Vec<Quad> {
    let g = Some(deadletter_graph_iri(name));
    let node = Term::NamedNode(deadletter_node_iri(name, rec.offset));
    let push = |out: &mut Vec<Quad>, p: &str, o: Term| {
        out.push(Quad {
            g: g.clone(),
            s: node.clone(),
            p: NamedNode::new(p),
            o,
        });
    };
    let mut out = Vec::with_capacity(4);
    push(&mut out, P_DL_OFFSET, int_literal(rec.offset));
    push(&mut out, P_DL_SOURCE_CURSOR, plain_literal(&rec.cursor));
    push(&mut out, P_DL_ERROR, plain_literal(err));
    push(
        &mut out,
        P_DL_PAYLOAD,
        plain_literal(&truncate_payload(&rec.payload)),
    );
    out
}

/// 游标三点组（offset/records/updatedAt）——控制图单点新值
fn cursor_quads(name: &str, offset: u64, records: u64) -> Vec<Quad> {
    let g = Some(control_graph_iri(name));
    let cursor = Term::NamedNode(cursor_node_iri(name));
    let quad = |p: &str, o: Term| Quad {
        g: g.clone(),
        s: cursor.clone(),
        p: NamedNode::new(p),
        o,
    };
    vec![
        quad(P_OFFSET, int_literal(offset)),
        quad(P_RECORDS, int_literal(records)),
        quad(P_UPDATED_AT, int_literal(epoch_millis())),
    ]
}

/// xsd:integer 类型化字面量（action 审计 typed_literal 同形态）
fn int_literal(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

/// plain 字面量（xsd:string 简写形态——RDF 1.1 §3.3 同 term 口径）
fn plain_literal(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// payload 词法截断（≤512 字节，UTF-8 lossy + char 边界安全）
fn truncate_payload(payload: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(payload);
    if lossy.len() <= MAX_DEADLETTER_PAYLOAD {
        return lossy.into_owned();
    }
    let mut end = MAX_DEADLETTER_PAYLOAD;
    while !lossy.is_char_boundary(end) {
        end -= 1;
    }
    lossy[..end].to_string()
}
