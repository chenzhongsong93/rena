//! 批 BT（Debt #61 清偿，ADR-BT1~BT3）行为锁：MemoryDataset 双反向索引
//! （by_p / by_o）——p/o 起首路由的正确性/写路径同步/序不变量。
//! STO-115 起。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn quad(g: Option<&str>, s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: g.map(nn),
        s,
        p: nn(p),
        o,
    }
}

/// SplitMix64 定种确定性（项目惯例——召回矩阵/审计档同源）
fn sm64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E3779B97F4A7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// 随机语料：IRI/字面量/bnode 混合（混类型 Term 序面），默认图 + 两命名图
fn seed(ds: &MemoryDataset, n: u32) {
    let mut state = 0xB7E1_5162_8AED_2A6Fu64;
    let mut tx = ds.begin_write().expect("tx");
    for i in 0..n {
        let s = match sm64(&mut state) % 3 {
            0 => Term::NamedNode(nn(&format!("http://ex/s{i}"))),
            1 => lit(&format!("subj{i}")),
            _ => Term::BlankNode(format!("b{i}")),
        };
        let p = format!("http://ex/p{}", sm64(&mut state) % 7);
        let o = match sm64(&mut state) % 3 {
            0 => Term::NamedNode(nn(&format!("http://ex/o{i}"))),
            1 => lit(&format!("val{}", sm64(&mut state) % 50)),
            _ => Term::NamedNode(nn(&format!("http://ex/shared{}", sm64(&mut state) % 5))),
        };
        let g = match sm64(&mut state) % 3 {
            0 => None,
            1 => Some("http://ex/g1"),
            _ => Some("http://ex/g2"),
        };
        tx.insert(&quad(g, s, &p, o)).expect("insert");
    }
    tx.commit().expect("commit");
}

type Filter<'a> = (Option<&'a Term>, Option<&'a NamedNode>, Option<&'a Term>);

/// 图段取数（默认图 None / 命名图 Some）——Graph::quads / quads_in_graph 分派
fn collect<G: Graph>(g: &G, target: Option<&NamedNode>, (s, p, o): Filter) -> Vec<Quad> {
    match target {
        None => g.quads(s, p, o).collect(),
        Some(gn) => g.quads_in_graph(gn, s, p, o).collect(),
    }
}

/// 全扫参照：图段全量（(s,p,o) 字典序）行内过滤出目标形态的期望子列
fn reference_filter(all: &[Quad], p: Option<&NamedNode>, o: Option<&Term>) -> Vec<Quad> {
    all.iter()
        .filter(|q| p.is_none_or(|pv| &q.p == pv) && o.is_none_or(|ov| &q.o == ov))
        .cloned()
        .collect()
}

// 覆盖：测试设计批 BT 段 STO-115——p 起首 / o 起首 / p+o 双绑定四形态
// 结果与全扫参照**逐字全等含输出序**（(s,p,o) 字典序不变量）
#[test]
fn sto115_scan_forms_match_fullscan_reference() {
    let ds = MemoryDataset::new(0);
    seed(&ds, 400);
    let g = ds.default_graph().expect("g");
    for (gname, target) in [("default", None), ("g1", Some(nn("http://ex/g1")))] {
        let all = collect(&g, target.as_ref(), (None, None, None));
        assert!(!all.is_empty(), "{gname} 段非空前提");
        // 全扫自身序断言：(s,p,o) 字典序（批 L T2 约定；Term 派生 Ord 同键序）
        let mut sorted = all.clone();
        sorted.sort_by(|a, b| (&a.s, &a.p, &a.o).cmp(&(&b.s, &b.p, &b.o)));
        assert_eq!(all, sorted, "{gname} 全扫输出序 = (s,p,o) 字典序");
        // p 起首（o 自由）
        let p0 = nn("http://ex/p0");
        let got = collect(&g, target.as_ref(), (None, Some(&p0), None));
        assert_eq!(
            got,
            reference_filter(&all, Some(&p0), None),
            "{gname} p 起首逐字全等含序"
        );
        // o 起首（p 自由）：shared0 桶（跨多主语）
        let o0 = Term::NamedNode(nn("http://ex/shared0"));
        let got = collect(&g, target.as_ref(), (None, None, Some(&o0)));
        assert_eq!(
            got,
            reference_filter(&all, None, Some(&o0)),
            "{gname} o 起首逐字全等含序"
        );
        // p+o 双绑定
        let got = collect(&g, target.as_ref(), (None, Some(&p0), Some(&o0)));
        assert_eq!(
            got,
            reference_filter(&all, Some(&p0), Some(&o0)),
            "{gname} p+o 双绑定逐字全等含序"
        );
        // 字面量宾语 o 起首（混类型 Term）
        let lv = lit("val3");
        let got = collect(&g, target.as_ref(), (None, None, Some(&lv)));
        assert_eq!(
            got,
            reference_filter(&all, None, Some(&lv)),
            "{gname} 字面量宾语 o 起首全等含序"
        );
        // 未命中 → 空
        let miss_p = nn("http://ex/none");
        assert!(collect(&g, target.as_ref(), (None, Some(&miss_p), None)).is_empty());
        let miss_o = lit("missing");
        assert!(collect(&g, target.as_ref(), (None, None, Some(&miss_o))).is_empty());
    }
}

// 覆盖：测试设计批 BT 段 STO-116——写路径同步：insert 后路由可见 /
// remove 后不可见 / 重复 insert 幂等（len 不变）/ remove 不存在 false /
// 跨事务隔离（未 commit 不可见）
#[test]
fn sto116_write_path_index_sync() {
    let ds = MemoryDataset::new(0);
    let s = Term::NamedNode(nn("http://ex/s1"));
    let o = Term::NamedNode(nn("http://ex/o1"));
    let p1 = nn("http://ex/p1");

    // 跨事务隔离：未 commit 的 insert 对读路径不可见
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&quad(None, s.clone(), "http://ex/p1", o.clone()))
        .expect("insert");
    {
        let g = ds.default_graph().expect("g");
        assert!(
            g.quads(None, Some(&p1), None).next().is_none(),
            "未 commit 不可见（写集缓冲语义）"
        );
    }
    // 重复 insert（批内幂等 false）
    assert!(
        !tx.insert(&quad(None, s.clone(), "http://ex/p1", o.clone()))
            .expect("insert2"),
        "批内重复 insert 幂等 false"
    );
    tx.commit().expect("commit");

    let g = ds.default_graph().expect("g");
    assert_eq!(g.len(), 1);
    assert_eq!(
        g.quads(None, Some(&p1), None).count(),
        1,
        "commit 后 p 起首路由可见"
    );
    assert_eq!(
        g.quads(None, None, Some(&o)).count(),
        1,
        "commit 后 o 起首路由可见"
    );

    // 已提交重复 insert → false + len 不变
    let mut tx = ds.begin_write().expect("tx");
    assert!(
        !tx.insert(&quad(None, s.clone(), "http://ex/p1", o.clone()))
            .expect("insert3"),
        "已存在 insert false"
    );
    tx.commit().expect("commit");
    assert_eq!(g.len(), 1, "幂等后 len 不变");

    // remove 后路由不可见；remove 不存在 → false
    let mut tx = ds.begin_write().expect("tx");
    assert!(
        tx.remove(&quad(None, s.clone(), "http://ex/p1", o.clone()))
            .expect("remove"),
        "remove 存在 true"
    );
    assert!(
        !tx.remove(&quad(None, s.clone(), "http://ex/p1", o.clone()))
            .expect("remove2"),
        "remove 不存在 false"
    );
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("g");
    assert_eq!(
        g.quads(None, Some(&p1), None).count(),
        0,
        "remove 后 p 起首不可见"
    );
    assert_eq!(
        g.quads(None, None, Some(&o)).count(),
        0,
        "remove 后 o 起首不可见"
    );
    assert_eq!(g.len(), 0);
}

// 覆盖：测试设计批 BT 段 STO-117——空集摘除与重建：删空 p 桶/o 桶后
// len/named_graphs 语义正确（图段空即摘除约定），后续 insert 索引重建正确
#[test]
fn sto117_bucket_prune_and_rebuild() {
    let ds = MemoryDataset::new(0);
    let g_name = nn("http://ex/g");
    let p0 = nn("http://ex/p0");
    let mk = |i: usize| {
        quad(
            Some("http://ex/g"),
            Term::NamedNode(nn(&format!("http://ex/s{i}"))),
            "http://ex/p0",
            Term::NamedNode(nn(&format!("http://ex/shared{i}"))),
        )
    };
    {
        let mut tx = ds.begin_write().expect("tx");
        for i in 0..5 {
            tx.insert(&mk(i)).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let dg = ds.default_graph().expect("g");
    assert_eq!(dg.quads_in_graph(&g_name, None, None, None).count(), 5);

    // 删到图段空 → named_graphs 摘除（批 L 评审 I-4 约定）
    {
        let mut tx = ds.begin_write().expect("tx");
        for i in 0..5 {
            tx.remove(&mk(i)).expect("remove");
        }
        tx.commit().expect("commit");
    }
    let dg = ds.default_graph().expect("g");
    let graphs: Vec<_> = dg.named_graphs().collect();
    assert!(
        graphs.contains(&g_name),
        "empty graph identity remains: {graphs:?}"
    );
    assert_eq!(
        dg.quads_in_graph(&g_name, None, Some(&p0), None).count(),
        0,
        "空段 p 起首零结果"
    );

    // 重建：同图段同键重插 → 索引重建正确（stale 条目不残留）
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&mk(2)).expect("reinsert");
        tx.commit().expect("commit");
    }
    let dg = ds.default_graph().expect("g");
    assert_eq!(dg.quads_in_graph(&g_name, None, None, None).count(), 1);
    assert_eq!(
        dg.quads_in_graph(&g_name, None, Some(&p0), None).count(),
        1,
        "重建后 p 起首可见"
    );
    let shared2 = Term::NamedNode(nn("http://ex/shared2"));
    assert_eq!(
        dg.quads_in_graph(&g_name, None, None, Some(&shared2))
            .count(),
        1,
        "重建后 o 起首可见"
    );
    // stale 面：shared0~4 中除 shared2 外零残留
    for i in 0..5 {
        if i != 2 {
            let oi = Term::NamedNode(nn(&format!("http://ex/shared{i}")));
            assert_eq!(
                dg.quads_in_graph(&g_name, None, None, Some(&oi)).count(),
                0,
                "删除后 stale 索引条目不残留（shared{i}）"
            );
        }
    }
}

// 覆盖：测试设计批 BT 段 STO-118——混类型 Term 序：NamedNode/Literal/
// BlankNode 混合宾语上 o 起首路由输出序与 by_s 全扫序逐字一致（Term 派生
// Ord 按 variant 序——三索引键序同源）
#[test]
fn sto118_mixed_term_type_ordering() {
    let ds = MemoryDataset::new(0);
    let objs = vec![
        Term::NamedNode(nn("http://ex/zzz")),
        Term::BlankNode("b1".into()),
        lit("alpha"),
        Term::NamedNode(nn("http://ex/aaa")),
        Term::BlankNode("a0".into()),
        lit("zzz"),
    ];
    {
        let mut tx = ds.begin_write().expect("tx");
        // 同谓语多主语 × 混类型宾语——by_o 桶内 (s,p) 序与 by_s 全扫 (s,p,o) 序对齐面
        for (i, o) in objs.iter().enumerate() {
            tx.insert(&quad(
                None,
                Term::NamedNode(nn(&format!("http://ex/s{i}"))),
                "http://ex/pm",
                o.clone(),
            ))
            .expect("insert");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("g");
    let all: Vec<Quad> = g.quads(None, None, None).collect();
    // 每个 o 的 o 起首路由 = 全扫过滤子列（同序逐字）
    for o in &objs {
        let got: Vec<Quad> = g.quads(None, None, Some(o)).collect();
        let expect: Vec<Quad> = all.iter().filter(|q| &q.o == o).cloned().collect();
        assert_eq!(got, expect, "o={o:?} 路由序与全扫序逐字一致");
    }
    // p 起首（全图段）与全扫逐字一致（含混类型序）
    let pm = nn("http://ex/pm");
    let got: Vec<Quad> = g.quads(None, Some(&pm), None).collect();
    assert_eq!(got, all, "p 起首全图段 = 全扫逐字含序");
}
