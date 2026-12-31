//! GSPO/GOSP 命名图索引测试（P1 批 A T4）
//! 覆盖：graph-first 命中（不退化全表）/ GOSP 反查与双视图等价 / 命名图枚举 + GRAPH ?g 未绑定逐图扫 /
//!       跨页序列化 roundtrip / 删除幂等 / DEFAULT_GRAPH 哨兵约定（ADR-A2）

use rena_rdf::dict::make_term_id;
use rena_storage::index::graph::GraphIndexes;
use rena_storage::index::{DEFAULT_GRAPH, GRAPH_RECORDS_PER_PAGE};
use rena_storage::page::PageStore;

/// 测试辅助：构造 ordinal 为 ord 的图 TermId（type=0, gen=0）
fn gid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

/// 测试辅助：构造 ordinal 为 ord 的 s/o TermId（type=0, gen=0）。
/// 注意 ordinal 从 1 起——ordinal=0 是非法零记录，"不存在"语义请用足够大的 ordinal
fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

/// 样本索引：图 g100：(1,10,1000) (2,10,1001)；图 g200：(1,10,1000)（同三元组跨图独立）；图 g300：(5,11,1002)
fn sample() -> GraphIndexes {
    let mut gx = GraphIndexes::default();
    for (g, s, p, o) in [
        (100u32, 1u32, 10u32, 1000u32),
        (100, 2, 10, 1001),
        (200, 1, 10, 1000),
        (300, 5, 11, 1002),
    ] {
        assert!(gx.insert(gid(g), sid(s), p, sid(o)));
    }
    gx
}

// 覆盖:测试设计§2.5 STO-033~038（graph-first 命中：只扫该图前缀，不混入他图、不退化全表）
#[test]
fn graph_first_hit_no_full_scan() {
    let gx = sample();
    let hit = gx.scan_graph(gid(100), None, None, None);
    assert_eq!(hit.len(), 2, "graph-first 只返回图内 quad");
    assert!(hit.iter().all(|(s, _, _)| *s != sid(5)), "不混入图 g300");
    // 触达计数断言：visited = filter 前触达量，graph-first 臂（g 前缀，无后过滤损失）触达==命中。
    // 可证伪：若实现退化为全表扫+过滤，visited 将变为全表 4 条而非 2
    let (hit2, visited) = gx.scan_graph_counted(gid(100), None, None, None);
    assert_eq!(
        visited, 2,
        "graph-first 计划命中：触达数==命中数，无全表退化"
    );
    assert_eq!(hit, hit2);
}

// 覆盖:测试设计§2.5 STO-033~038（GSPO/GOSP 双视图等价 + 按 O 反查走 GOSP）
#[test]
fn gosp_view_equivalent() {
    let gx = sample();
    let by_o = gx.scan_graph(gid(100), None, None, Some(sid(1000)));
    assert_eq!(by_o.len(), 1, "s 自由 o 绑定走 GOSP (g,o) 前缀");
    let norm = |v: Vec<(u64, u32, u64)>| v.into_iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        norm(gx.scan_graph(gid(100), None, None, None)),
        norm(gx.gosp_view(gid(100))),
        "GOSP 视图规范化后与 GSPO 全图扫描集合相等"
    );
}

// 覆盖:测试设计§2.5 STO-033~038（命名图枚举 + GRAPH ?g 未绑定边界：枚举后逐图 graph-first 而非全表）
#[test]
fn named_graphs_enum_and_unbound_graph() {
    let gx = sample();
    let gs: Vec<u64> = gx.named_graphs();
    assert_eq!(gs, vec![gid(100), gid(200), gid(300)], "枚举有序");
    // GRAPH ?g 未绑定：总触达数 == 命名图总记录数（逐图 graph-first 累计，全自由臂无后过滤损失）
    let (all, visited) = gx.scan_all_named_counted(None, None, None);
    assert_eq!(all.len(), 4);
    assert_eq!(visited, 4, "未绑定图变量：逐图 graph-first，不退化全表");
}

// 覆盖:s 绑定臂 (Some(s),_)：s+p 前缀收窄 / s+p+o 全前缀 / s+o 后过滤（含反例验证后过滤生效）
#[test]
fn scan_graph_subject_bound_arms() {
    let gx = sample();
    // s+p：(g,s,p) 前缀收窄，命中一条
    let hit = gx.scan_graph(gid(100), Some(sid(1)), Some(10), None);
    assert_eq!(hit, vec![(sid(1), 10, sid(1000))], "s+p 前缀命中一条");
    // s+p+o 全前缀：o 参与 (g,s,p,o) 前缀上界
    let hit = gx.scan_graph(gid(100), Some(sid(1)), Some(10), Some(sid(1000)));
    assert_eq!(hit, vec![(sid(1), 10, sid(1000))], "s+p+o 全前缀命中一条");
    // s+o 后过滤（p 自由）：(g,s) 前缀直达，o 后过滤；触达数==1（无前缀损失）
    let (hit, visited) = gx.scan_graph_counted(gid(100), Some(sid(1)), None, Some(sid(1000)));
    assert_eq!(hit, vec![(sid(1), 10, sid(1000))], "s+o 后过滤命中一条");
    assert_eq!(visited, 1, "(g,s) 前缀直达：触达==命中");
    // 反例：s1 在 g100 内无 o1001——后过滤生效而非前缀误命中
    let miss = gx.scan_graph(gid(100), Some(sid(1)), None, Some(sid(1001)));
    assert!(miss.is_empty(), "o 后过滤生效：s1 无 o1001，不得前缀误命中");
}

// 覆盖:测试设计§2.5 STO-033~038 边界（页序列化跨页 roundtrip + 删除幂等 + 默认图哨兵）
#[test]
fn graph_pages_roundtrip_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let mut gx = GraphIndexes::default();
    let total = (GRAPH_RECORDS_PER_PAGE + 5) as u32; // 132 条 → 跨页
    for i in 0..total {
        // s/o 的 ordinal 从 1 起（合法 TermId 约定：ordinal 非零，页尾零填充可安全跳过）
        gx.insert(gid(100 + i % 3), sid(i + 1), 10, sid(i + 5000));
    }
    let ps = PageStore::create_or_open(&dir.path().join("gspo.dat")).unwrap();
    let pages = gx.write_gspo_pages(&ps).unwrap();
    assert_eq!(pages, 2, "132 条 = 满 1 页 + 尾页 5 条");
    ps.sync().unwrap();
    let loaded = GraphIndexes::load_gspo_pages(&ps, pages).unwrap();
    assert_eq!(
        gx.scan_all_named(None, None, None),
        loaded.scan_all_named(None, None, None),
        "由 GSPO 页重建双视图后全量扫描相等"
    );
    // 删除幂等：存在 → true，再删 → false（双视图同步）
    assert!(gx.remove(gid(100), sid(1), 10, sid(5000)));
    assert!(!gx.remove(gid(100), sid(1), 10, sid(5000)));
    assert_eq!(DEFAULT_GRAPH, u64::MAX, "默认图哨兵约定（ADR-A2）");
}

// 覆盖:页边界（恰满 GRAPH_RECORDS_PER_PAGE=127 条不多写空页 / 空索引 0 页 / 不存在图扫描为空）
#[test]
fn graph_pages_exact_full_and_empty() {
    let dir = tempfile::tempdir().unwrap();
    // 恰满一页：127 条 → write_gspo_pages 返回恰 1 页（不多写空尾页）
    let mut gx = GraphIndexes::default();
    for i in 0..GRAPH_RECORDS_PER_PAGE as u32 {
        gx.insert(gid(100), sid(i + 1), 10, sid(i + 5000));
    }
    let ps = PageStore::create_or_open(&dir.path().join("gspo_full.dat")).unwrap();
    let pages = gx.write_gspo_pages(&ps).unwrap();
    assert_eq!(pages, 1, "恰满 127 条 = 恰 1 页，不多写空页");
    ps.sync().unwrap();
    let loaded = GraphIndexes::load_gspo_pages(&ps, pages).unwrap();
    assert_eq!(
        gx.scan_graph(gid(100), None, None, None),
        loaded.scan_graph(gid(100), None, None, None),
        "恰满页 roundtrip 相等"
    );
    // 空索引：写 0 页 / load 0 页为空
    let empty = GraphIndexes::default();
    let ps2 = PageStore::create_or_open(&dir.path().join("gspo_empty.dat")).unwrap();
    assert_eq!(empty.write_gspo_pages(&ps2).unwrap(), 0, "空索引写 0 页");
    let loaded_empty = GraphIndexes::load_gspo_pages(&ps2, 0).unwrap();
    assert!(
        loaded_empty.scan_all_named(None, None, None).is_empty(),
        "load 0 页为空索引"
    );
    // 不存在的图：g 前缀 range 空集，返回空
    assert!(
        gx.scan_graph(gid(999), None, None, None).is_empty(),
        "不存在图 g999 返回空"
    );
}

// 覆盖:测试设计批 BL·其四 STO-104（scan_graph_iter 四臂对拍——惰性迭代版
// 与物化版输出序逐字相等；早停前缀 = 物化版前缀）
#[test]
fn sto104_scan_graph_iter_parity_four_arms() {
    type ScanCase = (u64, Option<u64>, Option<u32>, Option<u64>);
    let gx = sample();
    // 四臂路由 × 有/无后过滤全覆盖
    let cases: Vec<ScanCase> = vec![
        (gid(100), Some(sid(1)), None, None),     // GSPO (g,s) 前缀
        (gid(100), Some(sid(1)), Some(10), None), // (g,s,p) 前缀收窄
        (gid(100), Some(sid(1)), Some(10), Some(sid(1000))), // 全绑定
        (gid(100), None, None, Some(sid(1000))),  // GOSP (g,o) 前缀 + p 后过滤
        (gid(100), None, Some(10), None),         // GPSO (g,p) 谓语桶直达
        (gid(100), None, None, None),             // GSPO g 前缀全图 + p 后过滤
        (gid(999), None, None, None),             // 不存在图 = 空
    ];
    for (i, (g, s, p, o)) in cases.iter().enumerate() {
        let mat = gx.scan_graph(*g, *s, *p, *o);
        let laz: Vec<(u64, u32, u64)> = gx.scan_graph_iter(*g, *s, *p, *o).collect();
        assert_eq!(mat, laz, "case {i} 惰性版与物化版输出序逐字相等");
        // 早停前缀语义：iter.take(n) == 物化版前 n 条
        if !mat.is_empty() {
            let n = mat.len().min(2);
            let head: Vec<(u64, u32, u64)> = gx.scan_graph_iter(*g, *s, *p, *o).take(n).collect();
            assert_eq!(head, mat[..n], "case {i} 早停前缀与物化版前 {n} 条一致");
        }
    }
}
