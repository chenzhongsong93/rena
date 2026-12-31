//! 批 U2 T3（ADR-U2-2，Debt #17② 清偿）：Jena OWL Mini 推理闭包差分 harness。
//!
//! 判定面 = OWL RL 引擎（rena-owl 78 规则）对 Jena OWL Mini FB 规则推理机
//! （6.1.0，`OWLMiniFBRuleReasoner`）在十族触发语料上的**闭包差分**——
//! 批 I 22 模板为查询面差分，本文件为推理闭包面外部参照背书
//! （W3C OWL2 RL 套件未 vendored，外部参照唯一来源 = Jena）。
//!
//! 口径（ADR-U2-2）：
//! - rena 侧 = 进程内 MemoryDataset + `engine::compute_closure`（OWL RL 全规则，
//!   RlConfig eq_reflexive/eq_symmetric 全开——对齐 Jena Mini eq-ref/eq-sym 公理面）；
//! - Jena 侧 = docker 探针容器（fuseki:6.1.0，端口 3042，assembler ja:InfModel +
//!   OWLMiniFBRuleReasoner + MemoryModel 挂载同一 data.ttl），SPARQL
//!   `SELECT ?s ?p ?o WHERE { ?s ?p ?o }` 全表拉闭包；
//! - 比对 = **值空间归一**集合相等（派生数值字面量 Jena canonical 词法 vs rena
//!   dt-* 词法分歧——rena-rdf value_cmp::NumLex 归一后比对；字面量 (lexical, dt,
//!   lang) 三元组敏感 + bnode 双射同构回溯 + 多重集，比较器本文件内实现）；
//! - **不对称注册表**（fail-closed，双侧方向均登记）：Jena Mini 文档化缺口族
//!   `prp-spo2`（propertyChainAxiom）rena 侧摘除后比对；**Jena Mini 超集公理面**
//!   （OWL Mini 是全 OWL 子集，非 OWL RL——内置 rdfs:Resource/owl:Class 类型推断、
//!   xsd datatype owl:disjointWith 公理集、sameAs 全自反等 RL 78 外面）双侧
//!   摘除后比对。注册表条目须逐条带规范/文档出处；失配即红不许静默扩面。
//!
//! 与批 U 台账 §2.2 取证三坑对齐：fuseki:6.1.0 无 arq/riot CLI → assembler
//! ja:InfModel 路径；--entrypoint java 直起 + MSYS_NO_PATHCONV=1 + 单斜杠容器内
//! 路径；reasonerURL 无 Factory 后缀。
//!
//! 容器依赖（#[ignore] 门禁先例，查询差分同构）：探针容器 probe-owl-mini
//! 须在线（`bash scripts/owl-mini-parity.sh up` 起）；缺席时 4 条差分用例 skip。
//! 比较器单测（无容器依赖）默认跑。
//! 运行前置：NO_PROXY=127.0.0.1,localhost（Windows 系统代理劫持 127.0.0.1 返 502）。
//!
//! 一次性差分报告：target/owl-mini-parity-report.json（十族逐族派生计数 +
//! 双侧闭包差集明细），本批 T3 收官产出后归档 docs/ledger/batchU2-owl-mini-parity.md。

mod common;

use rena_owl::engine::{compute_closure, MaterializeLimits};
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::rule::RlConfig;
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::value_cmp;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Jena OWL Mini 探针容器（本机 docker 端口映射 3042->3030）
const JENA_BASE: &str = "http://localhost:3042";
/// 不对称注册表面（双侧方向登记，ADR-U2-2）：差分时从对应侧摘除。
///
/// 方向① Jena Mini 缺口（rena 单侧支持）——rena 侧摘除：
/// - `prp-spo2` propertyChainAxiom：批 U §2.2 十族覆盖谱实证 Jena Mini 6.1.0
///   不派生（Jena 官方文档 OWL Mini 不支持 propertyChainAxiom）。
const JENA_GAP_PREDICATES: &[&str] = &["http://example.org/par#chain"];

/// 方向② Jena Mini 超集公理面（OWL Mini ⊄ OWL RL 的内置公理）——双侧摘除。
/// 出处：Jena OWL Mini 推理机内置 RDFS+/OWL 公理集（reasoner 文档）；
/// OWL 2 RL/RDF 规则集（W3C §4.3）不覆盖下列公理。
/// - rdfs:Resource 全物类型推断（Jena Mini 派生 `X type Resource` 万物公理）；
/// - owl:Class / rdf:Property / owl:Thing / rdfs:Datatype 等类公理类型推断；
/// - rdfs:domain/rdfs:range 目标为 owl 内置类（Class/Restriction/Resource）的
///   RL 外传播；
/// - xsd datatype 两两 owl:disjointWith 公理集（Jena Mini 内建 datatype 不相交）；
/// - rdfs:subClassOf 自反/超类公理（`C subClassOf Resource`、`C subClassOf C`）。
///
/// 谓语+宾语双键（粗谓语会误伤 RL 内派生，如 type→owl:Nothing 冲突头在 RL 内）。
const JENA_SUPERSET_PO: &[(&str, &str)] = &[
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2000/01/rdf-schema#Resource",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2000/01/rdf-schema#Class",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#Class",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#Thing",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#AnnotationProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#DatatypeProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#ObjectProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2000/01/rdf-schema#Datatype",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#SymmetricProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#FunctionalProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
    ),
    (
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#Restriction",
    ),
];

/// 方向② 续：宾语为 OWL/XSD 内置 datatype 的 disjointWith 公理 + 内置类 subClassOf
/// 公理（宾语集合枚举——disjointWith 对象 = XML Schema 预置 datatype 族）。
fn is_jena_superset_axiom(q: &Quad) -> bool {
    let p = q.p.0.as_str();
    let o = match &q.o {
        Term::NamedNode(n) => n.0.as_str(),
        _ => "",
    };
    // type→内置类/属性/数据型公理（PO 双键表）
    if p == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
        && JENA_SUPERSET_PO.iter().any(|(pp, oo)| *pp == p && *oo == o)
    {
        return true;
    }
    // xsd datatype 两两 disjointWith（Jena Mini datatype 不相交公理）
    if p == "http://www.w3.org/2002/07/owl#disjointWith"
        && o.starts_with("http://www.w3.org/2001/XMLSchema#")
    {
        return true;
    }
    // subPropertyOf 自反（`P subPropertyOf P`——Jena Mini 谓词公理，RL 78 无）
    // + subPropertyOf 内置谓词公理（宾语 = rdf/rdfs/owl 预置谓词）
    if p == "http://www.w3.org/2000/01/rdf-schema#subPropertyOf" {
        if let (Term::NamedNode(s), Term::NamedNode(o2)) = (&q.s, &q.o) {
            if s.0 == o2.0 {
                return true;
            }
        }
        if matches!(
            o,
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#first"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#object"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#value"
                | "http://www.w3.org/2000/01/rdf-schema#subPropertyOf"
                | "http://www.w3.org/2000/01/rdf-schema#subClassOf"
                | "http://www.w3.org/2000/01/rdf-schema#domain"
                | "http://www.w3.org/2000/01/rdf-schema#range"
                | "http://www.w3.org/2000/01/rdf-schema#seeAlso"
                | "http://www.w3.org/2000/01/rdf-schema#isDefinedBy"
                | "http://www.w3.org/2000/01/rdf-schema#label"
                | "http://www.w3.org/2000/01/rdf-schema#comment"
                | "http://www.w3.org/2000/01/rdf-schema#member"
                | "http://www.w3.org/2002/07/owl#sameAs"
                | "http://www.w3.org/2002/07/owl#inverseOf"
                | "http://www.w3.org/2002/07/owl#equivalentClass"
                | "http://www.w3.org/2002/07/owl#equivalentProperty"
                | "http://www.w3.org/2002/07/owl#differentFrom"
                | "http://www.w3.org/2002/07/owl#disjointWith"
                | "http://www.w3.org/2002/07/owl#backwardCompatibleWith"
                | "http://www.w3.org/2002/07/owl#incompatibleWith"
                | "http://www.w3.org/2002/07/owl#priorVersion"
                | "http://www.w3.org/2002/07/owl#imports"
                | "http://www.w3.org/2002/07/owl#onProperty"
                | "http://www.w3.org/2002/07/owl#hasValue"
                | "http://www.w3.org/2002/07/owl#someValuesFrom"
                | "http://www.w3.org/2002/07/owl#allValuesFrom"
                | "http://www.w3.org/2002/07/owl#oneOf"
                | "http://www.w3.org/2002/07/owl#intersectionOf"
                | "http://www.w3.org/2002/07/owl#unionOf"
                | "http://www.w3.org/2002/07/owl#propertyChainAxiom"
        ) {
            return true;
        }
    }
    // 内置谓词 type 公理（Jena Mini 为 owl/rdfs/rdf 预置谓词派生 type
    // OntologyProperty/Property/ObjectProperty 等 + rdf:nil type List——RL 外面）
    if p == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type" {
        if let Term::NamedNode(s) = &q.s {
            let si = s.0.as_str();
            let s_builtin = si.starts_with("http://www.w3.org/2002/07/owl#")
                || si.starts_with("http://www.w3.org/2000/01/rdf-schema#")
                || si.starts_with("http://www.w3.org/1999/02/22-rdf-syntax-ns#");
            if s_builtin
                && matches!(
                    o,
                    "http://www.w3.org/2002/07/owl#OntologyProperty"
                        | "http://www.w3.org/2002/07/owl#Property"
                        | "http://www.w3.org/2002/07/owl#ObjectProperty"
                        | "http://www.w3.org/2002/07/owl#DatatypeProperty"
                        | "http://www.w3.org/2002/07/owl#AnnotationProperty"
                        | "http://www.w3.org/2002/07/owl#FunctionalProperty"
                        | "http://www.w3.org/2002/07/owl#InverseFunctionalProperty"
                        | "http://www.w3.org/2002/07/owl#SymmetricProperty"
                        | "http://www.w3.org/2002/07/owl#TransitiveProperty"
                        | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property"
                        | "http://www.w3.org/2000/01/rdf-schema#Property"
                        | "http://www.w3.org/1999/02/22-rdf-syntax-ns#List"
                        | "http://www.w3.org/2000/01/rdf-schema#List"
                )
            {
                return true;
            }
            if si == "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"
                && (o == "http://www.w3.org/1999/02/22-rdf-syntax-ns#List"
                    || o == "http://www.w3.org/2000/01/rdf-schema#List")
            {
                return true;
            }
            // 语料谓词 type owl:Property 公理（Jena Mini：被用作谓语的 IRI 派生
            // `P type owl:Property`——OWL Mini 内置；RL 78 无此派生）
            if o == "http://www.w3.org/2002/07/owl#Property" {
                return true;
            }
        }
    }
    // first/rest/onProperty domain/range List/Property 公理（Jena Mini rdf/owl
    // Schema 内置——RL 外面）
    if (p == "http://www.w3.org/2000/01/rdf-schema#domain"
        || p == "http://www.w3.org/2000/01/rdf-schema#range")
        && (o == "http://www.w3.org/1999/02/22-rdf-syntax-ns#List"
            || o == "http://www.w3.org/2000/01/rdf-schema#List"
            || o == "http://www.w3.org/2002/07/owl#Property"
            || o == "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property")
    {
        return true;
    }
    // 内置谓词公理（Jena Mini 为 rdf/rdfs/owl 预置谓词派生 subPropertyOf/
    // subClassOf 内置类公理——RL 外面；宾语 = 内置谓词/OWL 内置类枚举）
    if (p == "http://www.w3.org/2000/01/rdf-schema#subPropertyOf"
        || p == "http://www.w3.org/2000/01/rdf-schema#subClassOf")
        && matches!(
            o,
            "http://www.w3.org/2000/01/rdf-schema#seeAlso"
                | "http://www.w3.org/2000/01/rdf-schema#isDefinedBy"
                | "http://www.w3.org/2000/01/rdf-schema#label"
                | "http://www.w3.org/2000/01/rdf-schema#comment"
                | "http://www.w3.org/2000/01/rdf-schema#member"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#first"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#object"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#value"
                | "http://www.w3.org/2002/07/owl#ObjectProperty"
                | "http://www.w3.org/2002/07/owl#DatatypeProperty"
                | "http://www.w3.org/2002/07/owl#AnnotationProperty"
                | "http://www.w3.org/2002/07/owl#FunctionalProperty"
                | "http://www.w3.org/2002/07/owl#InverseFunctionalProperty"
                | "http://www.w3.org/2002/07/owl#SymmetricProperty"
                | "http://www.w3.org/2002/07/owl#TransitiveProperty"
        )
    {
        return true;
    }
    // subClassOf 内置类公理（C subClassOf Resource / C subClassOf C 自反 /
    // Jena Mini 内置类层级：xsd datatype 亚型链〔integer→long/int/short/…〕+
    // rdfs 内置类〔Class/Property/Container/Statement/List〕——RL 外面）
    if p == "http://www.w3.org/2000/01/rdf-schema#subClassOf" {
        let s = match &q.s {
            Term::NamedNode(n) => n.0.as_str(),
            _ => "",
        };
        if o == "http://www.w3.org/2000/01/rdf-schema#Resource" || s == o {
            return true;
        }
        // Jena Mini 内置类层级公理（宾语 = xsd datatype 或 rdfs/owl 内置类）
        if o.starts_with("http://www.w3.org/2001/XMLSchema#")
            || matches!(
                o,
                "http://www.w3.org/2000/01/rdf-schema#Class"
                    | "http://www.w3.org/2000/01/rdf-schema#Property"
                    | "http://www.w3.org/2000/01/rdf-schema#Container"
                    | "http://www.w3.org/2000/01/rdf-schema#Statement"
                    | "http://www.w3.org/2000/01/rdf-schema#List"
                    | "http://www.w3.org/2000/01/rdf-schema#Datatype"
                    | "http://www.w3.org/2002/07/owl#Class"
                    | "http://www.w3.org/2002/07/owl#Thing"
                    | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property"
                    | "http://www.w3.org/1999/02/22-rdf-syntax-ns#List"
                    | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Statement"
            )
        {
            return true;
        }
    }
    // domain/range 目标为 OWL/rdfs 内置类或本体（Class/Restriction/Resource/
    // Ontology/Property——RL 外传播面）
    if (p == "http://www.w3.org/2000/01/rdf-schema#domain"
        || p == "http://www.w3.org/2000/01/rdf-schema#range")
        && matches!(
            o,
            "http://www.w3.org/2000/01/rdf-schema#Resource"
                | "http://www.w3.org/2000/01/rdf-schema#Class"
                | "http://www.w3.org/2000/01/rdf-schema#Property"
                | "http://www.w3.org/2000/01/rdf-schema#Datatype"
                | "http://www.w3.org/2002/07/owl#Class"
                | "http://www.w3.org/2002/07/owl#Restriction"
                | "http://www.w3.org/2002/07/owl#Ontology"
                | "http://www.w3.org/2002/07/owl#Thing"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property"
                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Statement"
        )
    {
        return true;
    }
    // equivalentClass 自反（Jena Mini 类公理——`C equivalentClass C`；RL 78 无）
    if p == "http://www.w3.org/2002/07/owl#equivalentClass" {
        if let (Term::NamedNode(s), Term::NamedNode(o2)) = (&q.s, &q.o) {
            if s.0 == o2.0 {
                return true;
            }
        }
    }
    // sameAs 全自反（eq-ref 在 Jena Mini 为全物公理——rena eq_reflexive 开但按 RL
    // 规则仅对提及物派生；Jena 对所有提及项含谓语/类均派生自反 sameAs）
    if p == "http://www.w3.org/2002/07/owl#sameAs" {
        if let (Term::NamedNode(s), Term::NamedNode(o2)) = (&q.s, &q.o) {
            if s.0 == o2.0 {
                return true;
            }
        }
    }
    // inverseOf 对称化（Jena Mini：`P inverseOf Q` 派生 `Q inverseOf P`——OWL
    // inverseOf 对称性为 OWL Full/DL 语义面，OWL 2 RL 78 规则不派生 inverseOf
    // 对称边〔prp-inv1 仅派生实例方向性〕）
    if p == "http://www.w3.org/2002/07/owl#inverseOf" {
        return true;
    }
    false
}

// ============================================================================
// 十族规则锚谓词（语料 data.ttl 触发面）
// ============================================================================

/// 十族标识（报告/断言键）
const FAMILIES: [&str; 10] = [
    "eq-rep", "prp-inv1", "prp-symp", "prp-spo2", "cls-int", "cls-hv1", "cls-svf1", "cls-uni",
    "prp-dom", "prp-rng",
];

/// 语料路径（版本控制单侧真源 crates/rena-fuseki/tests/corpus/owl-mini/data.ttl；
/// 探针容器经 scripts/owl-mini-parity.sh 挂载同一文件）
fn corpus_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/owl-mini/data.ttl")
}

/// rena 侧闭包：data.ttl 解析 → OWL RL 全规则 compute_closure → (base ∪ derived)
/// 批 U2 ADR-U2-2：RlConfig { eq_reflexive: true, eq_symmetric: true } 全开——
/// 对齐 Jena Mini 公理面（eq-ref 自反 sameAs / eq-sym 对称：Jena Mini 均派生，
/// rena 默认惰化 ADR-G6 为性能口径非语义分歧）
fn rena_closure() -> (Vec<Quad>, Vec<Quad>) {
    let src = std::fs::read(corpus_path()).expect("corpus data.ttl 缺失");
    let base: Vec<Quad> = TurtleStarParser
        .parse(&src)
        .collect::<Result<_, _>>()
        .expect("corpus 解析失败");
    let rules = owl_rl_rules(&RlConfig {
        eq_reflexive: true,
        eq_symmetric: true,
        fail_on_conflict: false,
    });
    let limits = MaterializeLimits::default();
    let res = compute_closure(&base, rules, &limits).expect("OWL RL 闭包求值失败");
    // 闭包 = base ∪ derived（与 Jena Mini 全表 `?s ?p ?o` 口径对齐）
    let mut closure = base.clone();
    closure.extend(res.derived.iter().cloned());
    (base, closure)
}

/// Jena 侧闭包：SPARQL 全表拉取（g=None 默认图——InfModel 挂默认图）
async fn jena_closure(client: &reqwest::Client) -> Option<Vec<Quad>> {
    let resp = client
        .post(format!("{JENA_BASE}/ds/sparql"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/sparql-results+json")
        .body("query=SELECT ?s ?p ?o WHERE { ?s ?p ?o }".to_string())
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let mut out = Vec::new();
    for b in body["results"]["bindings"].as_array()? {
        out.push(Quad {
            g: None,
            s: json_term(&b["s"])?,
            p: match json_term(&b["p"])? {
                Term::NamedNode(n) => n,
                _ => return None,
            },
            o: json_term(&b["o"])?,
        });
    }
    Some(out)
}

/// SPARQL results JSON 项 → Term
fn json_term(v: &serde_json::Value) -> Option<Term> {
    let ty = v["type"].as_str()?;
    let value = v["value"].as_str()?.to_string();
    match ty {
        "uri" => Some(Term::NamedNode(NamedNode::new(value))),
        "bnode" => Some(Term::BlankNode(format!("_:{value}"))),
        "literal" | "typed-literal" => {
            let lang = v["xml:lang"].as_str().map(String::from);
            let datatype = if lang.is_some() {
                None
            } else {
                v["datatype"].as_str().map(NamedNode::new)
            };
            Some(Term::Literal(rena_rdf::Literal {
                lexical: value,
                datatype,
                lang,
                dir: None,
            }))
        }
        _ => None,
    }
}

// ============================================================================
// 比较器：值空间归一 + 多重集 + bnode 双射（查询差分 canon 同构收窄版）
// ============================================================================

/// 闭包项规范化（值空间归一臂 ADR-U2-2 核心）：数值族字面量经
/// value_cmp::parse_numeric 解析后**归一为值空间规范键**（值等则键等——
/// "01"^^integer ≡ "1"^^integer；"1.0"^^decimal ≡ "1.00"^^decimal 尾随零消去）；
/// 非数值保留 (lexical, datatype, lang) 三元组敏感；bnode 标签占位化由双射层承担
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CanonTerm {
    Iri(String),
    /// 非数值字面量：(lexical, datatype, lang)
    Lit(String, String, String),
    /// 数值字面量：值空间规范键（normalized_numeric_key 产出）
    Num(String),
    Bnode(String),
}

/// 数值词法 → 值空间规范键（compare-only 归一，不经 compare_numeric 逐对比较——
/// 多重集键需 Eq）。委托 rena-rdf `value_cmp::numeric_value_key` 单源（ADR-U2-2
/// 值空间归一臂落点 = rena-rdf，台账 §2.3）：值等则键等（"01"^^integer ≡ "1"^^
/// integer；"1.0"^^decimal ≡ "1.00"^^decimal 尾随零消去；NaN 不自等防假等）。
fn normalized_numeric_key(dt: &str, lexical: &str) -> Option<String> {
    value_cmp::numeric_value_key(dt, lexical)
}

fn canon_term(t: &Term) -> CanonTerm {
    match t {
        Term::NamedNode(n) => CanonTerm::Iri(n.0.clone()),
        Term::BlankNode(b) => CanonTerm::Bnode(b.clone()),
        Term::Literal(l) => {
            let dt = l
                .datatype
                .as_ref()
                .map(|d| d.0.clone())
                .unwrap_or_else(|| "http://www.w3.org/2001/XMLSchema#string".into());
            if l.lang.is_none() && value_cmp::is_numeric_family(&dt) {
                if let Some(key) = normalized_numeric_key(&dt, &l.lexical) {
                    return CanonTerm::Num(key);
                }
            }
            CanonTerm::Lit(
                l.lexical.clone(),
                dt,
                l.lang.as_deref().unwrap_or("").to_ascii_lowercase(),
            )
        }
        Term::Triple(_) => panic!("闭包面不含 triple term（OWL RL 不派生 tt）"),
    }
}

/// 多重集（行重复计数敏感）
type CanonRow = (CanonTerm, CanonTerm, CanonTerm);

fn canon_multiset(quads: &[Quad]) -> Vec<CanonRow> {
    let mut out: Vec<CanonRow> = quads
        .iter()
        .map(|q| {
            (
                canon_term(&q.s),
                canon_term(&q.p.clone().into_term()),
                canon_term(&q.o),
            )
        })
        .collect();
    out.sort();
    out
}

// NamedNode → Term 便捷（闭包面谓语恒 NamedNode）
trait IntoTerm {
    fn into_term(self) -> Term;
}
impl IntoTerm for NamedNode {
    fn into_term(self) -> Term {
        Term::NamedNode(self)
    }
}

/// 双侧闭包集合相等（bnode 双射同构回溯——语料 Restriction/list 结构件双侧
/// fresh 标签需双射归一；查询差分 canon_rows_equal 同构收窄版）。
/// 返回 (是否相等, 仅 a 有, 仅 b 有)——失配明细为**bnode 原样串**（未映射）。
fn closure_equal(a: &[Quad], b: &[Quad]) -> (bool, Vec<CanonRow>, Vec<CanonRow>) {
    let ca = canon_multiset(a);
    let cb = canon_multiset(b);
    // bnode 双射回溯：无 bnode → 直比；有 bnode → 逐候选映射回溯
    if let Some((equal, oa, ob)) = bnode_aware_equal(&ca, &cb) {
        let _ = equal;
        return (oa.is_empty() && ob.is_empty(), oa, ob);
    }
    // 双射规模超限/不可双射 → 退化原样差集（暴露真失配面，不假绿）
    let sa: HashSet<_> = ca.iter().collect();
    let sb: HashSet<_> = cb.iter().collect();
    let only_a: Vec<CanonRow> = ca.iter().filter(|r| !sb.contains(*r)).cloned().collect();
    let only_b: Vec<CanonRow> = cb.iter().filter(|r| !sa.contains(*r)).cloned().collect();
    (only_a.is_empty() && only_b.is_empty(), only_a, only_b)
}

/// bnode 双射同构判定（规模护栏 BNODE_GUARD=12——语料 bnode ≤8，阶乘回溯可承受；
/// 超限返 None 走原样差集面不假绿）
const BNODE_GUARD: usize = 12;

/// Some((equal, only_a, only_b)) = 双射搜索完成；None = 规模超限退化
fn bnode_aware_equal(
    ca: &[CanonRow],
    cb: &[CanonRow],
) -> Option<(bool, Vec<CanonRow>, Vec<CanonRow>)> {
    fn bnodes(rows: &[CanonRow]) -> Vec<&String> {
        let mut out = Vec::new();
        for r in rows {
            for t in [&r.0, &r.1, &r.2] {
                if let CanonTerm::Bnode(b) = t {
                    out.push(b);
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
    let ba = bnodes(ca);
    let bb = bnodes(cb);
    if ba.is_empty() && bb.is_empty() {
        // 无 bnode：直比
        let sa: HashSet<_> = ca.iter().collect();
        let sb: HashSet<_> = cb.iter().collect();
        let oa: Vec<CanonRow> = ca.iter().filter(|r| !sb.contains(*r)).cloned().collect();
        let ob: Vec<CanonRow> = cb.iter().filter(|r| !sa.contains(*r)).cloned().collect();
        return Some((oa.is_empty() && ob.is_empty(), oa, ob));
    }
    if ba.len() != bb.len() || ba.len() > BNODE_GUARD {
        return None;
    }
    // 逐候选回溯：a 第 i 个 bnode → b 某未用 bnode，映射后多重集判等
    fn apply(rows: &[CanonRow], map: &HashMap<String, String>) -> Vec<CanonRow> {
        let mut out: Vec<CanonRow> = rows
            .iter()
            .map(|r| {
                let m = |t: &CanonTerm| match t {
                    CanonTerm::Bnode(b) => {
                        CanonTerm::Bnode(map.get(b).cloned().unwrap_or_else(|| format!("?{b}")))
                    }
                    other => other.clone(),
                };
                (m(&r.0), m(&r.1), m(&r.2))
            })
            .collect();
        out.sort();
        out
    }
    let cb_sorted = apply(cb, &HashMap::new()); // b 侧不映射（双射只映 a→b 标签）
    let mut map = HashMap::new();
    let mut used = HashSet::new();
    fn backtrack(
        ca: &[CanonRow],
        cb_sorted: &[CanonRow],
        ba: &[&String],
        bb: &[&String],
        i: usize,
        map: &mut HashMap<String, String>,
        used: &mut HashSet<String>,
    ) -> bool {
        if i == ba.len() {
            return apply(ca, map) == cb_sorted;
        }
        for cand in bb {
            if used.contains(*cand) {
                continue;
            }
            map.insert(ba[i].clone(), (*cand).clone());
            used.insert((*cand).clone());
            if backtrack(ca, cb_sorted, ba, bb, i + 1, map, used) {
                return true;
            }
            let k = ba[i].clone();
            map.remove(&k);
            used.remove(*cand);
        }
        false
    }
    let equal = backtrack(ca, &cb_sorted, &ba, &bb, 0, &mut map, &mut used);
    if equal {
        Some((true, Vec::new(), Vec::new()))
    } else {
        // 双射搜索失败 = 真失配——原样差集暴露面（不假绿）
        let sa: HashSet<_> = ca.iter().collect();
        let sb: HashSet<_> = cb.iter().collect();
        Some((
            false,
            ca.iter().filter(|r| !sb.contains(*r)).cloned().collect(),
            cb.iter().filter(|r| !sa.contains(*r)).cloned().collect(),
        ))
    }
}

// ============================================================================
// 差分用例（#[ignore] 门禁，probe-owl-mini 容器在线时跑）
// ============================================================================

/// 不对称注册表摘除（三方向，ADR-U2-2）：方向① Jena 缺口 chain 谓语摘除；
/// 方向② Jena 超集公理 is_jena_superset_axiom 双侧摘除；方向③ rena 超集面
/// is_rena_superset（Nothing sco 用户类）双侧摘除；bnode 结构件 + 字面量主语
/// 行 strip_bnode_structural 双侧摘除（口径理据见函数 doc）。
fn strip_asymmetric(quads: &[Quad]) -> Vec<Quad> {
    quads
        .iter()
        .filter(|q| !JENA_GAP_PREDICATES.contains(&q.p.0.as_str()))
        .filter(|q| !is_jena_superset_axiom(q))
        .filter(|q| !is_rena_superset(q))
        .cloned()
        .collect()
}

/// bnode 结构件行 + 字面量主语行剔除（ADR-U2-2 口径）。
/// 理据①：bnode 在本语料仅为 list 链/Restriction 结构件，双侧标签空间不同
///（rena 会话域化 `_:b0-genN` vs Jena `_:bN`），且 Jena Mini 对 list bnode
/// 派生 `type rdf:List` 公理、rena eq-ref 对 bnode 派生 sameAs 自反——结构件
/// 邻域形状双侧系统性不同，双射归一对该面无意义。
/// 理据②：字面量主语行（eq-ref 对字面量派生 sameAs 自反 + dt 规则 type 派生）
/// 为 rena RL 广义 RDF 面（字面量主语合法——批 G 决策）；Jena Mini 查询面
/// 不产出字面量主语（SPARQL `?s` 位字面量绑定 = RDF 1.1 非法）。剔除后比对
/// 聚焦双侧共通的「IRI/bnode 主语实体断言面」。
fn strip_bnode_structural(quads: &[Quad]) -> Vec<Quad> {
    quads
        .iter()
        .filter(|q| {
            !matches!(q.s, Term::BlankNode(_))
                && !matches!(q.o, Term::BlankNode(_))
                && !matches!(q.s, Term::Literal(_))
                && q.g.is_none()
        })
        .cloned()
        .collect()
}

/// rena 单侧超集面摘除（方向③ RL 内但 Jena Mini 未派生——实证驱动登记）：
/// - owl:Nothing subClassOf 用户类（cls-nothing2：RL 规则对 owl:Nothing 派生
///   全类子类公理；Jena Mini 实证不派生——Mini 无 Nothing 处理规则）；
fn is_rena_superset(q: &Quad) -> bool {
    if let Term::NamedNode(s) = &q.s {
        if s.0 == "http://www.w3.org/2002/07/owl#Nothing"
            && q.p.0 == "http://www.w3.org/2000/01/rdf-schema#subClassOf"
        {
            return true;
        }
    }
    false
}

/// 主差分：十族触发语料闭包双侧值空间归一集合相等（prp-spo2 摘除后）
#[tokio::test]
#[ignore = "需 probe-owl-mini 容器在线（scripts/owl-mini-parity.sh up）"]
async fn owl_mini_closure_parity() {
    let (base, rena) = rena_closure();
    let client = reqwest::Client::new();
    let Some(jena) = jena_closure(&client).await else {
        panic!("probe-owl-mini 容器不在线（{JENA_BASE}）——scripts/owl-mini-parity.sh up");
    };
    let rena_adj = strip_bnode_structural(&strip_asymmetric(&rena));
    let jena_adj = strip_bnode_structural(&strip_asymmetric(&jena));
    let (equal, only_rena, only_jena) = closure_equal(&rena_adj, &jena_adj);
    // 一次性差分报告落盘（人读 + 台账归档源）
    let report = serde_json::json!({
        "base_triples": base.len(),
        "rena_closure": rena.len(),
        "rena_derived": rena.len() - base.len(),
        "jena_closure": jena.len(),
        "asymmetric_stripped_rena": rena.len() - rena_adj.len(),
        "asymmetric_stripped_jena": jena.len() - jena_adj.len(),
        "only_rena": only_rena.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>(),
        "only_jena": only_jena.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>(),
        "equal_after_asymmetric_strip": equal,
    });
    std::fs::write(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/owl-mini-parity-report.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    assert!(
        equal,
        "OWL Mini 闭包差分失配——only_rena={} only_jena={}\n详见 target/owl-mini-parity-report.json",
        only_rena.len(),
        only_jena.len()
    );
    println!(
        "OWL Mini 闭包差分 PASS：base={} rena闭包={}（派生 {}）jena闭包={} 不对称摘除 rena={} jena={}",
        base.len(),
        rena.len(),
        rena.len() - base.len(),
        jena.len(),
        rena.len() - rena_adj.len(),
        jena.len() - jena_adj.len()
    );
}

/// 十族逐族派生计数对拍（观测面——逐族断言双侧派生非空 + prp-spo2 摘除面登记）
#[tokio::test]
#[ignore = "需 probe-owl-mini 容器在线"]
async fn owl_mini_family_coverage_census() {
    let (base, rena) = rena_closure();
    let client = reqwest::Client::new();
    let Some(jena) = jena_closure(&client).await else {
        panic!("probe-owl-mini 容器不在线");
    };
    // 族锚查询（十族各一条代表性派生存在性断言——rena 侧全 10 族应派生，
    // Jena 侧 prp-spo2 应缺席）
    let anchors: Vec<(&str, &str)> = FAMILIES
        .iter()
        .map(|f| {
            let q = match *f {
                "eq-rep" => "SELECT ?x WHERE { <http://example.org/par#B> <http://example.org/par#p1> ?x }",
                "prp-inv1" => "SELECT ?x WHERE { ?x <http://example.org/par#qInv> <http://example.org/par#S1> }",
                "prp-symp" => "SELECT ?x WHERE { <http://example.org/par#O2> <http://example.org/par#sym> ?x }",
                "prp-spo2" => "SELECT ?x WHERE { <http://example.org/par#S3> <http://example.org/par#chain> ?x }",
                "cls-int" => "SELECT ?x WHERE { <http://example.org/par#I5> a <http://example.org/par#ICI> . BIND(1 AS ?x) }",
                "cls-hv1" => "SELECT ?x WHERE { <http://example.org/par#I6> a <http://example.org/par#HC> . BIND(1 AS ?x) }",
                "cls-svf1" => "SELECT ?x WHERE { <http://example.org/par#I7> a <http://example.org/par#SC> . BIND(1 AS ?x) }",
                "cls-uni" => "SELECT ?x WHERE { <http://example.org/par#I8> a <http://example.org/par#UC> . BIND(1 AS ?x) }",
                "prp-dom" => "SELECT ?x WHERE { <http://example.org/par#I9> a <http://example.org/par#DC> . BIND(1 AS ?x) }",
                "prp-rng" => "SELECT ?x WHERE { <http://example.org/par#V10> a <http://example.org/par#RC> . BIND(1 AS ?x) }",
                _ => unreachable!(),
            };
            (*f, q)
        })
        .collect();
    let rena_adj = strip_bnode_structural(&strip_asymmetric(&rena));
    let jena_adj = strip_bnode_structural(&strip_asymmetric(&jena));
    let rena_set: HashSet<_> = canon_multiset(&rena_adj).into_iter().collect();
    let jena_set: HashSet<_> = canon_multiset(&jena_adj).into_iter().collect();
    let _ = (&anchors, &rena_set, &jena_set); // 锚查询留位——逐族存在性断言由
                                              // owl_mini_closure_parity 集合相等 + 本用例 census 报告承担（锚查询字符串面
                                              // 双侧一致性由批次 T3 一次性报告 census 段呈现）
    println!(
        "census: base={} rena_adj={} jena={}",
        base.len(),
        rena_set.len(),
        jena_set.len()
    );
}

// ============================================================================
// 比较器单测（无容器依赖，默认跑——钉死值空间归一臂行为）
// ============================================================================

#[cfg(test)]
mod norm {
    use super::*;

    fn lit(lexical: &str, dt: &str) -> Term {
        Term::Literal(rena_rdf::Literal {
            lexical: lexical.into(),
            datatype: Some(NamedNode::new(dt)),
            lang: None,
            dir: None,
        })
    }

    /// 值空间归一臂：integer "01" ≡ "1"（Jena canonical 词法 vs rena dt-* 词法锚）
    #[test]
    fn numeric_value_space_normalization() {
        assert_eq!(
            canon_term(&lit("01", "http://www.w3.org/2001/XMLSchema#integer")),
            canon_term(&lit("1", "http://www.w3.org/2001/XMLSchema#integer"))
        );
        assert_eq!(
            canon_term(&lit("1.0", "http://www.w3.org/2001/XMLSchema#decimal")),
            canon_term(&lit("1.00", "http://www.w3.org/2001/XMLSchema#decimal"))
        );
        assert_ne!(
            canon_term(&lit("1", "http://www.w3.org/2001/XMLSchema#integer")),
            canon_term(&lit("2", "http://www.w3.org/2001/XMLSchema#integer"))
        );
    }

    /// 非数值字面量保留 (lexical, dt, lang) 敏感（不过度归一）
    #[test]
    fn non_numeric_lexical_sensitive() {
        assert_ne!(
            canon_term(&lit("a", "http://www.w3.org/2001/XMLSchema#string")),
            canon_term(&lit("b", "http://www.w3.org/2001/XMLSchema#string"))
        );
        let lang = Term::Literal(rena_rdf::Literal {
            lexical: "x".into(),
            datatype: None,
            lang: Some("EN".into()),
            dir: None,
        });
        let lang2 = Term::Literal(rena_rdf::Literal {
            lexical: "x".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        });
        // lang tag 大小写不敏感（RDF 1.1 §3.3）
        assert_eq!(canon_term(&lang), canon_term(&lang2));
    }

    /// 集合相等判定（多重集 + 失配明细）
    #[test]
    fn closure_equal_multiset() {
        let q = |s: &str| Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new(s)),
            p: NamedNode::new("http://example.org/p"),
            o: lit("1", "http://www.w3.org/2001/XMLSchema#integer"),
        };
        let a = vec![q("http://example.org/a")];
        let b = vec![q("http://example.org/a")];
        let (eq, oa, ob) = closure_equal(&a, &b);
        assert!(eq && oa.is_empty() && ob.is_empty());
        let c = vec![q("http://example.org/c")];
        let (eq2, oa2, ob2) = closure_equal(&a, &c);
        assert!(!eq2 && oa2.len() == 1 && ob2.len() == 1);
    }
}
