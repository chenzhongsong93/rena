//! 物理三索引 SPO/POS/OSP 测试（P1 批 A T3）
//! 覆盖：八绑定模式 / 三视图等价 / 跨页序列化 roundtrip / 删除 + 幂等插入

use rena_rdf::dict::make_term_id;
use rena_storage::index::triple::TripleIndex;
use rena_storage::index::{Rec24, RECORDS_PER_PAGE};
use rena_storage::page::PageStore;

/// 测试辅助：构造 ordinal 为 ord 的 TermId（type=0, gen=0）
fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

/// 样本索引：(s,p,o) = (1,10,100) (1,10,101) (1,11,100) (2,10,100) (3,12,200)
fn sample() -> TripleIndex {
    let mut ix = TripleIndex::default();
    for (s, p, o) in [
        (1u32, 10u32, 100u32),
        (1, 10, 101),
        (1, 11, 100),
        (2, 10, 100),
        (3, 12, 200),
    ] {
        assert!(ix.insert(sid(s), p, sid(o)));
    }
    ix
}

// 覆盖:测试设计§2.5 STO-001~015（八种 (s,p,o) 绑定模式查询结果正确）
#[test]
fn eight_binding_patterns() {
    let ix = sample();
    let n = |v: Vec<(u64, u32, u64)>| -> Vec<(u32, u32, u32)> {
        v.into_iter()
            .map(|(s, p, o)| (s as u32, p, o as u32))
            .collect()
    };
    assert_eq!(n(ix.scan(Some(sid(1)), Some(10), Some(sid(100)))).len(), 1); // SPO 全绑定
    assert_eq!(n(ix.scan(Some(sid(1)), Some(10), None)).len(), 2); // SP?
                                                                   // 注：S?O 正确结果数为 2 —— s=1,o=100 命中 (1,10,100)/(1,11,100)（计划稿写 1 系笔误，按数据语义修正）
    assert_eq!(n(ix.scan(Some(sid(1)), None, Some(sid(100)))).len(), 2); // S?O
    assert_eq!(n(ix.scan(Some(sid(1)), None, None)).len(), 3); // S??
    assert_eq!(n(ix.scan(None, Some(10), Some(sid(100)))).len(), 2); // ?PO
    assert_eq!(n(ix.scan(None, Some(10), None)).len(), 3); // ?P?
    assert_eq!(n(ix.scan(None, None, Some(sid(100)))).len(), 3); // ??O
    assert_eq!(n(ix.scan(None, None, None)).len(), 5); // ???
}

// 覆盖:测试设计§2.5 STO-001~015（同一数据三索引视图查询结果等价）
#[test]
fn three_views_equivalent() {
    let ix = sample();
    let norm =
        |recs: Vec<Rec24>,
         perm: fn(&Rec24) -> (u64, u64, u64)|
         -> std::collections::BTreeSet<(u64, u64, u64)> { recs.iter().map(perm).collect() };
    let spo = norm(
        ix.scan(None, None, None)
            .into_iter()
            .map(|(s, p, o)| Rec24::new(s, p as u64, o))
            .collect(),
        |r| (r.a, r.b, r.c),
    );
    let from_pos = norm(ix.pos_view(), |r| (r.c, r.a, r.b)); // POS 键 (p,o,s) → (s,p,o)
    let from_osp = norm(ix.osp_view(), |r| (r.b, r.c, r.a)); // OSP 键 (o,s,p) → (s,p,o)
    assert_eq!(spo, from_pos);
    assert_eq!(spo, from_osp);
}

// 覆盖:测试设计§2.5 STO-001~015 边界（跨页分裂/单页满/空页 + 页序列化 roundtrip）
#[test]
fn page_serialization_roundtrip_across_pages() {
    let dir = tempfile::tempdir().unwrap();
    let mut ix = TripleIndex::default();
    let total = (RECORDS_PER_PAGE * 2 + 1) as u32; // 341 条 → 3 页，跨页
    for i in 0..total {
        // s/o 的 ordinal 从 1 起（合法 TermId 约定：ordinal 非零，页尾零填充可安全跳过）
        ix.insert(sid(i + 1), i % 7, sid(i + 1000));
    }
    let ps = PageStore::create_or_open(&dir.path().join("spo.dat")).unwrap();
    let pages = ix.write_spo_pages(&ps).unwrap();
    assert_eq!(pages, 3);
    ps.sync().unwrap();
    let loaded = TripleIndex::load_spo_pages(&ps, pages).unwrap();
    assert_eq!(ix.scan(None, None, None), loaded.scan(None, None, None));
    // 空索引边界：写 0 页 / 读 0 页为空
    let empty = TripleIndex::default();
    assert_eq!(empty.write_spo_pages(&ps).unwrap(), 0);
    assert!(TripleIndex::load_spo_pages(&ps, 0)
        .unwrap()
        .scan(None, None, None)
        .is_empty());
    // 恰好满页边界：340 = 2×170 → 恰 2 页，尾页不满分支不得多写空页
    let mut full = TripleIndex::default();
    for i in 0..(RECORDS_PER_PAGE * 2) as u32 {
        full.insert(sid(i + 1), i % 7, sid(i + 1000));
    }
    let ps2 = PageStore::create_or_open(&dir.path().join("full.dat")).unwrap();
    assert_eq!(
        full.write_spo_pages(&ps2).unwrap(),
        2,
        "恰好满页不得多写空页"
    );
}

// 覆盖:测试设计§2.5 STO-001~015（删除 + 幂等重复插入，§3.5.10 限制条件）
#[test]
fn remove_and_idempotent_insert() {
    let mut ix = sample();
    assert!(
        !ix.insert(sid(1), 10, sid(100)),
        "重复插入返回 false，幂等无副作用"
    );
    assert!(ix.remove(sid(1), 10, sid(100)));
    assert!(ix.scan(Some(sid(1)), Some(10), Some(sid(100))).is_empty());
    assert!(!ix.remove(sid(1), 10, sid(100)));
    assert_eq!(ix.scan(None, None, None).len(), 4, "三视图同步删除");
}
