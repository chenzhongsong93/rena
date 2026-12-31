//! 深遍历算子测试（批 B T5）：3+ 跳 BFS 邻域展开 + 三索引等价 + 超点 Edge Page 路径 + 谓语过滤
//! 覆盖测试设计§2.5 STO-032

use rena_rdf::dict::make_term_id;
use rena_storage::ifa::IfaIndex;

fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

// 覆盖:测试设计§2.5 STO-032（3 跳深遍历：BFS 邻域展开正确）
#[test]
fn bfs_3hop_neighborhood() {
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    // 链式图：s1 -> s2 -> s3 -> s4（每跳一条边）
    ifa.insert_out(sid(1), 10, sid(2));
    ifa.insert_out(sid(2), 10, sid(3));
    ifa.insert_out(sid(3), 10, sid(4));

    let hops3 = ifa.bfs_neighbors(sid(1), 3, None);
    assert!(hops3.contains(&sid(2)), "1 跳可达 s2");
    assert!(hops3.contains(&sid(3)), "2 跳可达 s3");
    assert!(hops3.contains(&sid(4)), "3 跳可达 s4");
    assert!(!hops3.contains(&sid(1)), "不含起点");
}

// 覆盖:测试设计§2.5 STO-032（深遍历与三索引全扫等价：IFA 路径只触达 frontier 邻居，不全扫）
#[test]
fn traversal_equivalent_to_index_scan() {
    use rena_storage::index::triple::TripleIndex;
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    let mut ix = TripleIndex::default();
    // 菱形图：s1->s2, s1->s3, s2->s4, s3->s4
    for (s, p, o) in [(1u32, 10u32, 2u32), (1, 10, 3), (2, 10, 4), (3, 10, 4)] {
        ifa.insert_out(sid(s), p, sid(o));
        ix.insert(sid(s), p, sid(o));
    }
    // 2 跳 BFS 从 s1
    let bfs2: std::collections::BTreeSet<u64> =
        ifa.bfs_neighbors(sid(1), 2, None).into_iter().collect();
    // 三索引全扫 + 递归展开（对照基线）
    let mut frontier = vec![sid(1)];
    let mut visited = std::collections::BTreeSet::new();
    for _ in 0..2 {
        let mut next = Vec::new();
        for &f in &frontier {
            for (_, _, o) in ix.scan(Some(f), Some(10), None) {
                if !visited.contains(&o) && o != sid(1) {
                    visited.insert(o);
                    next.push(o);
                }
            }
        }
        frontier = next;
    }
    assert_eq!(bfs2, visited, "IFA BFS 2 跳 == 三索引递归展开");
}

// 覆盖:测试设计§2.5 STO-032（超点深遍历：度数 >50 节点的 3 跳遍历走 Edge Page 不退化）
#[test]
fn dense_node_3hop_via_edge_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    // s1 有 60 条出边（触发 Edge Page），每个出边节点再各有 2 条出边
    for i in 0..60u32 {
        ifa.insert_out(sid(1), 10, sid(100 + i));
        ifa.insert_out(sid(100 + i), 10, sid(200 + i));
        ifa.insert_out(sid(100 + i), 10, sid(260 + i));
    }
    let hops2 = ifa.bfs_neighbors(sid(1), 2, None);
    // 1 跳：60 个节点；2 跳：120 个节点
    assert!(
        hops2
            .iter()
            .filter(|&&n| (100..160).contains(&(n as u32)))
            .count()
            == 60,
        "1 跳 60 个"
    );
    assert!(
        hops2
            .iter()
            .filter(|&&n| (200..320).contains(&(n as u32)))
            .count()
            == 120,
        "2 跳 120 个"
    );
}

// 覆盖:测试设计§2.5 STO-032（按谓语过滤的深遍历：只沿指定谓语扩展）
#[test]
fn bfs_filtered_by_predicate() {
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    ifa.insert_out(sid(1), 10, sid(2));
    ifa.insert_out(sid(1), 11, sid(3));
    ifa.insert_out(sid(2), 10, sid(4));
    ifa.insert_out(sid(2), 11, sid(5));

    // 只沿 p10 扩展：s1 -> s2 -> s4
    let hops2_p10 = ifa.bfs_neighbors(sid(1), 2, Some(10));
    assert!(hops2_p10.contains(&sid(2)));
    assert!(hops2_p10.contains(&sid(4)));
    assert!(!hops2_p10.contains(&sid(3)), "p11 路径不走");
    assert!(!hops2_p10.contains(&sid(5)), "p11 路径不走");
}
