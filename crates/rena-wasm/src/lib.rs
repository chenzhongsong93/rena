//! rena-wasm —— 嵌入式 SDK 产物面（批 AJ / ADR-AJ1~3，批 AG 最小入口升格；
//! 批 AM / ADR-AM1~3 续批）
//!
//! 产物定位：客户端/Node 内嵌引擎（`@rena/engine` 方向）——批 AG 探索批结论
//! 「技术路线成立」的落地批：单请求单数据集无状态形态（Turtle→SELECT→JSON
//! 最小面）扩为可用 SDK 面：
//!
//! - **ADR-AJ1 出口族**：`query(data, query, result_format)` 主入口——SELECT/ASK
//!   四出口（json/xml/csv/tsv，直接复用 rena-sparql `results.rs` 批 AF 序列化器
//!   家族）+ CONSTRUCT/DESCRIBE 双 RDF 出口（turtle/nt，批 C `RdfSerializer`）；
//!   形态/出口错配执行前 fail-fast（批 AF #4 同型）。`select_json` 保留为批 AG
//!   兼容别名（= `query(data, query, "json")`，ASK 松绑出 boolean——ADR-AJ1 裁决）。
//! - **ADR-AJ2 装载七格式**：`query_with_format(data, data_format, query, result_format)`
//!   显式格式参数（默认按内容嗅探不做），格式集与 gsp `parser_for_content_type`
//!   同表——NT/NQ/Turtle/TriG 走 star 族（RDF 1.2 严格超集，批 R T7 口径），
//!   JsonLd/RdfXml/RdfA 走原解析器；quad 格式（NQ/TriG/JSON-LD）装载进
//!   MemoryDataset 命名图。
//! - **ADR-AJ3 体积档**：根 Cargo.toml `[profile.wasm-release]`（opt-level="z" +
//!   LTO + codegen-units=1 + panic="abort" + strip），实测对比见台账
//!   `docs/ledger/batchAJ-embedded-sdk.md`。
//! - **ADR-AM3 瘦身档**（批 AM）：cargo features 面——`full`（缺省，七格式，
//!   批 AJ 语义零变化）与 slim 档（`--no-default-features`：仅 star 族四格式，
//!   jsonld/rdfxml/rdfa 三格式参数 fail-closed 明确报错，报错含 feature 名）；
//!   格式 gate 在 rena-rdf 侧承载（`format-jsonld`/`format-rdfxml`/`format-rdfa`，
//!   default 全开——workspace 既有消费方零感知）。
//! - **ADR-AM1 web 目标**（批 AM）：`--target web` 胶水经 `scripts/ag-wasm-smoke.sh`
//!   产出并组装进 npm/pkg（`rena_wasm_web.js`），验收页 `npm/demo/index.html`；
//!   ADR-AM2 npm 发布流（dry-run 闭环）见 npm/ README「发布操作步骤」。
//!
//! 平台无关主体（`query_impl`）+ wasm 壳（`#[wasm_bindgen]` 薄包装）：native
//! 单测直调主体，wasm 侧经 Node 冒烟钉版（scripts/ag-wasm-smoke.sh）。
//! HTTP 壳排除——浏览器场景走 HTTP 连服务端，本 crate 不引 fuseki/server
//! （依赖方向 rena-wasm → 核心 crates，红线 10 不涉；核心 pub 面只读消费）。

use rena_rdf::parser::{
    nquads_star::NQuadsStarParser, ntriples_star::NTriplesStarParser, trig::TriGStarParser,
    turtle_star::TurtleStarParser, RdfFormat, RdfParser,
};
// 批 AM（ADR-AM3）：三格式解析器随 feature 进出（full 缺省档全编入）
#[cfg(feature = "format-jsonld")]
use rena_rdf::parser::jsonld::JsonLdParser;
#[cfg(feature = "format-rdfa")]
use rena_rdf::parser::rdfa::RdfaParser;
#[cfg(feature = "format-rdfxml")]
use rena_rdf::parser::rdfxml::RdfXmlParser;
use rena_rdf::serializer::{ntriples::NTriplesSerializer, turtle::TurtleSerializer, RdfSerializer};
use rena_rdf::term::Quad;
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_sparql::results::{
    to_ask_csv, to_ask_json, to_ask_tsv, to_ask_xml, to_select_csv, to_select_json, to_select_tsv,
    to_select_xml,
};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use wasm_bindgen::prelude::*;

// ===================== ADR-AJ1：出口格式族 =====================

/// 查询结果出口格式（ADR-AJ1）：SELECT/ASK → Json/Xml/Csv/Tsv（批 AF
/// results.rs 序列化器族原样复用）；CONSTRUCT/DESCRIBE → Turtle/Nt
/// （CONSTRUCT 数据形态裁决 = 序列化 RDF 文本，非 JSON 包装）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ResultFormat {
    Json,
    Xml,
    Csv,
    Tsv,
    Turtle,
    Nt,
}

impl ResultFormat {
    /// 出口短名（错误消息/文档用）
    fn name(self) -> &'static str {
        match self {
            ResultFormat::Json => "json",
            ResultFormat::Xml => "xml",
            ResultFormat::Csv => "csv",
            ResultFormat::Tsv => "tsv",
            ResultFormat::Turtle => "turtle",
            ResultFormat::Nt => "nt",
        }
    }

    /// 是否 RDF 族出口（CONSTRUCT/DESCRIBE 专属；与形态族归属配对校验）
    fn is_rdf(self) -> bool {
        matches!(self, ResultFormat::Turtle | ResultFormat::Nt)
    }
}

/// 出口格式参数解析：短名（"json"/"xml"/"csv"/"tsv"/"turtle"/"nt"）或完整
/// 媒体类型（"application/sparql-results+json"/"text/csv"/"text/turtle"/…）
/// 双形态；token 小写归一（RFC 2045 §5.1，与 gsp 装载分派同口径）；
/// 非法 → Err fail-closed（不静默回缺省——SDK 调用方格式断言面，批 AF #5 同型）
fn parse_result_format(s: &str) -> Result<ResultFormat, String> {
    let f = s
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let rf = match f.as_str() {
        "json" | "application/sparql-results+json" => ResultFormat::Json,
        "xml" | "application/sparql-results+xml" => ResultFormat::Xml,
        "csv" | "text/csv" => ResultFormat::Csv,
        "tsv" | "text/tab-separated-values" => ResultFormat::Tsv,
        "turtle" | "ttl" | "text/turtle" => ResultFormat::Turtle,
        "nt" | "ntriples" | "application/n-triples" => ResultFormat::Nt,
        _ => return Err(format!("unsupported result_format: {s}")),
    };
    Ok(rf)
}

// ===================== ADR-AJ2：装载七格式 =====================

/// 装载格式参数解析：短名（"turtle"/"ntriples"/"nquads"/"trig"/"jsonld"/
/// "rdfxml"/"rdfa"，任务面钦定七短名）或完整媒体类型（经
/// `RdfFormat::from_content_type` 单源——与 gsp `parser_for_content_type`
/// 同表）；非法 → Err fail-closed。默认按内容嗅探**不做**（显式参数形态，
/// 缺省装载 = turtle 由入口层钉死）
fn parse_data_format(s: &str) -> Result<RdfFormat, String> {
    let f = s
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let fmt = match f.as_str() {
        "turtle" | "ttl" => RdfFormat::Turtle,
        "ntriples" | "nt" => RdfFormat::NTriples,
        "nquads" | "nq" => RdfFormat::NQuads,
        "trig" => RdfFormat::TriG,
        "jsonld" | "json-ld" => RdfFormat::JsonLd,
        "rdfxml" | "rdf/xml" => RdfFormat::RdfXml,
        "rdfa" => RdfFormat::RdfA,
        // 完整媒体类型兜底（gsp 分派表单源复用，忽略 `;` 参数已在上游剥离）
        _ => RdfFormat::from_content_type(&f)
            .ok_or_else(|| format!("unsupported data_format: {s}"))?,
    };
    Ok(fmt)
}

/// 装载格式 → parser 分派（gsp.rs `parser_for_content_type` 分派表逐字对齐）：
/// NT/NQ/Turtle/TriG 走 **star 族**（RDF 1.2 严格超集——`<< >>`/`<<( )>>`/
/// `{| |}`/VERSION/@dir 全形态可达，1.1 语料子集逐字兼容，批 R T7 口径）；
/// JsonLd/RdfXml/RdfA 无 1.2 面，保持原解析器。
///
/// 批 AM（ADR-AM3）：三格式解析器随 feature 进出——slim 档（缺席 feature）下
/// 对应臂 fail-closed 明确报错（含 feature 名与瘦身档语义），不静默降级、
/// 也不误报「格式名不存在」（`parse_data_format` 名字解析层仍认识七格式）
fn parser_for_data_format(fmt: RdfFormat) -> Result<Box<dyn RdfParser>, String> {
    match fmt {
        RdfFormat::NTriples => Ok(Box::new(NTriplesStarParser)),
        RdfFormat::NQuads => Ok(Box::new(NQuadsStarParser)),
        RdfFormat::Turtle => Ok(Box::new(TurtleStarParser)),
        RdfFormat::TriG => Ok(Box::new(TriGStarParser)),
        #[cfg(feature = "format-jsonld")]
        RdfFormat::JsonLd => Ok(Box::new(JsonLdParser)),
        #[cfg(not(feature = "format-jsonld"))]
        RdfFormat::JsonLd => Err(
            "data_format 'jsonld' 未编入本构建档：rena-wasm 缺 feature `format-jsonld`（slim 档仅 star 族四格式 turtle/ntriples/nquads/trig；full 档见 Cargo.toml [features]）"
                .to_string(),
        ),
        // 批 CE 四格式（P3 #10）：wasm SDK v0 承诺面外——fail-closed 明确
        // 报错（嵌入式装载面七格式不变；新四格式为服务端 GSP/LOAD 面）
        RdfFormat::Hdt
        | RdfFormat::Obo
        | RdfFormat::GraphMl
        | RdfFormat::Gexf
        | RdfFormat::YamlLd
        | RdfFormat::Toon => Err(format!(
            "data_format '{fmt:?}' 不在 rena-wasm SDK 承诺面（服务端 GSP/LOAD 可用；SDK 面需求驱动再开）"
        )),
        #[cfg(feature = "format-rdfxml")]
        RdfFormat::RdfXml => Ok(Box::new(RdfXmlParser)),
        #[cfg(not(feature = "format-rdfxml"))]
        RdfFormat::RdfXml => Err(
            "data_format 'rdfxml' 未编入本构建档：rena-wasm 缺 feature `format-rdfxml`（slim 档仅 star 族四格式 turtle/ntriples/nquads/trig；full 档见 Cargo.toml [features]）"
                .to_string(),
        ),
        #[cfg(feature = "format-rdfa")]
        RdfFormat::RdfA => Ok(Box::new(RdfaParser)),
        #[cfg(not(feature = "format-rdfa"))]
        RdfFormat::RdfA => Err(
            "data_format 'rdfa' 未编入本构建档：rena-wasm 缺 feature `format-rdfa`（slim 档仅 star 族四格式 turtle/ntriples/nquads/trig；full 档见 Cargo.toml [features]）"
                .to_string(),
        ),
    }
}

/// 数据文本 → MemoryDataset（ADR-AJ2：七格式装载）。quad 格式（NQ/TriG/
/// JSON-LD）体内图名原样入库（tx.insert 携 g 字段进命名图）——GSP 的
/// 「目标覆盖体内图名」语义属 HTTP 图视图，SDK 单数据集形态不做覆盖。
/// 批 AM（ADR-AM3）：slim 档缺席格式的 fail-closed 在分派层发生（见上）
fn load_data(data: &str, fmt: RdfFormat) -> Result<MemoryDataset, String> {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().map_err(|e| e.to_string())?;
    for q in parser_for_data_format(fmt)?.parse(data.as_bytes()) {
        let q: Quad = q.map_err(|e| format!("RDF parse: {e}"))?;
        tx.insert(&q).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(ds)
}

// ===================== 查询主体（平台无关） =====================

/// RDF 族出口序列化（CONSTRUCT/DESCRIBE quads → Turtle/Nt 文本；批 C
/// `RdfSerializer` 复用——最小逐行形态，前缀缩写美化非 SDK 面承诺）
fn serialize_rdf(quads: &[Quad], rf: ResultFormat) -> Result<String, String> {
    let ser: &dyn RdfSerializer = match rf {
        ResultFormat::Turtle => &TurtleSerializer,
        ResultFormat::Nt => &NTriplesSerializer,
        _ => unreachable!("form/format mismatch rejected before execute"),
    };
    let mut buf = Vec::new();
    ser.serialize(&mut quads.iter().cloned(), &mut buf)
        .map_err(|e| format!("serialize: {e}"))?;
    String::from_utf8(buf).map_err(|e| format!("serialize: {e}"))
}

/// 查询主体（平台无关纯函数，native 单测直调点）：装载 → parse → translate →
/// 形态/出口配对校验（fail-fast，执行前——批 AF #4 同型）→ execute → 出口序列化。
/// 四形态全支持：SELECT/ASK 四出口 + CONSTRUCT/DESCRIBE 双 RDF 出口（ADR-AJ1）。
pub fn query_impl(
    data: &str,
    data_format: &str,
    query: &str,
    result_format: &str,
) -> Result<String, String> {
    let fmt = parse_data_format(data_format)?;
    let ds = load_data(data, fmt)?;
    execute_on_dataset(&ds, query, result_format)
}

/// 对**已装载**数据集执行查询（批 BM：Store 句柄复用面主体——单发 `query_impl`
/// = `load_data` + 本函数，装载/查询两段单源不漂移；native 单测直调点）
pub fn execute_on_dataset(
    ds: &MemoryDataset,
    query: &str,
    result_format: &str,
) -> Result<String, String> {
    let rf = parse_result_format(result_format)?;
    let q = parse_query(query).map_err(|e| format!("parse: {e}"))?;
    let alg = algebra::translate(&q).map_err(|e| format!("translate: {e}"))?;

    // 形态/出口配对校验（执行前 fail-fast，不空跑重查询）：
    // SELECT/ASK → json/xml/csv/tsv；CONSTRUCT/DESCRIBE → turtle/nt
    let form_is_rdf = matches!(
        alg.form,
        QueryForm::Construct { .. } | QueryForm::Describe { .. }
    );
    let form_name = match &alg.form {
        QueryForm::Select { .. } => "SELECT",
        QueryForm::Ask => "ASK",
        QueryForm::Construct { .. } => "CONSTRUCT",
        QueryForm::Describe { .. } => "DESCRIBE",
    };
    if rf.is_rdf() != form_is_rdf {
        return Err(format!(
            "result_format '{}' 与 {} 形态错配（SELECT/ASK → json/xml/csv/tsv；CONSTRUCT/DESCRIBE → turtle/nt）",
            rf.name(),
            form_name
        ));
    }

    match execute_query(ds, &alg).map_err(|e| format!("exec: {e}"))? {
        QueryResult::Select(rows) => {
            // 投影变量序（fuseki 出口同源：非 `*` 投影原序 / `*` 首见序）
            let vars = q
                .select_projection_vars()
                .ok_or_else(|| "select form expected".to_string())?;
            match rf {
                // pretty 呈现（批 Z gap⑤ 口径，fuseki 出口同源）
                ResultFormat::Json => serde_json::to_string_pretty(&to_select_json(&vars, &rows))
                    .map_err(|e| format!("serialize: {e}")),
                ResultFormat::Xml => Ok(to_select_xml(&vars, &rows)),
                ResultFormat::Csv => Ok(to_select_csv(&vars, &rows)),
                ResultFormat::Tsv => Ok(to_select_tsv(&vars, &rows)),
                // RDF 族已在配对校验拒绝，不可达
                ResultFormat::Turtle | ResultFormat::Nt => {
                    unreachable!("form/format mismatch rejected before execute")
                }
            }
        }
        QueryResult::Ask(b) => match rf {
            ResultFormat::Json => {
                serde_json::to_string_pretty(&to_ask_json(b)).map_err(|e| format!("serialize: {e}"))
            }
            ResultFormat::Xml => Ok(to_ask_xml(b)),
            ResultFormat::Csv => Ok(to_ask_csv(b)),
            ResultFormat::Tsv => Ok(to_ask_tsv(b)),
            ResultFormat::Turtle | ResultFormat::Nt => {
                unreachable!("form/format mismatch rejected before execute")
            }
        },
        // CONSTRUCT/DESCRIBE 同走 RDF 出口（quads 恒默认图——g=None，
        // Turtle 序列化器命名图拒绝面不可达）
        QueryResult::Construct(quads) | QueryResult::Describe(quads) => serialize_rdf(&quads, rf),
    }
}

// ===================== wasm 壳（#[wasm_bindgen] 薄包装） =====================

/// wasm 主入口①（ADR-AJ1）：数据（缺省 Turtle 装载，批 AG 同口径）+ 任意
/// 四形态查询 + 出口格式 → 结果文本；Err = JsError（fail-closed 不静默错答）
#[wasm_bindgen]
pub fn query(data: &str, query: &str, result_format: &str) -> Result<String, JsValue> {
    query_impl(data, "turtle", query, result_format).map_err(|e| JsValue::from_str(&e))
}

/// wasm 主入口②（ADR-AJ2）：显式数据装载格式（七格式短名/媒体类型）+
/// 查询 + 出口格式 → 结果文本；quad 格式装载进 MemoryDataset 命名图
#[wasm_bindgen]
pub fn query_with_format(
    data: &str,
    data_format: &str,
    query: &str,
    result_format: &str,
) -> Result<String, JsValue> {
    query_impl(data, data_format, query, result_format).map_err(|e| JsValue::from_str(&e))
}

/// wasm 兼容入口（批 AG 面）：= `query(data_turtle, query, "json")`。
/// 批 AJ 松绑注记（ADR-AJ1 裁决）：原「仅 SELECT fail-closed」升格为
/// SELECT/ASK 均出 JSON（与主入口/HTTP 协议面同构——AG 探索批本就
/// 「非完整 SDK 承诺」，语义升格记录在案）
#[wasm_bindgen]
pub fn select_json(data_turtle: &str, query: &str) -> Result<String, JsValue> {
    query_impl(data_turtle, "turtle", query, "json").map_err(|e| JsValue::from_str(&e))
}

/// wasm 入口③：引擎版本（冒烟自识别用；rustc 版本通道留完整 SDK 批）
#[wasm_bindgen]
pub fn version() -> String {
    format!("rena-wasm {}", env!("CARGO_PKG_VERSION"))
}

// ===================== 批 BM：有状态 Store 句柄 API =====================
//
// 对标 Oxigraph 嵌入式 Store 形态（报告 rena-oxigraph-benchmark-2026-09-01
// §2.2/§4）：单发 `query` 每次全量装载（@1M ~5s）vs Store 复用（装载一次
// 查询多次，0.03-53ms）——差距 ~10⁴× 全在 SDK 形态。本面补齐：
// `create_store`（装载入句柄表）→ `query_store`（复用已装载实例）→
// `free_store`（显式释放）。
//
// 错误约定与单发面同风格：Err = JsValue（JS throw，fail-closed 不静默错答）
// ——冒烟 ⑥ 面即以 try/catch 消费，无需 error_message() 旁路通道。
//
// 句柄表：wasm32 单线程，thread_local RefCell<HashMap<u32, MemoryDataset>>
// （仓库 Rc<RefCell> 影子共享先例风格，批 Q2 UnionView）；句柄 id 从 1 起
// 单调分配，**0 恒为无效保留位**（JS 侧 falsy 句柄零误用面）。
//
// 统计装配注记（批 BM 实测裁决：**不接**）：曾试 create 时一次性收集
// `MemStatsProvider`（fuseki state.rs 同款）供 query_store 统计驱动计划——
// @100k 复测全面劣化（F1 85 vs 66ms / P1 0.26 vs 0.09ms / create +1.7s：
// 物理路径瓶颈在 MemoryDataset p/o 起首图段扫〔Debt #61〕，统计改计划
// 无济于事反添收集成本），回退为与单发面同 `ExecConfig::default()` 逐字
// 单源。F1 残余 ~60ms 的根因定位见批 BM 台账（Debt #61，归后续批）。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

thread_local! {
    /// 句柄表：id → 已装载 MemoryDataset
    static STORES: RefCell<HashMap<u32, MemoryDataset>> = RefCell::new(HashMap::new());
    /// 下一句柄 id（1 起单调；u32 溢出 = 42 亿次创建，SDK 面不可达，不设防）
    static NEXT_STORE_ID: Cell<u32> = const { Cell::new(1) };
}

/// 装载并入句柄表（批 BM 主体，native 单测直调点）：格式分派/装载复用
/// 单发面 `parse_data_format` + `load_data` 单源；失败 Err（**不入表**，
/// 句柄表无半装载残留）。返回新分配句柄 id（≥1）
pub fn create_store_impl(data: &str, data_format: &str) -> Result<u32, String> {
    let fmt = parse_data_format(data_format)?;
    let ds = load_data(data, fmt)?;
    let id = NEXT_STORE_ID.with(|n| {
        let id = n.get();
        n.set(id.wrapping_add(1));
        id
    });
    STORES.with(|m| m.borrow_mut().insert(id, ds));
    Ok(id)
}

/// 复用句柄执行查询（批 BM 主体，native 单测直调点）：出口族与单发面
/// `execute_on_dataset` 单源（六出口 json/xml/csv/tsv/turtle/nt + 形态配对
/// fail-fast 全同）；无效句柄 → Err fail-closed（不空跑不静默）
pub fn query_store_impl(handle: u32, query: &str, result_format: &str) -> Result<String, String> {
    STORES.with(|m| {
        let map = m.borrow();
        let ds = map
            .get(&handle)
            .ok_or_else(|| format!("invalid store handle: {handle}"))?;
        execute_on_dataset(ds, query, result_format)
    })
}

/// 显式释放句柄（批 BM 主体，native 单测直调点）：无效句柄 → Err
/// fail-closed（重复 free / 未 create / 已 free 同报）；成功后该句柄不可再用
pub fn free_store_impl(handle: u32) -> Result<(), String> {
    STORES.with(|m| {
        m.borrow_mut()
            .remove(&handle)
            .map(|_| ())
            .ok_or_else(|| format!("invalid store handle: {handle}"))
    })
}

/// 句柄表当前大小（测试/冒烟泄漏观测面）
pub fn store_count_impl() -> usize {
    STORES.with(|m| m.borrow().len())
}

/// wasm 入口④（批 BM）：装载（缺省 Turtle，与单发 `query` 同口径）→
/// 句柄 id；装载失败 Err = JsValue（JS throw——单发面同约定）
#[wasm_bindgen]
pub fn create_store(data: &str) -> Result<u32, JsValue> {
    create_store_impl(data, "turtle").map_err(|e| JsValue::from_str(&e))
}

/// wasm 入口⑤（批 BM）：显式装载格式（七格式短名/媒体类型）→ 句柄 id
#[wasm_bindgen]
pub fn create_store_with_format(data: &str, data_format: &str) -> Result<u32, JsValue> {
    create_store_impl(data, data_format).map_err(|e| JsValue::from_str(&e))
}

/// wasm 入口⑥（批 BM）：复用已装载实例执行查询（六出口与单发面单源）；
/// 无效句柄 / 查询错 / 形态错配 → Err = JsValue（fail-closed）
#[wasm_bindgen]
pub fn query_store(handle: u32, query: &str, result_format: &str) -> Result<String, JsValue> {
    query_store_impl(handle, query, result_format).map_err(|e| JsValue::from_str(&e))
}

/// wasm 入口⑦（批 BM）：显式释放句柄（防句柄表泄漏）；无效句柄 Err（含
/// 重复 free / 未 create / 已 free）
#[wasm_bindgen]
pub fn free_store(handle: u32) -> Result<(), JsValue> {
    free_store_impl(handle).map_err(|e| JsValue::from_str(&e))
}

/// wasm 入口⑧（批 BM）：句柄表当前大小（泄漏观测面）
#[wasm_bindgen]
pub fn store_count() -> usize {
    store_count_impl()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 通用小数据（单解行——出口族逐字断言的确定性基础）
    const TTL: &str = "@prefix : <http://ex.org/> .\n:alice :name \"Alice\" ; :age 30 .\n";

    // 覆盖:批 AG（ADR-AG1）——native 直调主体：装载→SELECT→JSON 全链 + 双行断言
    #[test]
    fn select_smoke_native() {
        let out = query_impl(
            "@prefix : <http://ex.org/> .\n:alice :knows :bob ; :name \"Alice\" .\n:carol :knows :alice .",
            "turtle",
            "PREFIX : <http://ex.org/>\nSELECT ?s ?o WHERE { ?s :knows ?o }",
            "json",
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["head"]["vars"], serde_json::json!(["s", "o"]));
        assert_eq!(v["results"]["bindings"].as_array().unwrap().len(), 2);
        assert!(out.contains("http://ex.org/alice"));
    }

    // 覆盖:批 AG（ADR-AG1，批 AJ 回刷）——fail-closed：坏查询/坏 Turtle/
    // 非法出口格式明确 Err（原「非 SELECT Err」面升格为 ASK 出口，见 aj1_ask_four_exits 锁）
    #[test]
    fn bad_query_bad_data_and_bad_format_fail_closed() {
        assert!(query_impl("", "turtle", "SELECT ?x WHERE { broken", "json").is_err());
        assert!(query_impl(
            "this is not turtle",
            "turtle",
            "SELECT * WHERE { ?s ?p ?o }",
            "json"
        )
        .is_err());
        assert!(query_impl("", "turtle", "SELECT ?x WHERE { ?x ?y ?z }", "yaml").is_err());
    }

    // 覆盖:批 AJ（ADR-AJ1）——SELECT 四出口逐字：xml/csv/tsv 逐字节 +
    // json pretty 结构（序列化器族为 rena-sparql 批 AF 既有件，此处锁
    // SDK 分派面逐字形态）
    #[test]
    fn aj1_select_four_exits_verbatim() {
        let q = "PREFIX : <http://ex.org/>\nSELECT ?s ?n WHERE { ?s :name ?n }";
        let xml = query_impl(TTL, "turtle", q, "xml").unwrap();
        assert_eq!(
            xml,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <sparql xmlns=\"http://www.w3.org/2005/sparql-results#\" xmlns:its=\"http://www.w3.org/2005/11/its\" its:version=\"2.0\">\n\
             <head>\n<variable name=\"s\"/>\n<variable name=\"n\"/>\n</head>\n<results>\n<result>\n\
             <binding name=\"s\"><uri>http://ex.org/alice</uri></binding>\n\
             <binding name=\"n\"><literal>Alice</literal></binding>\n\
             </result>\n</results>\n</sparql>\n"
        );
        // CSV：首行变量名（无 ?），W3C 裸 IRI（无尖括号），CRLF 行尾
        assert_eq!(
            query_impl(TTL, "turtle", q, "csv").unwrap(),
            "s,n\r\nhttp://ex.org/alice,Alice\r\n"
        );
        // TSV：首行 ? 前缀，字面量带引号，LF 行尾
        assert_eq!(
            query_impl(TTL, "turtle", q, "tsv").unwrap(),
            "?s\t?n\n<http://ex.org/alice>\t\"Alice\"\n"
        );
        // JSON：pretty + head.vars 序 + 绑定结构
        let json = query_impl(TTL, "turtle", q, "application/sparql-results+json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["head"]["vars"], serde_json::json!(["s", "n"]));
        assert_eq!(v["results"]["bindings"][0]["n"]["value"], "Alice");
        // 短名/媒体类型双形态同义
        assert_eq!(query_impl(TTL, "turtle", q, "json").unwrap(), json);
    }

    // 覆盖:批 AJ（ADR-AJ1）——ASK 四出口（批 AG「仅 SELECT」松绑面：ASK
    // 经主入口出 boolean——ADR-AJ1 裁决的回归锁）+ select_json 兼容别名同义
    #[test]
    fn aj1_ask_four_exits() {
        let q = "PREFIX : <http://ex.org/>\nASK { :alice :name ?n }";
        assert_eq!(query_impl(TTL, "turtle", q, "tsv").unwrap(), "true\n");
        assert_eq!(query_impl(TTL, "turtle", q, "csv").unwrap(), "true\r\n");
        let json = query_impl(TTL, "turtle", q, "json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["boolean"], true);
        assert!(query_impl(TTL, "turtle", q, "xml")
            .unwrap()
            .contains("<boolean>true</boolean>"));
        // 假分支
        assert_eq!(
            query_impl(
                TTL,
                "turtle",
                "PREFIX : <http://ex.org/>\nASK { :alice :nope ?x }",
                "tsv"
            )
            .unwrap(),
            "false\n"
        );
        // 批 AG 兼容别名升格同义（原「仅 SELECT」面松绑——ADR-AJ1）
        assert_eq!(select_json_impl(TTL, q).unwrap(), json);
    }

    // 覆盖:批 AJ（ADR-AJ1）——CONSTRUCT turtle/nt 双出口（数据形态裁决 =
    // 序列化 RDF 文本；批 C RdfSerializer 最小逐行形态）
    #[test]
    fn aj1_construct_turtle_and_nt() {
        let q = "PREFIX : <http://ex.org/>\nCONSTRUCT { ?s :label ?n } WHERE { ?s :name ?n }";
        let line = "<http://ex.org/alice> <http://ex.org/label> \"Alice\" .\n";
        assert_eq!(query_impl(TTL, "turtle", q, "turtle").unwrap(), line);
        assert_eq!(query_impl(TTL, "turtle", q, "nt").unwrap(), line);
        // 媒体类型形态同义
        assert_eq!(query_impl(TTL, "turtle", q, "text/turtle").unwrap(), line);
    }

    // 覆盖:批 AJ（ADR-AJ1）——DESCRIBE turtle 出口（对称闭合：目标作为
    // 主语的所有 quad；行序非 SDK 承诺面，按行集合断言）
    #[test]
    fn aj1_describe_turtle() {
        let out = query_impl(TTL, "turtle", "DESCRIBE <http://ex.org/alice>", "turtle").unwrap();
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            vec![
                "<http://ex.org/alice> <http://ex.org/age> \"30\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
                "<http://ex.org/alice> <http://ex.org/name> \"Alice\" .",
            ]
        );
    }

    // 覆盖:批 AJ（ADR-AJ1/2）——fail-closed 面：形态/出口错配双向 +
    // 非法装载格式 + 非法出口格式（SDK 调用方格式断言面）
    #[test]
    fn aj_form_format_mismatch_fail_closed() {
        // SELECT + RDF 族出口 → Err（执行前 fail-fast，不空跑）
        let err = query_impl(TTL, "turtle", "SELECT * WHERE { ?s ?p ?o }", "turtle").unwrap_err();
        assert!(err.contains("SELECT"), "{err}");
        // CONSTRUCT + 结果族出口 → Err
        let err = query_impl(
            TTL,
            "turtle",
            "PREFIX : <http://ex.org/>\nCONSTRUCT { ?s ?p ?o } WHERE { ?s :name ?o }",
            "json",
        )
        .unwrap_err();
        assert!(err.contains("CONSTRUCT"), "{err}");
        // 非法装载格式短名
        assert!(query_impl(TTL, "bogus", "SELECT * WHERE { ?s ?p ?o }", "json").is_err());
        // 装载格式与内容不符（turtle 内容按 nquads 解析 → RDF parse Err）
        assert!(query_impl(
            ":a :b :c .",
            "nquads",
            "SELECT * WHERE { ?s ?p ?o }",
            "json"
        )
        .is_err());
        // 非法出口格式（短名/媒体类型均不命中）
        assert!(query_impl(TTL, "turtle", "SELECT * WHERE { ?s ?p ?o }", "srx").is_err());
    }

    // 覆盖:批 AJ（ADR-AJ2）——NQ 装载：命名图 quad 入 MemoryDataset 命名图
    // （GRAPH 图作用域查询命中 + 默认图查询不命中——体内图名原样入库，
    // SDK 形态无 GSP「目标覆盖」语义）
    #[test]
    fn aj2_nq_named_graph_load_and_query() {
        let nq = "<http://ex.org/s1> <http://ex.org/p1> \"v1\" <http://ex.org/g1> .\n\
                  <http://ex.org/s2> <http://ex.org/p2> \"v2\" .\n";
        // GRAPH 作用域：仅 g1 内 s1
        let out = query_impl(
            nq,
            "nquads",
            "SELECT ?s WHERE { GRAPH <http://ex.org/g1> { ?s ?p ?o } }",
            "tsv",
        )
        .unwrap();
        assert_eq!(out, "?s\n<http://ex.org/s1>\n");
        // 默认图作用域：仅无图名 s2（命名图不入默认图）
        let out = query_impl(nq, "nquads", "SELECT ?s WHERE { ?s ?p ?o }", "tsv").unwrap();
        assert_eq!(out, "?s\n<http://ex.org/s2>\n");
        // 媒体类型形态同义
        let out2 = query_impl(
            nq,
            "application/n-quads",
            "SELECT ?s WHERE { GRAPH <http://ex.org/g1> { ?s ?p ?o } }",
            "tsv",
        )
        .unwrap();
        assert_eq!(out2, "?s\n<http://ex.org/s1>\n");
    }

    // 覆盖:批 AJ（ADR-AJ2）——装载七格式矩阵：star 族四件（NT/NQ/Turtle/
    // TriG）+ 原解析器三件（JsonLd/RdfXml/RdfA）各一最小语料，装载后
    // 同一查询面取值（gsp parser_for_content_type 分派表对齐锁）。
    // 批 AM（ADR-AM3）：三格式语料臂随 feature 进出——full（缺省）档跑全集
    // （= full 档零退化回归锚）；slim 档由 am3_slim_* 锁补位（缺席面 fail-closed）
    #[cfg(all(
        feature = "format-jsonld",
        feature = "format-rdfxml",
        feature = "format-rdfa"
    ))]
    #[test]
    fn aj2_seven_format_load_matrix() {
        let q = "SELECT ?n WHERE { ?s <http://ex.org/name> ?n }";
        // 各格式最小语料均产出 (:alice, name, "Alice") 一解
        let cases: &[(&str, &str)] = &[
            // Turtle（star 族，缺省装载同口径）
            ("turtle", TTL),
            // N-Triples（star 族）
            (
                "ntriples",
                "<http://ex.org/alice> <http://ex.org/name> \"Alice\" .\n",
            ),
            // N-Quads（star 族；默认图行）
            (
                "nquads",
                "<http://ex.org/alice> <http://ex.org/name> \"Alice\" .\n",
            ),
            // TriG（star 族；默认图块）
            (
                "trig",
                "@prefix : <http://ex.org/> .\n{ :alice :name \"Alice\" . }\n",
            ),
            // JSON-LD（原解析器）
            (
                "jsonld",
                "{\"@context\": {\"ex\": \"http://ex.org/\"}, \"@id\": \"http://ex.org/alice\", \"ex:name\": \"Alice\"}",
            ),
            // RDF-XML（原解析器）
            (
                "rdfxml",
                "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:ex=\"http://ex.org/\">\n  \
                 <rdf:Description rdf:about=\"http://ex.org/alice\"><ex:name>Alice</ex:name></rdf:Description>\n</rdf:RDF>",
            ),
            // RDFa（原解析器）
            (
                "rdfa",
                "<html prefix=\"ex: http://ex.org/\"><body>\
                 <div about=\"http://ex.org/alice\"><span property=\"ex:name\" content=\"Alice\">Alice</span></div>\
                 </body></html>",
            ),
        ];
        for (fmt, data) in cases {
            let out = query_impl(data, fmt, q, "tsv")
                .unwrap_or_else(|e| panic!("format {fmt} failed: {e}"));
            assert_eq!(out, "?n\n\"Alice\"\n", "format {fmt}");
        }
    }

    // 覆盖:批 AG（ADR-AG1，批 AJ 保留）——select_json 兼容别名经主入口
    // 实现的等价性（ASK 松绑回归见 aj1_ask_four_exits）
    fn select_json_impl(data_turtle: &str, query: &str) -> Result<String, String> {
        query_impl(data_turtle, "turtle", query, "json")
    }

    // ===================== 批 AM（ADR-AM3）：瘦身档测试锁 =====================

    // 覆盖:批 AM（ADR-AM3）——slim 档缺席格式 fail-closed：jsonld 短名/媒体
    // 类型双形态均报「未编入本构建档 + feature 名」（非「格式名不存在」——
    // parse_data_format 名字解析层仍认识七格式，报错发生在分派层）
    #[cfg(not(feature = "format-jsonld"))]
    #[test]
    fn am3_slim_jsonld_fail_closed() {
        let q = "SELECT * WHERE { ?s ?p ?o }";
        for fmt in ["jsonld", "json-ld", "application/ld+json"] {
            match query_impl("{\"@id\": \"http://ex.org/a\"}", fmt, q, "json") {
                Err(e) => {
                    assert!(e.contains("format-jsonld"), "fmt={fmt}: {e}");
                    assert!(e.contains("jsonld"), "fmt={fmt}: {e}");
                }
                Ok(v) => panic!("fmt={fmt} 应 fail-closed，却 Ok: {v}"),
            }
        }
    }

    // 覆盖:批 AM（ADR-AM3）——slim 档缺席格式 fail-closed：rdfxml/rdfa 两件
    // （与 jsonld 锁同型；三锁独立成测便于按 feature 粒度归因）
    #[cfg(not(feature = "format-rdfxml"))]
    #[test]
    fn am3_slim_rdfxml_fail_closed() {
        let err = query_impl(
            "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/>",
            "rdfxml",
            "SELECT * WHERE { ?s ?p ?o }",
            "json",
        )
        .unwrap_err();
        assert!(
            err.contains("format-rdfxml") && err.contains("rdfxml"),
            "{err}"
        );
    }

    #[cfg(not(feature = "format-rdfa"))]
    #[test]
    fn am3_slim_rdfa_fail_closed() {
        let err = query_impl(
            "<html><body></body></html>",
            "rdfa",
            "SELECT * WHERE { ?s ?p ?o }",
            "json",
        )
        .unwrap_err();
        assert!(err.contains("format-rdfa") && err.contains("rdfa"), "{err}");
    }

    // 覆盖:批 AM（ADR-AM3）——slim 档功能面回归：star 族四格式全通（slim 面
    // 语义 = 缺席三格式明确报错，在场四格式行为零变化——出口/查询面沿用批 AJ 锁）
    #[cfg(not(all(
        feature = "format-jsonld",
        feature = "format-rdfxml",
        feature = "format-rdfa"
    )))]
    #[test]
    fn am3_slim_star_family_available() {
        let q = "SELECT ?n WHERE { ?s <http://ex.org/name> ?n }";
        // star 族四格式最小语料（与批 AJ 七格式矩阵同源子集）
        let cases: &[(&str, &str)] = &[
            ("turtle", TTL),
            (
                "ntriples",
                "<http://ex.org/alice> <http://ex.org/name> \"Alice\" .\n",
            ),
            (
                "nquads",
                "<http://ex.org/alice> <http://ex.org/name> \"Alice\" .\n",
            ),
            (
                "trig",
                "@prefix : <http://ex.org/> .\n{ :alice :name \"Alice\" . }\n",
            ),
        ];
        for (fmt, data) in cases {
            assert_eq!(
                query_impl(data, fmt, q, "tsv").unwrap_or_else(|e| panic!("slim star {fmt}: {e}")),
                "?n\n\"Alice\"\n",
                "slim star {fmt}"
            );
        }
    }

    // 覆盖:批 AM（ADR-AM3）——full 档零退化锚：jsonld 装载短名 + 媒体类型
    // 双形态成功（七格式全集回归由 aj2_seven_format_load_matrix 承载，本锁
    // 独立钉 format-jsonld 转发链——rena-wasm feature → rena-rdf feature）
    #[cfg(feature = "format-jsonld")]
    #[test]
    fn am3_full_jsonld_gate_zero_regression() {
        let jsonld = "{\"@context\": {\"ex\": \"http://ex.org/\"}, \"@id\": \"http://ex.org/alice\", \"ex:name\": \"Alice\"}";
        let q = "SELECT ?n WHERE { ?s <http://ex.org/name> ?n }";
        for fmt in ["jsonld", "application/ld+json"] {
            assert_eq!(
                query_impl(jsonld, fmt, q, "tsv").unwrap_or_else(|e| panic!("full {fmt}: {e}")),
                "?n\n\"Alice\"\n",
                "full {fmt}"
            );
        }
    }

    // ===================== 批 BM：Store 句柄 API 测试锁 =====================

    // 覆盖:批 BM——核心等价锁：create_store → 多次 query_store，四形态多轮
    // 结果与单发 query_impl **逐字一致**（同一数据同一查询——复用装载零语义
    // 漂移；SELECT/ASK/CONSTRUCT 三面 + 出口族 json/tsv/turtle）
    #[test]
    fn bm_store_reuse_equivalent_to_single_shot() {
        let data = "@prefix : <http://ex.org/> .\n:alice :knows :bob ; :name \"Alice\" .\n:carol :knows :alice .\n";
        let queries: &[(&str, &str)] = &[
            (
                "json",
                "PREFIX : <http://ex.org/>\nSELECT ?s ?o WHERE { ?s :knows ?o }",
            ),
            (
                "tsv",
                "PREFIX : <http://ex.org/>\nASK { :alice :knows :bob }",
            ),
            (
                "turtle",
                "PREFIX : <http://ex.org/>\nCONSTRUCT { ?s :peer ?o } WHERE { ?s :knows ?o }",
            ),
            (
                "json",
                "PREFIX : <http://ex.org/>\nSELECT ?x WHERE { :alice :knows+ ?x }",
            ),
        ];
        let h = create_store_impl(data, "turtle").unwrap();
        // 同句柄重复查询两次（复用面回归：第二轮与第一轮逐字同——无状态残留）
        for _round in 0..2 {
            for (rf, q) in queries {
                assert_eq!(
                    query_store_impl(h, q, rf).unwrap(),
                    query_impl(data, "turtle", q, rf).unwrap(),
                    "rf={rf} q={q}"
                );
            }
        }
        free_store_impl(h).unwrap();
    }

    // 覆盖:批 BM——free 后句柄失效 fail-closed：query_store / 重复 free 均
    // Err（错误含句柄号）；句柄表计数回落（泄漏观测面）
    #[test]
    fn bm_free_store_invalidates_handle() {
        let before = store_count_impl();
        let h = create_store_impl(
            "<http://ex.org/a> <http://ex.org/b> <http://ex.org/c> .",
            "turtle",
        )
        .unwrap();
        assert_eq!(store_count_impl(), before + 1);
        free_store_impl(h).unwrap();
        assert_eq!(store_count_impl(), before);
        // 释放后查询 → fail-closed
        let err = query_store_impl(h, "SELECT * WHERE { ?s ?p ?o }", "json").unwrap_err();
        assert!(err.contains("invalid store handle"), "{err}");
        assert!(err.contains(&h.to_string()), "{err}");
        // 重复 free 同报
        assert!(free_store_impl(h).is_err());
        // 未 create 的句柄（含保留位 0）同报
        assert!(query_store_impl(0, "SELECT * WHERE { ?s ?p ?o }", "json").is_err());
        assert!(query_store_impl(u32::MAX, "SELECT * WHERE { ?s ?p ?o }", "json").is_err());
        assert!(free_store_impl(0).is_err());
    }

    // 覆盖:批 BM——多 store 并存互扰锁：两份不同数据两个句柄，交替查询
    // 各回各答（句柄表隔离）+ 句柄 id 单调不回收（已释放 id 不复用——
    // 悬垂引用面：旧 id 的查询恒 fail-closed 而非错拿新 store）
    #[test]
    fn bm_multiple_stores_isolated() {
        let d1 = "@prefix : <http://ex.org/> .\n:alice :name \"one\" .\n";
        let d2 = "@prefix : <http://ex.org/> .\n:alice :name \"two\" .\n";
        let q = "SELECT ?v WHERE { ?s <http://ex.org/name> ?v }";
        let h1 = create_store_impl(d1, "turtle").unwrap();
        let h2 = create_store_impl(d2, "turtle").unwrap();
        assert_ne!(h1, h2);
        for _ in 0..2 {
            assert_eq!(query_store_impl(h1, q, "tsv").unwrap(), "?v\n\"one\"\n");
            assert_eq!(query_store_impl(h2, q, "tsv").unwrap(), "?v\n\"two\"\n");
        }
        // 释放 h1 后 h2 不受扰；已释放 id 不被新 create 复用
        free_store_impl(h1).unwrap();
        assert_eq!(query_store_impl(h2, q, "tsv").unwrap(), "?v\n\"two\"\n");
        let h3 = create_store_impl(d1, "turtle").unwrap();
        assert!(h3 > h2, "句柄 id 单调不复用");
        assert_eq!(query_store_impl(h3, q, "tsv").unwrap(), "?v\n\"one\"\n");
        free_store_impl(h2).unwrap();
        free_store_impl(h3).unwrap();
    }

    // 覆盖:批 BM——装载错误路径：坏数据 / 非法格式 / 格式与内容不符均
    // Err 且**不入表**（半装载零残留——计数不变）；错误文案与单发面同源
    #[test]
    fn bm_create_store_load_error_not_registered() {
        let before = store_count_impl();
        assert!(create_store_impl("this is not turtle", "turtle").is_err());
        assert!(create_store_impl(":a :b :c .", "bogus").is_err());
        assert!(create_store_impl(":a :b :c .", "nquads").is_err());
        assert_eq!(store_count_impl(), before, "装载失败不得残留句柄");
        // 显式格式入口同面（nquads 语料按 turtle 缺省口径应失败）
        assert!(create_store_impl(
            "<http://ex.org/s> <http://ex.org/p> \"v\" <http://ex.org/g> .",
            "turtle"
        )
        .is_err());
    }

    // 覆盖:批 BM——store 上查询面 fail-closed 与单发面同构：坏查询 /
    // 非法出口格式 / 形态错配（复用装载不应放松校验）
    #[test]
    fn bm_store_query_fail_closed_same_as_single_shot() {
        let h = create_store_impl(
            "@prefix : <http://ex.org/> .\n:alice :name \"Alice\" .\n",
            "turtle",
        )
        .unwrap();
        assert!(query_store_impl(h, "SELECT ?x WHERE { broken", "json").is_err());
        assert!(query_store_impl(h, "SELECT * WHERE { ?s ?p ?o }", "yaml").is_err());
        assert!(query_store_impl(h, "SELECT * WHERE { ?s ?p ?o }", "turtle").is_err());
        assert!(query_store_impl(h, "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }", "json").is_err());
        // 校验失败不损句柄：后续好查询照常
        assert_eq!(
            query_store_impl(h, "SELECT * WHERE { ?s ?p ?o }", "tsv").unwrap(),
            "?s\t?p\t?o\n<http://ex.org/alice>\t<http://ex.org/name>\t\"Alice\"\n"
        );
        free_store_impl(h).unwrap();
    }
}
