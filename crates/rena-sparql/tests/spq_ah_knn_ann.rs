//! 批 AH（向量·其二：HNSW 近似 kNN 属性函数，ADR-AH1~AH3）行为锁。
//!
//! 形态：`?node rena:knn_ann "v1,v2,...|k|ef"`（ef 段缺省 = 200）——
//! rena:embedding 存量向量惰性建 HnswIndex（rena-storage hnsw 模块）近似
//! top-k 欧氏距离，输出 ?node + ?rena_score（约定变量，同批 AD）。批 AD
//! 精确路径（rena:knn）行为零变化为硬前提（SPQ-191~195 原文件不动）。
//! SPQ-196 起。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::hnsw::SplitMix64;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const NS: &str = "https://rena.dev/ns#";
const FN: &str = "https://rena.dev/fn#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn emb(node: &str, vec: &str) -> Quad {
    // (node, rena:embedding, "f1,f2,...") —— simple literal 向量承载
    Quad::triple(
        Term::NamedNode(nn(&format!("{NS}{node}"))),
        nn(&format!("{NS}embedding")),
        Term::Literal(rena_rdf::term::Literal {
            lexical: vec.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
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

fn run(ds: &MemoryDataset, q: &str) -> Vec<(String, String)> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                let node = b
                    .get("node")
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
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
                (node, score)
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    }
}

/// 固定种子随机向量集 → embedding 四元组（`{:?}` f64 往返词法）+ 查询向量
fn gen_embeddings(n: usize, dim: usize, seed: u64) -> (Vec<Quad>, Vec<Vec<f64>>) {
    let mut rng = SplitMix64::new(seed);
    let mut quads = Vec::new();
    let mut vecs = Vec::new();
    for i in 0..n {
        let v: Vec<f64> = (0..dim)
            .map(|_| rng.next_u64() as f64 / u64::MAX as f64 * 2.0 - 1.0)
            .collect();
        let lex = v
            .iter()
            .map(|f| format!("{f:?}"))
            .collect::<Vec<_>>()
            .join(",");
        quads.push(emb(&format!("n{i}"), &lex));
        vecs.push(v);
    }
    (quads, vecs)
}

// 覆盖：测试设计批 AH 段 SPQ-196（近似 top-k + 距离升序 + score 输出 +
// ef 缺省两段形态 + 维度不齐跳过）
#[test]
fn spq196_knn_ann_topk_ordering() {
    let ds = ds_with(vec![
        emb("a", "0.0,0.0"),        // dist 0.0（最近）
        emb("b", "3.0,4.0"),        // dist 5.0
        emb("c", "1.0,0.0"),        // dist 1.0
        emb("d", "10.0,10.0"),      // dist ~14.14
        emb("dim3", "1.0,1.0,1.0"), // 维度不齐 → 建库跳过
    ]);
    let expect = vec![
        (format!("{NS}a"), "0.000000".to_string()),
        (format!("{NS}c"), "1.000000".to_string()),
    ];
    // 三段形态（显式 ef）
    assert_eq!(
        run(
            &ds,
            &format!(
                "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn_ann \"0,0|2|50\" }}"
            )
        ),
        expect,
        "显式 ef：top-2 升序 a(0.0) → c(1.0)；dim3 建库跳过"
    );
    // 两段形态（ef 缺省 = 200）——同结果
    assert_eq!(
        run(
            &ds,
            &format!(
                "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn_ann \"0,0|2\" }}"
            )
        ),
        expect,
        "ef 缺省两段形态同结果"
    );
}

// 覆盖：测试设计批 AH 段 SPQ-197（与精确 rena:knn 对照：top-1 节点与
// score 词法逐字一致——近似路径正确性锚）
#[test]
fn spq197_knn_ann_parity_with_exact_top1() {
    let (quads, vecs) = gen_embeddings(60, 4, 0x0197);
    let ds = ds_with(quads);
    let q_vec: Vec<String> = vecs[0].iter().map(|f| format!("{f:?}")).collect();
    let q_lex = q_vec.join(",");
    let exact = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn \"{q_lex}|1\" }}"
        ),
    );
    let ann = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn_ann \"{q_lex}|1|200\" }}"
        ),
    );
    assert_eq!(exact.len(), 1);
    assert_eq!(
        ann, exact,
        "近似 top-1 与精确路径逐字一致（节点 + score 六位小数词法）"
    );
    // 查询向量 = 数据点 n0 ⇒ top-1 即自身、距离 0
    assert_eq!(ann[0].0, format!("{NS}n0"));
    assert_eq!(ann[0].1, "0.000000");
}

// 覆盖：测试设计批 AH 段 SPQ-198（参数形态错误 → 空结果 fail-closed 不 panic）
#[test]
fn spq198_knn_ann_bad_arg_shapes() {
    let ds = ds_with(vec![emb("a", "1.0")]);
    let q = |arg: &str| {
        run(
            &ds,
            &format!(
                "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn_ann \"{arg}\" }}"
            ),
        )
    };
    assert!(q("no-pipe").is_empty(), "缺 | 分隔");
    assert!(q("1.0|0").is_empty(), "k=0 非法");
    assert!(q("abc|1").is_empty(), "向量词法非法");
    assert!(q("1.0|1|0").is_empty(), "ef=0 非法");
    assert!(q("1.0|1|x").is_empty(), "ef 词法非法");
    assert!(q("1.0|1|50|extra").is_empty(), "超三段拒绝");
    assert!(q("|3").is_empty(), "空向量");
    // 变量宾语（BIND 形态）= 其二范围 → 空结果（同批 AD 口径）
    let ast = parse_query(&format!(
        "PREFIX rena: <{FN}> SELECT ?node WHERE {{ ?node rena:knn_ann ?arg }}"
    ))
    .expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(&ds, &alg).expect("exec") {
        QueryResult::Select(rows) => assert!(rows.is_empty(), "Var 宾语 fail-closed"),
        _ => panic!("期望 Select 结果"),
    }
}

// 覆盖：测试设计批 AH 段 SPQ-199（与常规模式 join：ann 结果作为后续 BGP
// 输入 + 反例空；ann 在 join 右支逐左行重入 = 查询级缓存路径）
#[test]
fn spq199_knn_ann_join_with_bgp() {
    let ds = ds_with(vec![
        emb("a", "0.0"),
        emb("b", "5.0"),
        emb("c", "6.0"),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}a"))),
            nn(&format!("{NS}kind")),
            Term::NamedNode(nn(&format!("{NS}hero"))),
        ),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}b"))),
            nn(&format!("{NS}kind")),
            Term::NamedNode(nn(&format!("{NS}villain"))),
        ),
    ]);
    // ann 左支：top-1 = a；join kind=hero → 命中；kind=villain → 空
    let q_left = |kind: &str| {
        run(
            &ds,
            &format!(
                "PREFIX rena: <{NS}> PREFIX fn: <{FN}> SELECT ?node WHERE {{ ?node fn:knn_ann \"0.0|1|50\" . ?node rena:kind rena:{kind} }}"
            ),
        )
    };
    assert_eq!(q_left("hero").len(), 1, "ann(a) join kind=hero 命中");
    assert_eq!(q_left("hero")[0].0, format!("{NS}a"));
    assert!(q_left("villain").is_empty(), "a 非 villain——join 语义正确");
    // ann 右支：BGP(kind) 3 行驱动右支逐行重入（缓存共享）→ top-2 = {a,b}
    // join ?node → 2 行（a:hero + b:villain）
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{NS}> PREFIX fn: <{FN}> SELECT ?node ?k WHERE {{ ?node rena:kind ?k . ?node fn:knn_ann \"0.0|2|50\" }}"
        ),
    );
    let mut nodes: Vec<&String> = rows.iter().map(|(n, _)| n).collect();
    nodes.sort();
    assert_eq!(
        nodes.len(),
        2,
        "右支重入缓存路径：top-2 join kind 命中 2 行"
    );
    assert_eq!(nodes[0], &format!("{NS}a"));
    assert_eq!(nodes[1], &format!("{NS}b"));
}
