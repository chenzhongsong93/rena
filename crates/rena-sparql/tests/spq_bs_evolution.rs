//! 批 BS（P2 #16 自演化 v1 收口，ADR-BS7/BS9）行为锁。
//!
//! 数据面：RDF 1.2 annotation 形态 `:s :p :o {| oag:confidence ... |}`（TriG
//! 装载产物 = ground triple + reifier 声明 + 注解 quad 三件）；查询面：
//! - `?obj rena:bestCandidate "S|P"` 属性函数（多候选不覆盖语义的置信度
//!   查询——最高分单行 + ?rena_score）；
//! - 时态区间 FILTER（oag:validFrom/validUntil 半开区间判定，dateTime 值序
//!   = 批 Q2 to_epoch_micros 口径）；
//! - 冲突检测查询模板（同 (s,p) 多候选检出——P2 #16 冲突检测的 SPARQL 面）。
//!
//! 编号段：SPQ-250 起。

use rena_rdf::term::Term;
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://example/";
const FN: &str = "https://rena.dev/fn#";

/// TriG 装载（RDF 1.2 annotation 形态经真实 parser 产物入库——锁的就是
/// 装载布局，非手拼 quad）
fn ds_with(data: &str) -> MemoryDataset {
    use rena_rdf::parser::RdfParser as _;
    let quads: Vec<_> = rena_rdf::parser::trig::TriGStarParser
        .parse(data.as_bytes())
        .collect::<Result<_, _>>()
        .expect("parse");
    let ds = MemoryDataset::new(0);
    let mut tx = ds.begin_write().expect("tx");
    for q in &quads {
        tx.insert(q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

/// 执行 SELECT，返回 (obj, rena_score) 词法对
fn run(ds: &MemoryDataset, q: &str) -> Vec<(String, String)> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                let obj = b
                    .get("obj")
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
                        Term::Literal(l) => l.lexical.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                let score = b
                    .get("rena_score")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                (obj, score)
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    }
}

/// 执行 SELECT，返回首变量值集合（时态/冲突检测模板用）
fn run_col(ds: &MemoryDataset, q: &str, var: &str) -> Vec<String> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                b.get(var)
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
                        Term::Literal(l) => l.lexical.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default()
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    }
}

// 覆盖：测试设计批 BS 段 SPQ-250（最高置信度候选单行输出 + 同对象多
// reifier 取最大 confidence）
#[test]
fn spq250_best_candidate_top_confidence() {
    let ds = ds_with(&format!(
        "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
:alice :age 25 {{| oag:confidence 0.7 |}} .
:alice :age 30 {{| oag:confidence 0.9 |}} .
:alice :age 28 {{| oag:confidence 0.5 |}} .
# 同对象 (alice, age, 30) 第二次断言（多 reifier）——低分不拉低既有 0.9
:alice :age 30 {{| oag:confidence 0.4 |}} .
"
    ));
    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT ?obj ?rena_score WHERE {{ ?obj rena:bestCandidate \"{EX}alice|{EX}age\" }}"
        ),
    );
    assert_eq!(rows.len(), 1, "bestCandidate 恒单行：{rows:?}");
    assert_eq!(rows[0].0, "30");
    assert_eq!(
        rows[0].1, "0.900000",
        "最高 confidence（多 reifier 取最大）"
    );
}

// 覆盖：测试设计批 BS 段 SPQ-251（无注解候选零行 fail-closed + 平分并列
// 取对象 Term 序首——确定性）
#[test]
fn spq251_zero_rows_and_deterministic_tie() {
    // ① 无任何置信度注解（普通三元组）——fail-closed 零行，不静默回退
    let ds_plain = ds_with(&format!(
        "PREFIX : <{EX}>
:alice :age 25 .
:alice :age 30 .
"
    ));
    let rows = run(
        &ds_plain,
        &format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT ?obj ?rena_score WHERE {{ ?obj rena:bestCandidate \"{EX}alice|{EX}age\" }}"
        ),
    );
    assert!(
        rows.is_empty(),
        "无注解候选 = 零行（fail-closed）：{rows:?}"
    );

    // ② 平分并列（0.5 = 0.5）→ 对象 IRI 词法序首（:blue < :red）
    let ds_tie = ds_with(&format!(
        "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
:car :color :red {{| oag:confidence 0.5 |}} .
:car :color :blue {{| oag:confidence 0.5 |}} .
"
    ));
    let rows = run(
        &ds_tie,
        &format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT ?obj ?rena_score WHERE {{ ?obj rena:bestCandidate \"{EX}car|{EX}color\" }}"
        ),
    );
    assert_eq!(rows.len(), 1, "平分仍单行：{rows:?}");
    assert_eq!(rows[0].0, format!("{EX}blue"), "并列取 Term 序首");
    assert_eq!(rows[0].1, "0.500000");

    // ③ 形态不符（主语非变量/宾语非字面量/参数坏词法）→ 计划期零行
    for bad in [
        format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT * WHERE {{ :fixed rena:bestCandidate \"{EX}alice|{EX}age\" }}"
        ),
        format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT * WHERE {{ ?obj rena:bestCandidate \"{EX}alice\" }}"
        ),
        format!(
            "PREFIX : <{EX}>
PREFIX rena: <{FN}>
SELECT * WHERE {{ ?obj rena:bestCandidate \"{EX}alice|{EX}age|extra\" }}"
        ),
    ] {
        let ast = parse_query(&bad).expect("parse");
        let alg = algebra::translate(&ast).expect("translate");
        match execute_query(&ds_tie, &alg).expect("exec") {
            QueryResult::Select(rows) => {
                assert!(rows.is_empty(), "形态不符 fail-closed 零行：{rows:?}")
            }
            _ => panic!("期望 Select 结果"),
        }
    }
}

// 覆盖：测试设计批 BS 段 SPQ-252（时态区间 FILTER——validFrom/validUntil
// 半开区间 [from, until) 的当前有效值判定，dateTime 值序批 Q2 口径）
#[test]
fn spq252_temporal_range_filter() {
    let ds = ds_with(&format!(
        "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
:bob :title \"King\" {{| oag:validFrom \"2020-01-01T00:00:00\"^^xsd:dateTime ;
                      oag:validUntil \"2024-01-01T00:00:00\"^^xsd:dateTime |}} .
:bob :title \"Emperor\" {{| oag:validFrom \"2024-01-01T00:00:00\"^^xsd:dateTime ;
                        oag:validUntil \"2030-01-01T00:00:00\"^^xsd:dateTime |}} .
"
    ));
    let q = |t: &str| {
        format!(
            "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
SELECT ?o WHERE {{
  ?r rdf:reifies <<( :bob :title ?o )>> ;
     oag:validFrom ?f ; oag:validUntil ?u .
  FILTER(?f <= \"{t}\"^^xsd:dateTime && \"{t}\"^^xsd:dateTime < ?u)
}}"
        )
    };
    let at = run_col(&ds, &q("2022-06-01T00:00:00"), "o");
    assert_eq!(at, vec!["King".to_string()], "2022 → King 生效");
    let at = run_col(&ds, &q("2025-06-01T00:00:00"), "o");
    assert_eq!(at, vec!["Emperor".to_string()], "2025 → Emperor 生效");
    // 半开区间端点：2024-01-01 = King 的 until（不含端，不成立）且 Emperor
    // 的 from（含端，成立）→ 恰 Emperor
    let at = run_col(&ds, &q("2024-01-01T00:00:00"), "o");
    assert_eq!(at, vec!["Emperor".to_string()], "端点半开 [from, until)");
    // 两区间之外（2031）→ 零值
    let at = run_col(&ds, &q("2031-01-01T00:00:00"), "o");
    assert!(at.is_empty(), "区间外零值：{at:?}");
}

// 覆盖：测试设计批 BS 段 SPQ-253（冲突检测查询模板——同 (s,p) 多候选
// 检出，P2 #16 冲突检测的 SPARQL 面；模板入用户文档 api-reference）
#[test]
fn spq253_conflict_detection_template() {
    let ds = ds_with(&format!(
        "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
:alice :age 25 {{| oag:confidence 0.7 |}} .
:alice :age 30 {{| oag:confidence 0.9 |}} .
:bob :title \"King\" {{| oag:confidence 1.0 |}} .
"
    ));
    let rows = run_col(
        &ds,
        &format!(
            "PREFIX : <{EX}>
PREFIX oag: <https://rena.dev/oag#>
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
SELECT ?s WHERE {{
  ?r rdf:reifies <<( ?s ?p ?o )>> ; oag:confidence ?c .
}} GROUP BY ?s ?p HAVING(COUNT(?o) > 1)"
        ),
        "s",
    );
    assert_eq!(
        rows,
        vec![format!("{EX}alice")],
        "仅多候选 (s,p) 检出——bob 单候选不报"
    );
}
