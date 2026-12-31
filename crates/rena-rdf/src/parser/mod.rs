//! RdfParser trait + 格式实现（流式逐条产出）

// 批 AM（ADR-AM3）：star 族/行族四格式 + 词法基座恒编入（核心面，无 gate）。
pub mod lexer;
pub mod line;
pub mod nquads;
pub mod nquads_star;
pub mod nt_fast;
pub mod ntriples;
pub mod ntriples_star;
pub mod trig;
pub mod turtle;
pub mod turtle_star;

// 批 AM（ADR-AM3）：jsonld/rdfxml/rdfa 三格式解析器 feature gate 化——
// default 全开（既有消费方零感知）；缺席档经 rena-rdf features 关闭
// （rena-wasm slim 档消费路径，报错面归消费方 fail-closed）。
#[cfg(feature = "format-jsonld")]
pub mod jsonld;
#[cfg(feature = "format-rdfa")]
pub mod rdfa;
#[cfg(feature = "format-rdfxml")]
pub mod rdfxml;
#[cfg(feature = "format-jsonld")]
pub mod yaml_ld;
#[cfg(feature = "format-jsonld")]
mod yaml_ld_flow;

// 批 CE（ADR-CE1，P3 #10）：扩展格式导入四件——HDT（Binary RDF 装载）/
// OBO 1.4 flat（→OBO-in-OWL 子集）/GraphML/GEXF（→RDF，边属性走 RDF-star
// 注解）。default 全开；hdt/obo 零外部依赖，graphml/gexf 与 format-rdfxml
// 共享 quick-xml 依赖。
#[cfg(feature = "format-gexf")]
pub mod gexf;
#[cfg(feature = "format-graphml")]
pub mod graphml;
#[cfg(feature = "format-hdt")]
pub mod hdt;
#[cfg(feature = "format-obo")]
pub mod obo;

use crate::error::RdfError;
use crate::term::Quad;

/// 批 T ADR-T5（Debt #65 清偿）：进程级 bnode 会话序号——每次解析会话
///（parse/parse_with_base 调用）取唯一值，产出 bnode 标签携会话前缀
/// `_:b{session}-{local}`（装载即重标签，Jena/RDF4J 同型）——两次独立解析
/// 的文档标签空间永不相交，SHACL-SPARQL prebound/EXISTS 代入通路的
/// 跨文档同标签碰撞面（数据图 `_:gen1` 被 shapes 侧代入命中）关闭。
pub(crate) fn next_bnode_session() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 分配一个文档级 BlankNode 会话 ID（Issue `#195` 供并行的文件分块解析共享同一文档域，严禁二次加前缀）。
pub fn new_bnode_session() -> u64 {
    next_bnode_session()
}

/// 批 T ADR-T6（Debt #68）：VERSION 指令值语义 fail-closed。
/// 白名单两值；RDF 1.2 Basic = 无 triple term 子集（profile 强制面）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VersionProfile {
    /// `"1.2"` 全集
    Full,
    /// `"1.2-basic"`：拒 tripleTerm/reifiedTriple/annotation 构造
    Basic,
}

/// VERSION 指令值校验（fail-closed）：白名单外一律 None（调用方产 Parse 错误）。
/// 版本串含转义序列时按未解码词法比对——永不命中白名单（安全方向）。
pub(crate) fn check_version_value(v: &str) -> Option<VersionProfile> {
    match v {
        "1.2" => Some(VersionProfile::Full),
        "1.2-basic" => Some(VersionProfile::Basic),
        _ => None,
    }
}

/// bnode 标签会话域化（label 含 `_:` 前缀——词法层产出形态；剥前缀接会话域。
/// 标签词法字符集 [A-Za-z0-9_-] + 会话段连字符 = Debt #41 词法安全面保持）
pub fn scope_bnode_label(session: u64, label: &str) -> String {
    format!("_:b{}-{}", session, label.trim_start_matches("_:"))
}

/// 将原始 BlankNode 标签按会话域化写入可复用缓冲，避免每节点堆分配（Issue `#214`）。
pub fn write_scoped_bnode_label(out: &mut String, session: u64, raw: &str) {
    use std::fmt::Write as _;
    out.clear();
    let stripped = raw.trim_start_matches("_:");
    let _ = write!(out, "_:b{session}-{stripped}");
}

/// 将 `quick-xml 0.42+` 拆出的 `Event::GeneralRef`（字符引用或 XML 预定义实体）解析为文本。
#[cfg(any(
    feature = "format-rdfxml",
    feature = "format-graphml",
    feature = "format-gexf"
))]
pub(crate) fn resolve_xml_general_ref(
    r: &quick_xml::events::BytesRef<'_>,
) -> Result<String, String> {
    if let Some(ch) = r
        .resolve_char_ref()
        .map_err(|e| format!("invalid XML char ref: {e}"))?
    {
        return Ok(ch.to_string());
    }
    let name = r.as_ref();
    quick_xml::escape::resolve_xml_entity(name)
        .map(str::to_string)
        .ok_or_else(|| format!("unknown XML entity reference: &{name};"))
}

/// RDF 序列化格式枚举（批 H GSP Content-Type 分派消费；批 CE 扩四件扩展导入格式）
///
/// 批 CE 注记：Hdt/Obo/GraphMl/Gexf 四臂**无条件在枚举内**（与批 AM 三格式同
/// 口径——feature 缺席时枚举臂仍在，解析器模块缺席，报错面归消费方
/// fail-closed）；四件均为纯导入（无序列化出口，supports_graphs=false）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RdfFormat {
    NTriples,
    NQuads,
    Turtle,
    TriG,
    JsonLd,
    /// YAML-LD 1.2 Core JSON 子集（1:1 无损转 JSON-LD 1.1 AST）
    YamlLd,
    /// TOON 格式（1:1 无损转 JSON-LD 1.1 AST）
    Toon,
    RdfXml,
    RdfA,
    /// HDT v1 Binary RDF（批 CE）
    Hdt,
    /// OBO 1.4 flat（批 CE；无注册 MIME——`text/obo` 自定义 + 扩展名主通道）
    Obo,
    /// GraphML（批 CE）
    GraphMl,
    /// GEXF 1.2（批 CE）
    Gexf,
}

impl RdfFormat {
    /// Content-Type → 格式（批 H GSP 分派消费；忽略 `;` 后参数）
    pub fn from_content_type(ct: &str) -> Option<Self> {
        match ct.split(';').next()?.trim() {
            "application/n-triples" => Some(Self::NTriples),
            "application/n-quads" => Some(Self::NQuads),
            "text/turtle" => Some(Self::Turtle),
            "application/trig" => Some(Self::TriG),
            "application/ld+json" => Some(Self::JsonLd),
            "application/yaml-ld+yaml" | "application/x-yaml" => Some(Self::YamlLd),
            "application/toon" => Some(Self::Toon),
            "application/rdf+xml" => Some(Self::RdfXml),
            "text/html" | "application/xhtml+xml" => Some(Self::RdfA),
            // 批 CE 四件
            "application/hdt" => Some(Self::Hdt),
            "text/obo" => Some(Self::Obo),
            "application/graphml+xml" => Some(Self::GraphMl),
            "application/gexf+xml" => Some(Self::Gexf),
            _ => None,
        }
    }

    /// 文件扩展名 → 格式
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "nt" => Some(Self::NTriples),
            "nq" => Some(Self::NQuads),
            "ttl" => Some(Self::Turtle),
            "trig" => Some(Self::TriG),
            "jsonld" | "json" => Some(Self::JsonLd),
            "yamlld" | "yaml-ld" => Some(Self::YamlLd),
            "toon" => Some(Self::Toon),
            "rdf" | "xml" => Some(Self::RdfXml),
            "html" | "xhtml" => Some(Self::RdfA),
            // 批 CE 四件
            "hdt" => Some(Self::Hdt),
            "obo" => Some(Self::Obo),
            "graphml" => Some(Self::GraphMl),
            "gexf" => Some(Self::Gexf),
            _ => None,
        }
    }
}

pub trait RdfParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a>;
    /// 注入文档基址的解析（批 J T5 基址子项，M-4）：数据文档内相对/空 IRI 以
    /// `base` 为基址解析（`<>` → 文档自身位置）。默认实现不注入 base，保持既有
    /// 行为（无 base 时相对 IRI 原样保留）——仅 w3c 套件 runner 的数据装载按需覆写。
    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        _base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse(reader)
    }
    fn format(&self) -> RdfFormat;
    /// 该实现是否为 quad 格式（N-Quads/TriG/JSON-LD 可带图名）
    fn supports_graphs(&self) -> bool {
        false
    }
}
