//! 批 AO（ADR-AO2：rena:ppr 属性函数，PPR 原语——深查 03 §10.2 v2 骨架件 2）
//! 行为锁。
//!
//! 形态：`?node rena:ppr "seed1,seed2,...|damping"`（宾语字面量参数自含，
//! 批 AD/AH knn 参数形态同族）——查询期物化无向化邻接 + 幂迭代
//! （damping 缺省 0.5/tol 1e-4/itermax 100/dangling 均匀回补），输出
//! ?node + ?rena_score（归一分**降序**——与 knn 距离升序相反）。SPQ-203 起。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const FN: &str = "https://rena.dev/fn#";
const EX: &str = "https://ex.dev/ns#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

/// 无向边（s ↔ o 邻接）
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

/// 跑 ppr 查询 → (节点本地名, score 词法) 序列（降序面）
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

// 覆盖：测试设计批 AO 段 SPQ-203（基本形态：星形图 seed=a——降序 + 归一 +
// 同分首见序 + 多种子）
#[test]
fn spq203_ppr_basic_star_multiseed() {
    // 星形：a 为 hub（a-b/a-c/a-d），e 孤立不连
    let ds = ds_with(vec![edge("a", "b"), edge("a", "c"), edge("a", "d")]);
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a\" }}"
        ),
    );
    // 降序：a 最高；b/c/d 同分（结构对称）按首见序；e 不出现（score=0 过滤）
    assert_eq!(
        rows.len(),
        4,
        "非零分节点 = a+b+c+d（e 零分过滤）：{rows:?}"
    );
    assert_eq!(rows[0].0, format!("{EX}a"), "种子自身分数最高（降序首位）");
    let scores: Vec<f64> = rows
        .iter()
        .map(|(_, s)| s.parse::<f64>().unwrap())
        .collect();
    let sum: f64 = scores.iter().sum();
    assert!(
        (sum - 1.0).abs() < 1e-3,
        "归一化 Σ=1（实测 {sum}）：{scores:?}"
    );
    // b/c/d 同分（对称结构不动点同值）
    assert!(
        (scores[1] - scores[2]).abs() < 1e-9 && (scores[2] - scores[3]).abs() < 1e-9,
        "对称节点同分：{scores:?}"
    );
    assert!(scores[1] < scores[0], "hub 种子分 > 叶子分（降序）");
    // damping 段缺省 = 0.5 与显式 |0.5 逐字一致
    let rows2 = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5\" }}"
        ),
    );
    assert_eq!(rows, rows2, "damping 缺省 = 0.5（HippoRAG 基线）");
    // 多种子：a+b 种子（b 升为种子，a 权重减半）——仍全 4 节点非零分
    let rows3 = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a,{EX}b\" }}"
        ),
    );
    assert_eq!(rows3.len(), 4, "多种子：全部连通节点非零分");
    let sum3: f64 = rows3.iter().map(|(_, s)| s.parse::<f64>().unwrap()).sum();
    assert!((sum3 - 1.0).abs() < 1e-3, "多种子归一化 Σ=1（实测 {sum3}）");
}

// 覆盖：测试设计批 AO 段 SPQ-204（对拍手写小图迭代——2 节点 (2/3,1/3) +
// 3 节点链 (7/12,1/3,1/12) 不动点闭式解，tolerance 断言〔L1 收敛阈 1e-4〕）
#[test]
fn spq204_ppr_handcomputed_fixed_points() {
    // 2 节点 a↔b，seed=a，d=0.5：不动点 a=0.5+0.5b；b=0.5a ⇒ a=2/3, b=1/3
    let ds2 = ds_with(vec![edge("a", "b")]);
    let rows = run(
        &ds2,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5\" }}"
        ),
    );
    assert_eq!(rows.len(), 2);
    let got: Vec<(String, f64)> = rows
        .iter()
        .map(|(n, s)| (n.clone(), s.parse::<f64>().unwrap()))
        .collect();
    assert_eq!(got[0].0, format!("{EX}a"));
    assert!((got[0].1 - 2.0 / 3.0).abs() < 1e-3, "a ≈ 2/3：{:?}", got);
    assert_eq!(got[1].0, format!("{EX}b"));
    assert!((got[1].1 - 1.0 / 3.0).abs() < 1e-3, "b ≈ 1/3：{:?}", got);
    // 3 节点链 a-b-c，seed=a，d=0.5：
    // a=0.5+y/4；y=0.5(a+c)；c=y/4 ⇒ y=1/3, a=7/12, c=1/12
    let ds3 = ds_with(vec![edge("a", "b"), edge("b", "c")]);
    let rows3 = run(
        &ds3,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5\" }}"
        ),
    );
    assert_eq!(rows3.len(), 3, "链上全部节点非零分（无向化双侧传播）");
    let got3: Vec<(String, f64)> = rows3
        .iter()
        .map(|(n, s)| (n.clone(), s.parse::<f64>().unwrap()))
        .collect();
    assert_eq!(got3[0].0, format!("{EX}a"), "降序首位 = 种子");
    assert_eq!(got3[1].0, format!("{EX}b"), "中继节点次位");
    assert_eq!(got3[2].0, format!("{EX}c"), "远端末位");
    assert!(
        (got3[0].1 - 7.0 / 12.0).abs() < 1e-3,
        "a ≈ 7/12：{:?}",
        got3
    );
    assert!((got3[1].1 - 1.0 / 3.0).abs() < 1e-3, "b ≈ 1/3：{:?}", got3);
    assert!(
        (got3[2].1 - 1.0 / 12.0).abs() < 1e-3,
        "c ≈ 1/12：{:?}",
        got3
    );
    // 自环剔除：剔边不剔节点——a/b 各只有自环 → 双 dangling 孤立节点集；
    // 种子 a 经均匀回补保持最高分（不动点 a=0.5+0.25=0.75、b=0.25——
    // LAGraph 均匀 dangling 回补钉版：0.5·reset + 0.5·(1/n)·dangling_total）
    let ds_self = ds_with(vec![edge("a", "a"), edge("b", "b")]);
    let rows_self = run(
        &ds_self,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a\" }}"
        ),
    );
    assert_eq!(
        rows_self.len(),
        2,
        "自环-only 节点仍在节点集：{rows_self:?}"
    );
    assert_eq!(rows_self[0].0, format!("{EX}a"), "种子首位");
    let sa: f64 = rows_self[0].1.parse().unwrap();
    let sb: f64 = rows_self[1].1.parse().unwrap();
    assert!((sa - 0.75).abs() < 1e-3, "dangling 种子 a ≈ 0.75：{sa}");
    assert!(
        (sb - 0.25).abs() < 1e-3,
        "孤立非种子 b ≈ 0.25（均匀回补）：{sb}"
    );
}

// 覆盖：测试设计批 AO 段 SPQ-205（形态错误 fail-closed 零行：坏 damping/
// 不存在种子/常量主语/typed 字面量宾语/命名字面量；GRAPH 命名图路由正例）
#[test]
fn spq205_ppr_fail_closed_and_named_graph() {
    let ds = ds_with(vec![edge("a", "b"), edge("b", "c")]);
    let q = |obj: &str| {
        format!("PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr {obj} }}")
    };
    // 坏 damping：0 / 1 / 1.5 / 词法坏 → 零行（∉ (0,1) 拒）
    for bad in ["\"urn:a|0\"", "\"urn:a|1\"", "\"urn:a|1.5\"", "\"urn:a|x\""] {
        assert!(run(&ds, &q(bad)).is_empty(), "坏 damping {bad} → 零行");
    }
    // 种子不存在 → 零行（防御性跳过后无有效种子——空解非 error）
    assert!(
        run(&ds, &q(&format!("\"{EX}nope\""))).is_empty(),
        "不存在种子 → 零行"
    );
    // 常量主语（非变量）→ 零行（属性函数形态不符——同批 AD knn 口径）
    assert!(
        run(
            &ds,
            &format!(
                "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ <{EX}a> rena:ppr \"{EX}a\" }}"
            )
        )
        .is_empty(),
        "常量主语 → 零行"
    );
    // 空种子串 → 零行
    assert!(run(&ds, &q("\"|0.5\"")).is_empty(), "空种子段 → 零行");
    // GRAPH 命名图路由：边入命名图 → 命名图上下文 PPR 命中，默认图零行
    let ds_g = MemoryDataset::new(1);
    {
        let mut tx = ds_g.begin_write().unwrap();
        let g = Some(nn(&format!("{EX}g")));
        for e in [edge("a", "b"), edge("b", "c")] {
            tx.insert(&Quad { g: g.clone(), ..e }).unwrap();
        }
        tx.commit().unwrap();
    }
    let rows_g = run(
        &ds_g,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ GRAPH <{EX}g> {{ ?node rena:ppr \"{EX}a|0.5\" }} }}"
        ),
    );
    assert_eq!(rows_g.len(), 3, "命名图上下文 CSR 物化命中（3 节点）");
    let rows_d = run(
        &ds_g,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5\" }}"
        ),
    );
    assert!(rows_d.is_empty(), "默认图无边 → 零行（图路由隔离）");
}
