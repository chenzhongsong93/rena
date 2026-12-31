//! 批 AO（ADR-AO2/AO3）rena-oag 库级行为锁。
//!
//! - ppr 库函数与 SPARQL 算子一致（算法单源——rena-sparql exec::ppr 两条
//!   路径对拍逐字相等：节点序 + 分数词法）；
//! - bulk EditSet 复用（单事务提交 + 幂等 + 非法 quad 拒绝零残留 + 上限）。

use rena_action::edit::MAX_EDIT_SET;
use rena_action::function::{FunctionCx, Params};
use rena_action::{ActionError, ActionFunction, EditSet};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

const EX: &str = "https://ex.dev/ns#";
const FN: &str = "https://rena.dev/fn#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn edge(a: &str, b: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{EX}{a}"))),
        nn(&format!("{EX}link")),
        Term::NamedNode(nn(&format!("{EX}{b}"))),
    )
}

fn ds_with(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in &quads {
        tx.insert(q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

fn default_count(ds: &MemoryDataset) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .count()
}

/// OAG-AO-1（ADR-AO2）：ppr 库函数与查询算子一致——personalized_pagerank
/// （默认图直调）与 `?node rena:ppr "..."` 算子输出逐字对拍（节点序 + 六位
/// 小数分数字面量——算法单源两路径零漂移锚）
#[test]
fn oag_ao1_ppr_library_matches_operator() {
    let ds = ds_with(vec![edge("a", "b"), edge("b", "c"), edge("a", "c")]);
    // 库级直调（damping 缺省 0.5）
    let lib = rena_oag::ppr::personalized_pagerank(
        &ds,
        &[&format!("{EX}a")],
        rena_oag::ppr::DEFAULT_DAMPING,
        None,
    )
    .expect("ppr");
    assert!(!lib.is_empty(), "库函数非空解");
    // 查询算子路径
    let q = format!(
        "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a\" }}"
    );
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let rows = match execute_query(&ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows,
        _ => panic!("期望 Select"),
    };
    assert_eq!(lib.len(), rows.len(), "两路径节点数一致");
    for (i, (term, score)) in lib.iter().enumerate() {
        let node = rows[i].get("node").expect("node 绑定");
        assert_eq!(node, term, "第 {i} 位节点一致（降序序一致）");
        let score_lex = match rows[i].get("rena_score") {
            Some(Term::Literal(l)) => l.lexical.clone(),
            other => panic!("rena_score 形态不符：{other:?}"),
        };
        assert_eq!(
            score_lex,
            format!("{score:.6}"),
            "第 {i} 位分数字面量逐字一致（算法单源）"
        );
    }
    // 种子不存在 → 空解（非 error——与算子零行语义同口径）
    let empty = rena_oag::ppr::personalized_pagerank(&ds, &["urn:nope"], 0.5, None).expect("ppr");
    assert!(empty.is_empty(), "不存在种子 → 空解");
    // 非法 damping → 空解 fail-closed（同 parse_ppr_arg 口径）
    let bad =
        rena_oag::ppr::personalized_pagerank(&ds, &[&format!("{EX}a")], 1.5, None).expect("ppr");
    assert!(bad.is_empty(), "damping ∉ (0,1) → 空解");
}

/// OAG-AO-2（ADR-AO3）：bulk_insert 单事务提交 + 幂等（集合语义——重提交
/// 计数不变内容不膨胀）
#[test]
fn oag_ao2_bulk_insert_commit_and_idempotent() {
    let ds = MemoryDataset::new(1);
    let quads = vec![edge("a", "b"), edge("b", "c"), edge("c", "d")];
    let n = rena_oag::bulk_insert::bulk_insert(&ds, quads.clone()).expect("bulk");
    assert_eq!(n, 3, "applied = 编辑集条数");
    assert_eq!(default_count(&ds), 3, "提交后默认图可见");
    // 幂等：重复提交 → applied 同计数（已存在 no-op 计入）+ 内容零膨胀
    let n2 = rena_oag::bulk_insert::bulk_insert(&ds, quads).expect("bulk 重提交");
    assert_eq!(n2, 3, "幂等重提交 applied 口径不变（集合语义）");
    assert_eq!(default_count(&ds), 3, "幂等：内容零膨胀");
    // 命名图目标：quads 带 g 直插命名图（fuseki 端点 ?graph= 覆盖的库级形态）
    let g = Some(nn(&format!("{EX}g")));
    let named: Vec<Quad> = (0..2)
        .map(|i| Quad {
            g: g.clone(),
            ..edge(&format!("n{i}"), "m")
        })
        .collect();
    let n3 = rena_oag::bulk_insert::bulk_insert(&ds, named).expect("bulk 命名图");
    assert_eq!(n3, 2);
    assert_eq!(default_count(&ds), 3, "命名图批不影响默认图计数");
    let g_count = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&nn(&format!("{EX}g")), None, None, None)
        .count();
    assert_eq!(g_count, 2, "命名图 2 条可见");
}

/// OAG-AO-2b（ADR-AO3）：bulk_insert EditSet 校验复用——非法 quad（literal
/// 主语）拒绝 + 零残留；上限（MAX_EDIT_SET）超限 413 语义
#[test]
fn oag_ao2b_bulk_insert_editset_validation() {
    let ds = MemoryDataset::new(1);
    // 非法 quad：literal 主语（rena-action EditSet::validate 单源拒绝）
    let illegal = vec![Quad {
        g: None,
        s: Term::Literal(Literal {
            lexical: "nope".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
        p: nn(&format!("{EX}p")),
        o: Term::NamedNode(nn(&format!("{EX}o"))),
    }];
    match rena_oag::bulk_insert::bulk_insert(&ds, illegal) {
        Err(ActionError::IllegalEdit(msg)) => {
            assert!(msg.contains("字面量"), "非法编辑消息：{msg}");
        }
        other => panic!("期望 IllegalEdit，实得 {other:?}"),
    }
    assert_eq!(default_count(&ds), 0, "非法批零残留");
    // 混批：合法 + 非法 → 整批拒绝（先全量收集校验后应用——staged 语义）
    let mixed = vec![edge("a", "b"), illegal_quads()[0].clone()];
    assert!(matches!(
        rena_oag::bulk_insert::bulk_insert(&ds, mixed),
        Err(ActionError::IllegalEdit(_))
    ));
    assert_eq!(default_count(&ds), 0, "混批整批拒绝零残留（含合法条目）");
    // 上限：MAX_EDIT_SET + 1 条 → EditSetTooLarge（413 语义）
    let mut huge: Vec<Quad> = Vec::with_capacity(MAX_EDIT_SET + 1);
    for i in 0..=MAX_EDIT_SET {
        huge.push(edge(&format!("s{i}"), "o"));
    }
    match rena_oag::bulk_insert::bulk_insert(&ds, huge) {
        Err(ActionError::EditSetTooLarge { size, cap }) => {
            assert_eq!(size, MAX_EDIT_SET + 1);
            assert_eq!(cap, MAX_EDIT_SET);
        }
        other => panic!("期望 EditSetTooLarge，实得 {other:?}"),
    }
    assert_eq!(default_count(&ds), 0, "超限批零残留");
}

fn illegal_quads() -> Vec<Quad> {
    vec![Quad {
        g: None,
        s: Term::Literal(Literal {
            lexical: "bad".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
        p: nn(&format!("{EX}p")),
        o: Term::NamedNode(nn(&format!("{EX}o"))),
    }]
}

/// OAG-AO-3（ADR-AO2 附带）：ActionFunction 经 mount.registry 注入面可达
/// （rena-oag 依赖 rena-action 的行为层衔接冒烟——函数路径 EditSet 产出与
/// bulk_insert 同一 EditSet 校验器）
#[test]
fn oag_ao3_action_function_editset_bridge() {
    struct SetFlag;
    impl ActionFunction for SetFlag {
        fn iri(&self) -> &str {
            "https://ex.dev/fn/setFlag"
        }
        fn version(&self) -> u64 {
            1
        }
        fn generate(&self, params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
            let mut es = EditSet::new();
            let Some(Term::NamedNode(node)) = params.get("node") else {
                return Err(ActionError::IllegalEdit("node 参数缺失/非 IRI".into()));
            };
            let v = params.get("value").cloned().unwrap_or_else(|| {
                Term::Literal(Literal {
                    lexical: "1".into(),
                    datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
                    lang: None,
                    dir: None,
                })
            });
            es.push(
                rena_action::QuadEdit::Insert(Quad::triple(
                    Term::NamedNode(node.clone()),
                    nn(&format!("{EX}flag")),
                    v,
                )),
                rena_action::EditProvenance {
                    source: rena_action::EditSource::Function(self.iri().to_string()),
                    params: vec!["node".into()],
                },
            );
            Ok(es)
        }
    }
    // 函数 EditSet 经 bulk_insert 同款校验语义（validate）后提交——两消费面
    // 共享 EditSet 纪律的行为锚
    let ds = MemoryDataset::new(1);
    let mut params = Params::new();
    params.insert("node", Term::NamedNode(nn(&format!("{EX}x"))));
    let f = SetFlag;
    let cx = FunctionCx {
        graph: &ds.default_graph().expect("default_graph"),
        tenant: 1,
        submitted_by: None,
    };
    let es = f.generate(&params, &cx).expect("generate");
    es.validate().expect("函数 EditSet 合法");
    let quads: Vec<Quad> = es
        .edits
        .iter()
        .filter_map(|e| match e {
            rena_action::QuadEdit::Insert(q) => Some(q.clone()),
            _ => None,
        })
        .collect();
    let n = rena_oag::bulk_insert::bulk_insert(&ds, quads).expect("提交");
    assert_eq!(n, 1);
    assert_eq!(default_count(&ds), 1, "函数产出经 bulk 提交可见");
}
