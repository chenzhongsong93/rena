//! IFA 邻接表基础测试（批 B T1）：48B 记录布局 + 谓语分组双向链 + 页序列化
//! 覆盖测试设计§2.5 STO-023 ~ STO-026

use rena_rdf::dict::make_term_id;
use rena_storage::ifa::{Direction, IfaIndex};
use rena_storage::index::Rec48;

fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

// 覆盖:测试设计§2.5 STO-023（IFA 邻接记录 48B 布局：谓语分组双向链字段完整）
#[test]
fn ifa_record_48b_layout() {
    // Rec48 = inUse(1) + subject(8) + predicate(4) + object(8)
    //        + prev(8) + next(8) + nextPropId(8) = 45B → 48B 对齐（3B padding）
    let rec = Rec48::new(sid(1), 10, sid(100), Some(5), Some(7), 0);
    assert_eq!(std::mem::size_of::<Rec48>(), 48, "IFA 记录对齐 48B");
    let bytes = rec.to_bytes();
    assert_eq!(bytes.len(), 48);
    let back = Rec48::from_bytes(&bytes);
    assert_eq!(back, rec);
    // Direction 枚举在此顺带触达（T3 Edge Page 复用出/入两个方向）
    assert_ne!(Direction::Out, Direction::In);
}

// 覆盖:测试设计§2.5 STO-023（出边邻接：按谓语分组，链表 prev/next 一致）
#[test]
fn ifa_out_edges_grouped_by_predicate() {
    let mut ifa = IfaIndex::default();
    ifa.insert_out(sid(1), 10, sid(100));
    ifa.insert_out(sid(1), 10, sid(101));
    ifa.insert_out(sid(1), 11, sid(200));

    let out_p10: Vec<u64> = ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    assert_eq!(out_p10, vec![sid(100), sid(101)], "谓语 p10 分组出边有序");

    let out_all: Vec<u64> = ifa.neighbors_out(sid(1), None).into_iter().collect();
    assert_eq!(out_all.len(), 3, "全部出边");
}

// 覆盖:测试设计§2.5 STO-024（入边邻接：反查谁指向我，按谓语分组）
#[test]
fn ifa_in_edges_reverse_lookup() {
    let mut ifa = IfaIndex::default();
    ifa.insert_out(sid(1), 10, sid(100));
    ifa.insert_out(sid(2), 10, sid(100));
    ifa.insert_out(sid(3), 11, sid(100));

    let in_p10: Vec<u64> = ifa.neighbors_in(sid(100), Some(10)).into_iter().collect();
    assert_eq!(in_p10, vec![sid(1), sid(2)], "入边按谓语 p10 分组");

    let in_all: Vec<u64> = ifa.neighbors_in(sid(100), None).into_iter().collect();
    assert_eq!(in_all.len(), 3, "全部入边");
}

// 覆盖:测试设计§2.5 STO-025（链表维护：插入/删除后 prev/next 指针一致，无悬垂）
#[test]
fn ifa_chain_consistent_after_remove() {
    let mut ifa = IfaIndex::default();
    ifa.insert_out(sid(1), 10, sid(100));
    ifa.insert_out(sid(1), 10, sid(101));
    ifa.insert_out(sid(1), 10, sid(102));
    assert!(ifa.remove_out(sid(1), 10, sid(101)), "删除中间边");
    let out: Vec<u64> = ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    assert_eq!(out, vec![sid(100), sid(102)], "删除后链表不断裂");
    assert!(!ifa.remove_out(sid(1), 10, sid(101)), "重复删除幂等 false");
}

// 覆盖:测试设计§2.5 STO-026（页序列化 roundtrip：跨页 + 空索引边界 + load 后 inn 镜像重建）
#[test]
fn ifa_page_serialization_roundtrip() {
    use rena_storage::page::PageStore;
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::default();
    // ordinal 从 1 起（0 为非法 ordinal，会被 load 的零填充跳过逻辑误吞）
    for i in 1..=200u32 {
        ifa.insert_out(sid(i), i % 5, sid(i + 1000));
    }
    let ps = PageStore::create_or_open(&dir.path().join("ifa_out.dat")).unwrap();
    let pages = ifa.write_out_pages(&ps).unwrap();
    assert!(pages >= 3, "跨页序列化");
    ps.sync().unwrap();
    let loaded = IfaIndex::load_out_pages(&ps, pages).unwrap();
    assert_eq!(
        ifa.neighbors_out(sid(1), None),
        loaded.neighbors_out(sid(1), None)
    );
    assert_eq!(
        ifa.neighbors_out(sid(200), None),
        loaded.neighbors_out(sid(200), None)
    );
    // load 后 inn 镜像应由出边重建：入边反查结果与原索引一致
    assert_eq!(
        ifa.neighbors_in(sid(1001), None),
        loaded.neighbors_in(sid(1001), None),
        "load 后 inn 镜像重建"
    );

    // 空索引边界：write 返回 0 页，load 0 页得空索引
    let empty = IfaIndex::default();
    let ps2 = PageStore::create_or_open(&dir.path().join("ifa_empty.dat")).unwrap();
    let pages2 = empty.write_out_pages(&ps2).unwrap();
    assert_eq!(pages2, 0, "空索引 write 返回 0 页");
    ps2.sync().unwrap();
    let loaded2 = IfaIndex::load_out_pages(&ps2, pages2).unwrap();
    assert_eq!(loaded2.out_degree(sid(1)), 0, "空索引 load 后为空");
    assert!(loaded2.neighbors_in(sid(1001), None).is_empty());
}

// 覆盖:测试设计§2.5 STO-027（IFA 与三索引同步：insert/remove 后邻接与索引结果互等）
#[test]
fn ifa_sync_with_triple_index() {
    use rena_storage::index::triple::TripleIndex;
    let mut ifa = IfaIndex::default();
    let mut ix = TripleIndex::default();

    for (s, p, o) in [
        (1u32, 10u32, 100u32),
        (1, 10, 101),
        (1, 11, 200),
        (2, 10, 100),
    ] {
        ix.insert(sid(s), p, sid(o));
        ifa.insert_out(sid(s), p, sid(o));
    }

    let from_index: std::collections::BTreeSet<_> = ix
        .scan(Some(sid(1)), Some(10), None)
        .into_iter()
        .map(|(_, _, o)| o)
        .collect();
    let from_ifa: std::collections::BTreeSet<_> =
        ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    assert_eq!(from_index, from_ifa, "IFA 出边与三索引 SP? 扫描结果互等");

    ifa.remove_out(sid(1), 10, sid(100));
    ix.remove(sid(1), 10, sid(100));
    let from_index2: std::collections::BTreeSet<_> = ix
        .scan(Some(sid(1)), Some(10), None)
        .into_iter()
        .map(|(_, _, o)| o)
        .collect();
    let from_ifa2: std::collections::BTreeSet<_> =
        ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    assert_eq!(from_index2, from_ifa2);
}

// 覆盖:测试设计§2.5 STO-027（批量 apply：QuadRec 批次同步更新 IFA，幂等）
#[test]
fn ifa_apply_batch_idempotent() {
    let mut ifa = IfaIndex::default();
    let batch = vec![
        (rena_storage::index::DEFAULT_GRAPH, sid(1), 10, sid(100)),
        (rena_storage::index::DEFAULT_GRAPH, sid(1), 10, sid(101)),
    ];
    ifa.apply_insert_batch(&batch);
    assert_eq!(ifa.out_degree(sid(1)), 2);
    ifa.apply_insert_batch(&batch); // 重复 apply 幂等
    assert_eq!(ifa.out_degree(sid(1)), 2, "幂等：重复 apply 无副作用");
    ifa.apply_remove_batch(&batch);
    assert_eq!(ifa.out_degree(sid(1)), 0);
    ifa.apply_remove_batch(&batch); // 重复删除幂等
    assert_eq!(ifa.out_degree(sid(1)), 0);
}

// 覆盖:测试设计§2.5 STO-027（命名图 quad 不进 IFA：过滤分支覆盖）
#[test]
fn ifa_apply_batch_skips_named_graph() {
    let mut ifa = IfaIndex::default();
    let batch = vec![
        (rena_storage::index::DEFAULT_GRAPH, sid(1), 10, sid(100)), // 默认图：进 IFA
        (sid(999), sid(1), 10, sid(101)),                           // 命名图：不进 IFA
    ];
    ifa.apply_insert_batch(&batch);
    assert_eq!(ifa.out_degree(sid(1)), 1, "只默认图边进 IFA，命名图被过滤");
    assert!(ifa.contains_out(sid(1), 10, sid(100)));
    assert!(!ifa.contains_out(sid(1), 10, sid(101)), "命名图边不进 IFA");
    // remove 方向同理：命名图 remove 无副作用
    ifa.apply_remove_batch(&batch);
    assert_eq!(ifa.out_degree(sid(1)), 0);
}
