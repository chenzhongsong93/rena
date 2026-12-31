//! Event Calculus 词汇表（批 BS，ADR-BS6 命名空间定版：`https://rena.dev/ec#`
//! ——与 oag#/owl# 家族一致；深查 04 §9.2 示例的 `ns/ec#` 不采用，偏差在案）。
//!
//! 函数 IRI 落 `https://rena.dev/fn#` 家族（holdsAt/happenedBefore/intervalOverlap，
//! ADR-BS3：经 rena-sparql CustomFnResolver 注入，装配层在 rena-fuseki）。
//!
//! 时间 datatype 常量（ADR-BS2）为 XSD 标准字面量 IRI——rena-rdf 未公开
//! （仅 XSD_STRING），本模块单源（fuseki 侧 EcFnResolver 同引）。

/// ec: 命名空间
pub const EC_NS: &str = "https://rena.dev/ec#";
/// 事件类（标记用，可选——引擎不要求事件声明类型）
pub const EC_EVENT: &str = "https://rena.dev/ec#Event";
/// 事件 → 时间字面量
pub const EC_HAPPENS_AT: &str = "https://rena.dev/ec#happensAt";
/// 事件 → fluent（IRI/bnode 引用，或内联 bnode 快照）
pub const EC_INITIATES: &str = "https://rena.dev/ec#initiates";
/// 事件 → fluent
pub const EC_TERMINATES: &str = "https://rena.dev/ec#terminates";
/// fluent → 主体（fluent 声明三谓语之一）
pub const EC_FLUENT_OF: &str = "https://rena.dev/ec#fluentOf";
/// fluent → 谓语（三谓语之二；宾语须为 IRI）
pub const EC_PROP: &str = "https://rena.dev/ec#prop";
/// fluent → 值（三谓语之三）
pub const EC_VALUE: &str = "https://rena.dev/ec#value";
/// fluent 初始成立（主语 = fluent 节点；T_MIN 虚拟事件，ADR-BS5）
pub const EC_INITIALLY: &str = "https://rena.dev/ec#initially";
/// 物化区间起点（to_quads 通道；省略 = -∞ 即 initially 起点）
pub const EC_HOLDS_FROM: &str = "https://rena.dev/ec#holdsFrom";
/// 物化区间终点（to_quads 通道；省略 = +∞ 开区间）
pub const EC_HOLDS_TO: &str = "https://rena.dev/ec#holdsTo";

/// 函数命名空间（fn# 家族，ADR-BS6）
pub const FN_NS: &str = "https://rena.dev/fn#";
/// `rena:holdsAt(s, p, v, t)` → xsd:boolean（区间内成立判定）
pub const FN_HOLDS_AT: &str = "https://rena.dev/fn#holdsAt";
/// `rena:happenedBefore(e1, e2)` → xsd:boolean（事件时序严格先于）
pub const FN_HAPPENED_BEFORE: &str = "https://rena.dev/fn#happenedBefore";
/// `rena:intervalOverlap(s1, e1, s2, e2)` → xsd:boolean（半开区间相交）
pub const FN_INTERVAL_OVERLAP: &str = "https://rena.dev/fn#intervalOverlap";

// —— 时间 datatype IRI（ADR-BS2 支持面；其他 datatype 构建期拒绝） ——

pub const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
