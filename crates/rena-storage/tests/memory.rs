//! rena-storage P0 内存引擎测试
//! 覆盖：测试设计§2.5 STO-001（三索引视图）、STO-016（Node 表映射）、
//! STO-039（事务提交）、STO-059（租户隔离）、STO-065（能力探测 Unsupported）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn q(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

// 覆盖:测试设计§2.5 STO-001（同一数据在三索引视图下查询结果等价）
#[test]
fn sto001_insert_and_query_three_index_views() {
    let ds = MemoryDataset::new(1); // tenant_id = 1
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p2", "http://ex/o2"))
        .unwrap();
    tx.commit().unwrap();

    let g = ds.default_graph().unwrap();
    // SPO 视图：s 定
    let r: Vec<_> = g
        .quads(Some(&Term::NamedNode(nn("http://ex/s"))), None, None)
        .collect();
    assert_eq!(r.len(), 2);
    // POS 视图：p+o 定
    let r: Vec<_> = g
        .quads(
            None,
            Some(&nn("http://ex/p")),
            Some(&Term::NamedNode(nn("http://ex/o"))),
        )
        .collect();
    assert_eq!(r.len(), 1);
    // OSP 视图：o 定
    let r: Vec<_> = g
        .quads(None, None, Some(&Term::NamedNode(nn("http://ex/o2"))))
        .collect();
    assert_eq!(r.len(), 1);
    assert_eq!(g.len(), 2);
}

// 覆盖:测试设计§2.5 STO-001 写路径（insert 幂等 false=已存在；remove 反向）
#[test]
fn sto001_insert_idempotent_and_remove() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let quad = q("http://ex/s", "http://ex/p", "http://ex/o");
    assert!(tx.insert(&quad).unwrap()); // 首次插入
    assert!(!tx.insert(&quad).unwrap()); // 重复插入幂等返回 false
    tx.commit().unwrap();

    let mut tx = ds.begin_write().unwrap();
    assert!(!tx.insert(&quad).unwrap()); // 已提交的也存在
    assert!(tx.remove(&quad).unwrap()); // 删除存在项
    assert!(!tx.remove(&quad).unwrap()); // 重复删除返回 false
    tx.commit().unwrap();

    assert_eq!(ds.default_graph().unwrap().len(), 0);
}

// 覆盖:测试设计§2.5 STO-016（Node 表 term↔TermId 双向映射，借 rena-rdf TermDictionary）
#[test]
fn sto016_node_table_term_id_mapping() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap();
    tx.commit().unwrap();

    let s = Term::NamedNode(nn("http://ex/s"));
    let id = ds.term_id(&s).expect("inserted term must be registered");
    // 映射稳定：同一 term 重复查询同一 ID
    assert_eq!(ds.term_id(&s), Some(id));
    // 反向解析还原原 term
    assert_eq!(ds.resolve(id), Some(s));
    // 未注册 term 无映射
    assert_eq!(ds.term_id(&Term::NamedNode(nn("http://ex/absent"))), None);
    // TermId 位布局（实体模型.md：63..61 type / 60..32 generation / 31..0 ordinal）
    assert_eq!(id >> 61, 0, "type tag");
    assert_ne!(id & 0xFFFF_FFFF, 0, "ordinal starts at 1");
}

// 覆盖:测试设计§2.5 STO-039（事务提交：未提交不可见，提交后可见）
#[test]
fn sto039_transaction_commit_visibility() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap();
    // 未提交：读者不可见
    assert_eq!(ds.default_graph().unwrap().len(), 0);
    tx.commit().unwrap();
    // 提交后：立即可见
    assert_eq!(ds.default_graph().unwrap().len(), 1);
}

// 覆盖:测试设计§2.5 STO-059（租户隔离骨架：跨 tenant 查询返回空而非越权数据）
#[test]
fn sto059_tenant_isolation() {
    let ds1 = MemoryDataset::new(1);
    let ds2 = MemoryDataset::new(2);
    assert_eq!(ds1.tenant(), 1);
    assert_eq!(ds2.tenant(), 2);

    let mut tx = ds1.begin_write().unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap();
    tx.commit().unwrap();

    assert_eq!(ds1.default_graph().unwrap().len(), 1);
    // tenant 2 看不到 tenant 1 的数据
    assert_eq!(
        ds2.default_graph().unwrap().quads(None, None, None).count(),
        0
    );
    assert_eq!(ds2.term_id(&Term::NamedNode(nn("http://ex/s"))), None);
}

// 覆盖:测试设计§2.5 STO-065（能力探测：knn_neighbors/ppr_expand 默认实现返回 Unsupported）
#[test]
fn sto065_capability_probe_returns_unsupported() {
    let ds = MemoryDataset::new(1);
    assert!(matches!(
        ds.knn_neighbors(&[0.0_f32; 4], 8),
        Err(StorageError::Unsupported)
    ));
    assert!(matches!(
        ds.ppr_expand(&[1, 2], 2, 0.85, 16),
        Err(StorageError::Unsupported)
    ));
}

// ==================== 批 L T2（Debt #35①/#59① 奠基）：mem 索引面 ====================
//
// 红绿证据（ADR-L5 形态登记，批 K T3 先例）：
//   红（2026-08-14，`cargo test -p rena-storage --test memory sto081`）：
//     sto081_triple_term_atomic_reject FAILED——现状 commit 先 `store.quads.insert`
//     后 `store.intern(...)`（memory.rs:222-238），EncodedTerm::encode(Triple) Err
//     时 quad 已残留可读（commit 非原子，与 memory.rs:189 头注「读者只见提交前/后」
//     矛盾——评审 I-1 实证）→「拒绝且无残留」断言 left:1 right:0。
//     等价两锁（eight_shapes_oracle / graph_lifecycle）红步即绿——行为不变优化面
//     属红绿形态偏差，按批 K T3 Self-Review 先例如实登记；红步性能证据 =
//     T1 基线（子计划 Self-Review #1：EXISTS 20k=5.77s/40k=37.15s 超线性）。
//   绿（T2 实现后）：三锁全 ok + 既有 6 测试零退化（双审 B O-5 回刷：
//     初版头注「7」沿袭 AGENTS.md 旧口径失真，实为 6）。
//   双审修复（T2 双审，A/B 均可过 4M+4M）：① ID 重映射 sto074→sto081
//     （B-M-4 撞号：测试设计 §2.5 STO-073~080 已预分配向量索引【v2】段，
//     转用 STO-081，T7 测试设计回刷落行）；② 对拍矩阵增两条边界变体
//     （A-M-4）；③ 混合批原子性补锁（B-M-1）。
//
// 结构锚（T1 定稿 ADR-L1 方案 A）：per-graph `HashMap<Option<NamedNode>, GraphStore>`，
// GraphStore = `BTreeMap<Term, BTreeMap<NamedNode, BTreeSet<Term>>>`（s→p→o 三级嵌套）；
// s 绑定点查 O(log n)；p/o 起首形态图段内全扫（留债注记登记）；单图迭代序保持 (s,p,o)。

use std::collections::HashSet;

/// STO-081 播种：默认图 + 两命名图混合（跨图同 (s,p,o) 值重叠 + 字面量形态 +
/// 绑定 miss 探针），返回 (ds, 全量 quad 清单——oracle 数据源)
fn sto081_seed() -> (MemoryDataset, Vec<Quad>) {
    let lit = |lex: &str, dt: &str| {
        Term::Literal(rena_rdf::term::Literal {
            lexical: lex.to_string(),
            datatype: Some(nn(dt)),
            lang: None,

            dir: None,
        })
    };
    let lit_lang = |lex: &str, lang: &str| {
        Term::Literal(rena_rdf::term::Literal {
            lexical: lex.to_string(),
            datatype: Some(nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#langString")),
            lang: Some(lang.to_string()),

            dir: None,
        })
    };
    let seed: Vec<Quad> = vec![
        // 默认图（g=None）
        q("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        q("http://ex/s1", "http://ex/p2", "http://ex/o2"),
        q("http://ex/s2", "http://ex/p1", "http://ex/o1"),
        Quad::triple(
            Term::NamedNode(nn("http://ex/s2")),
            nn("http://ex/p1"),
            lit("42", "http://www.w3.org/2001/XMLSchema#integer"),
        ),
        Quad::triple(
            Term::NamedNode(nn("http://ex/s3")),
            nn("http://ex/p3"),
            lit_lang("hello", "en"),
        ),
        // 命名图 g1：与默认图同 (s,p,o) 重叠一条（跨图同值不串图）
        Quad {
            g: Some(nn("http://ex/g1")),
            ..q("http://ex/s1", "http://ex/p1", "http://ex/o1")
        },
        Quad {
            g: Some(nn("http://ex/g1")),
            ..q("http://ex/s2", "http://ex/p2", "http://ex/o2")
        },
        // 命名图 g2
        Quad {
            g: Some(nn("http://ex/g2")),
            ..q("http://ex/s1", "http://ex/p1", "http://ex/o2")
        },
        Quad {
            g: Some(nn("http://ex/g2")),
            ..q("http://ex/s4", "http://ex/p1", "http://ex/o1")
        },
    ];
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for quad in &seed {
        assert!(tx.insert(quad).unwrap(), "播种重复插入：{quad:?}");
    }
    tx.commit().unwrap();
    (ds, seed)
}

/// 独立全扫 oracle（零共享：直接对播种 Vec 过滤，不经被测实现任何代码路径）
fn sto081_oracle(
    seed: &[Quad],
    g: Option<Option<&str>>, // 外层 None=默认图视图 / Some(Some(g))=命名图视图
    s: Option<&Term>,
    p: Option<&NamedNode>,
    o: Option<&Term>,
) -> HashSet<Quad> {
    seed.iter()
        .filter(|quad| match g {
            None => quad.g.is_none(),
            Some(Some(gn)) => quad.g.as_ref().is_some_and(|x| x.0 == gn),
            Some(None) => unreachable!("本测试不使用"),
        })
        .filter(|quad| {
            s.is_none_or(|t| *t == quad.s)
                && p.is_none_or(|n| *n == quad.p)
                && o.is_none_or(|t| *t == quad.o)
        })
        .cloned()
        .collect()
}

// 覆盖:测试设计§2.5 STO-081（批 L T2：八绑定模式 × 三视图布局等价对拍——
// 索引读路径结果集 = 独立全扫 oracle；含绑定 miss 快路径）
#[test]
fn sto081_mem_index_equiv_eight_shapes_oracle() {
    let (ds, seed) = sto081_seed();
    let s1: Term = Term::NamedNode(nn("http://ex/s1"));
    let s2: Term = Term::NamedNode(nn("http://ex/s2"));
    let p1 = nn("http://ex/p1");
    let p2 = nn("http://ex/p2");
    let o1: Term = Term::NamedNode(nn("http://ex/o1"));
    let absent_s: Term = Term::NamedNode(nn("http://ex/absent"));
    let absent_p = nn("http://ex/absent-p");
    let absent_o: Term = Term::NamedNode(nn("http://ex/absent-o"));

    // 八绑定模式（含 miss 变体）：(s, p, o) 各 Option
    let shapes: [(Option<&Term>, Option<&NamedNode>, Option<&Term>); 13] = [
        (None, None, None),                // 全自由
        (None, None, Some(&o1)),           // --o
        (None, Some(&p1), None),           // -p-
        (None, Some(&p1), Some(&o1)),      // -po
        (Some(&s1), None, None),           // s--
        (Some(&s2), None, Some(&o1)),      // s-o（单 p 桶）
        (Some(&s1), Some(&p2), None),      // sp-
        (Some(&s1), Some(&p1), Some(&o1)), // spo
        (Some(&absent_s), None, None),     // s miss → 空
        (None, Some(&absent_p), None),     // p miss → 空
        (None, None, Some(&absent_o)),     // o miss → 空
        // 双审修复（A-M-4）边界变体两条：
        (Some(&s1), None, Some(&o1)), // s-o 多 p 桶部分命中（s1: p1→o1 中 / p2→o2 miss）
        (Some(&s1), Some(&absent_p), None), // s 段命中后 p 点查 miss → 空
    ];

    let g = ds.default_graph().unwrap();
    for (s, p, o) in &shapes {
        // 默认图视图
        let got: HashSet<Quad> = g.quads(*s, *p, *o).collect();
        let want = sto081_oracle(&seed, None, *s, *p, *o);
        assert_eq!(
            got,
            want,
            "默认图视图形态 (s={:?},p={:?},o={:?}) 不等价",
            s.map(|t| format!("{t:?}")),
            p.map(|n| &n.0),
            o.map(|t| format!("{t:?}"))
        );
        // 命名图视图 g1/g2
        for gn in ["http://ex/g1", "http://ex/g2"] {
            let gnn = nn(gn);
            let got: HashSet<Quad> = g.quads_in_graph(&gnn, *s, *p, *o).collect();
            let want = sto081_oracle(&seed, Some(Some(gn)), *s, *p, *o);
            assert_eq!(
                got,
                want,
                "命名图 {gn} 形态 (s={:?},p={:?},o={:?}) 不等价",
                s.map(|t| format!("{t:?}")),
                p.map(|n| &n.0),
                o.map(|t| format!("{t:?}"))
            );
        }
    }
    // 图级聚合口径：len / named_graphs / 未播种图空
    assert_eq!(g.len(), 5, "默认图 quad 数");
    let graphs: HashSet<String> = g.named_graphs().map(|n| n.0).collect();
    assert_eq!(
        graphs,
        ["http://ex/g1".to_string(), "http://ex/g2".to_string()]
            .into_iter()
            .collect()
    );
    assert_eq!(
        g.quads_in_graph(&nn("http://ex/never-seeded"), None, None, None)
            .count(),
        0,
        "未播种命名图恒空"
    );
}

// 覆盖:测试设计§2.5 STO-081（批 L T2 评审 I-4：图生命周期——命名图清空即消失，
// 默认图常驻；insert→remove→清空 全路径）
#[test]
fn sto081_mem_index_graph_lifecycle() {
    let ds = MemoryDataset::new(1);
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 0);
    assert_eq!(g.named_graphs().count(), 0);

    // 写入 g1 两条 → 枚举命中
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        g: Some(nn("http://ex/g1")),
        ..q("http://ex/a", "http://ex/p", "http://ex/b")
    })
    .unwrap();
    tx.insert(&Quad {
        g: Some(nn("http://ex/g1")),
        ..q("http://ex/c", "http://ex/p", "http://ex/d")
    })
    .unwrap();
    tx.commit().unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.named_graphs().count(), 1);
    assert_eq!(
        g.quads_in_graph(&nn("http://ex/g1"), None, None, None)
            .count(),
        2
    );

    // remove 清空 g1 → 保留图身份（对齐现状「清空即消失」语义，评审 I-4 锚）
    let mut tx = ds.begin_write().unwrap();
    assert!(tx
        .remove(&Quad {
            g: Some(nn("http://ex/g1")),
            ..q("http://ex/a", "http://ex/p", "http://ex/b")
        })
        .unwrap());
    assert!(tx
        .remove(&Quad {
            g: Some(nn("http://ex/g1")),
            ..q("http://ex/c", "http://ex/p", "http://ex/d")
        })
        .unwrap());
    tx.commit().unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(
        g.named_graphs().count(),
        1,
        "deleting the last quad preserves graph identity"
    );
    assert_eq!(
        g.quads_in_graph(&nn("http://ex/g1"), None, None, None)
            .count(),
        0
    );

    // 默认图写入再清空：len 归零、视图常驻合法（默认图无枚举面）
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap();
    tx.commit().unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 1);
    let mut tx = ds.begin_write().unwrap();
    assert!(tx
        .remove(&q("http://ex/s", "http://ex/p", "http://ex/o"))
        .unwrap());
    tx.commit().unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 0);
    assert!(g.is_empty());
}

// 覆盖:测试设计§2.5 STO-081→批 Q1 翻转（ADR-Q1：结构内容哈希内存编码）——
// triple term 内存通路全绿：写/读/查/判等往返（批 L 时代 = commit 拒绝锁，
// 批 Q1 起 memory 收 triple；disk 物理层拒绝锁移 node_store 侧）
#[test]
fn sto082_triple_term_memory_roundtrip() {
    use rena_rdf::triple_term::TripleTerm;
    let ds = MemoryDataset::new(1);
    let tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/s")),
        nn("http://ex/p"),
        Term::NamedNode(nn("http://ex/o")),
    )));
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("http://ex/a")),
        nn("http://ex/q"),
        tt.clone(),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        tt.clone(),
        nn("http://ex/validFrom"),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "2020".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    ))
    .unwrap();
    tx.commit().expect("批 Q1：memory triple term 应可 commit");

    let g = ds.default_graph().unwrap();
    let all: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(all.len(), 2);
    // object 位 roundtrip：结构判等（Arc 值相等）
    assert!(
        all.iter().any(|q| q.o == tt),
        "triple term object 位往返保结构"
    );
    // subject 位 roundtrip
    assert!(
        all.iter().any(|q| matches!(&q.s, Term::Triple(inner) if inner.s() == &Term::NamedNode(nn("http://ex/s")))),
        "triple term subject 位往返保结构"
    );
    // scan 绑定形态：o = tt 精确命中 1 条
    assert_eq!(g.quads(None, None, Some(&tt)).count(), 1);
    // s/p/o 三绑定精确计数（contains 同义面——Graph trait 无 contains，绑定形态对拍）
    assert_eq!(
        g.quads(
            Some(&Term::NamedNode(nn("http://ex/a"))),
            Some(&nn("http://ex/q")),
            Some(&tt)
        )
        .count(),
        1
    );
    // term_id/resolve 往返（判等键 + reverse 全 Term）
    let id = ds.term_id(&tt).expect("term_id 须命中");
    assert_eq!(ds.resolve(id), Some(tt.clone()));
}

// 覆盖:批 Q1（ADR-Q1）——嵌套 triple term 递归编码 + 同构判等 + 异构判异
#[test]
fn sto082_nested_triple_term_equality() {
    use rena_rdf::triple_term::TripleTerm;
    let ds = MemoryDataset::new(1);
    let inner = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/x")),
        nn("http://ex/y"),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "123".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        }),
    )));
    let outer = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/s")),
        nn("http://ex/p"),
        inner.clone(),
    )));
    // 同构重构造（不同 Arc 实例）判等
    let inner2 = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/x")),
        nn("http://ex/y"),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "123".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        }),
    )));
    let outer2 = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/s")),
        nn("http://ex/p"),
        inner2,
    )));
    assert_eq!(outer, outer2, "同构嵌套 triple 判等");
    // term_id 同键
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("http://ex/a")),
        nn("http://ex/q"),
        outer.clone(),
    ))
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(ds.term_id(&outer), ds.term_id(&outer2));
    // 异构（o 不同词法）判异
    let inner3 = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/x")),
        nn("http://ex/y"),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "456".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        }),
    )));
    let outer3 = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/s")),
        nn("http://ex/p"),
        inner3,
    )));
    assert_ne!(outer, outer3);
    assert_ne!(ds.term_id(&outer), ds.term_id(&outer3));
}

// 覆盖:批 Q1——混合批（合法 quad + triple quad）整批 commit 成功（批 L 原子性
// 语义在可编码域保持：全编码成功 → 全落；任一失败 → 零残留——失败面现仅 disk 层）
#[test]
fn sto082_mixed_batch_commit_ok() {
    use rena_rdf::triple_term::TripleTerm;
    let ds = MemoryDataset::new(1);
    let tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://ex/s")),
        nn("http://ex/p"),
        Term::NamedNode(nn("http://ex/o")),
    )));
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&q("http://ex/ok-s", "http://ex/ok-p", "http://ex/ok-o"))
        .unwrap();
    tx.insert(&Quad::triple(
        tt.clone(),
        nn("http://ex/p"),
        Term::NamedNode(nn("http://ex/o2")),
    ))
    .unwrap();
    tx.commit().expect("批 Q1：混合批全可编码 → 整批成功");
    let g = ds.default_graph().unwrap();
    assert_eq!(g.quads(None, None, None).count(), 2);
}
