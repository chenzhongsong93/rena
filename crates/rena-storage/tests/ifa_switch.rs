//! IFA↔Edge Page 阈值切换测试（批 B T4）：50/51 切换 + 切换前后等价 + 单向迁移 + 原子无中间态
//! 覆盖测试设计§2.5 STO-031
//!
//! T6 方案 b 适配：稠密节点边保留在内存 out 表（neighbors_out 统一内存路径），
//! dense_nodes 仅"已落盘 Edge Page"标记——is_edge_page / 邻居结果断言不变，
//! 不再断言"边从 IFA 链表移除"

use rena_rdf::dict::make_term_id;
use rena_storage::ifa::IfaIndex;

fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

// 覆盖:测试设计§2.5 STO-031（50/51 阈值切换：度数 50 仍走 IFA，第 51 条触发切换 Edge Page）
#[test]
fn threshold_50_51_switch() {
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    // 插入 50 条出边（度数 = 50，不切换）
    for i in 0..50u32 {
        ifa.insert_out(sid(1), 10, sid(100 + i));
    }
    assert!(!ifa.is_edge_page(sid(1)), "度数 50 仍走 IFA 链表");
    assert_eq!(ifa.neighbors_out(sid(1), Some(10)).len(), 50);

    // 第 51 条触发切换（方案 b：标记 dense_nodes + 镜像落盘，边保留内存 out 表）
    ifa.insert_out(sid(1), 10, sid(150));
    assert!(ifa.is_edge_page(sid(1)), "度数 51 切换 Edge Page");
    assert_eq!(
        ifa.neighbors_out(sid(1), Some(10)).len(),
        51,
        "切换后查询结果不变"
    );
}

// 覆盖:测试设计§2.5 STO-031（切换前后查询结果等价：邻域结果与三索引扫描互等）
#[test]
fn switch_before_after_equivalent() {
    use rena_storage::index::triple::TripleIndex;
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    let mut ix = TripleIndex::default();

    // 插入 60 条（触发切换）
    for i in 0..60u32 {
        ifa.insert_out(sid(1), 10, sid(100 + i));
        ix.insert(sid(1), 10, sid(100 + i));
    }
    // 切换后 IFA 邻域 == 三索引扫描
    let from_ifa: std::collections::BTreeSet<_> =
        ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    let from_index: std::collections::BTreeSet<_> = ix
        .scan(Some(sid(1)), Some(10), None)
        .into_iter()
        .map(|(_, _, o)| o)
        .collect();
    assert_eq!(
        from_ifa, from_index,
        "切换后 IFA(Edge Page) 与三索引结果等价"
    );

    // 切换后继续插入
    ifa.insert_out(sid(1), 10, sid(200));
    ix.insert(sid(1), 10, sid(200));
    let from_ifa2: std::collections::BTreeSet<_> =
        ifa.neighbors_out(sid(1), Some(10)).into_iter().collect();
    let from_index2: std::collections::BTreeSet<_> = ix
        .scan(Some(sid(1)), Some(10), None)
        .into_iter()
        .map(|(_, _, o)| o)
        .collect();
    assert_eq!(from_ifa2, from_index2, "切换后继续插入仍等价");
}

// 覆盖:测试设计§2.5 STO-031（切换后删除：Edge Page 删除维护一致，度数降回不反向迁移）
#[test]
fn switch_then_remove_no_reverse_migration() {
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    for i in 0..60u32 {
        ifa.insert_out(sid(1), 10, sid(100 + i));
    }
    assert!(ifa.is_edge_page(sid(1)));
    // 删除 10 条，度数降到 50 —— 不反向迁移（ADR-B 裁决：只做单向迁移）
    for i in 0..10u32 {
        ifa.remove_out(sid(1), 10, sid(100 + i));
    }
    assert!(ifa.is_edge_page(sid(1)), "降度不反向迁移（v1 只做单向）");
    assert_eq!(
        ifa.neighbors_out(sid(1), Some(10)).len(),
        50,
        "删除后结果一致"
    );
}

// 覆盖:测试设计§2.5 STO-031（MVCC 不见中间态：切换在 commit_apply 内完成，读者见旧或新）
#[test]
fn switch_atomic_no_intermediate_state() {
    // 本测试在 T6 Snapshot 集成后完整验证（tests/ifa_recovery.rs 的
    // edge_page_switch_survives_reopen / ifa_snapshot_isolation）；此处验证 IfaIndex 层面
    // 切换的原子性：迁移是一次性操作（方案 b：标记 + 镜像落盘，边不从 out 移除），
    // 不存在"部分边在 IFA 部分在 Edge Page"的中间态
    let dir = tempfile::tempdir().unwrap();
    let mut ifa = IfaIndex::open_with_edge_page(dir.path()).unwrap();
    for i in 0..55u32 {
        ifa.insert_out(sid(1), 10, sid(100 + i));
    }
    // 切换完成后：dense 标记就位，全部 55 条边经统一内存路径可查（方案 b）
    assert!(ifa.is_edge_page(sid(1)));
    assert_eq!(
        ifa.neighbors_out(sid(1), Some(10)).len(),
        55,
        "无中间态：全部边可查"
    );
}
