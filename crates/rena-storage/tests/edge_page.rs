//! Edge Page 测试（批 B T3）：34B 记录布局 + VertexOffset 二分定位 + overflow 链
//! 覆盖测试设计§2.5 STO-028 ~ STO-030

use rena_rdf::dict::make_term_id;
use rena_storage::ifa::edge_page::EdgePageStore;
use rena_storage::index::{Direction as Dir, EdgeKey, EdgeRec};

fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

// 覆盖:测试设计§2.5 STO-028（Edge Page 34B 布局：EdgeKey 26B + propPtr 8B）
#[test]
fn edge_record_34b_layout() {
    let key = EdgeKey::new(sid(1), Dir::Out, 10, sid(100), 0);
    let rec = EdgeRec::new(key, 0);
    assert_eq!(std::mem::size_of::<EdgeRec>(), 34, "Edge 记录 34B");
    let bytes = rec.to_bytes();
    assert_eq!(bytes.len(), 34);
    let back = EdgeRec::from_bytes(&bytes);
    assert_eq!(back, rec);
    // 钉死大端线路布局（防 new()/访问器对称改成小端或调换字段序导致排序静默崩坏）
    let bytes = rec.to_bytes();
    assert_eq!(&bytes[0..8], &sid(1).to_be_bytes(), "subject 大端在 [0..8]");
    assert_eq!(bytes[8], 0, "direction Out=0 在 [8]");
    assert_eq!(
        &bytes[9..13],
        &10u32.to_be_bytes(),
        "predicateIdx 大端在 [9..13]"
    );
    assert_eq!(
        &bytes[13..21],
        &sid(100).to_be_bytes(),
        "object 大端在 [13..21]"
    );
    // In 方向字节值钉住（5 测试全用 Out，In 从未被钉）
    let key_in = EdgeKey::new(sid(1), Dir::In, 10, sid(100), 0);
    let bytes_in = EdgeRec::new(key_in, 0).to_bytes();
    assert_eq!(bytes_in[8], 1, "direction In=1 在 [8]");
}

// 覆盖:测试设计§2.5 STO-029（VertexOffset 二分定位：按 subject+direction+predicate 范围查找）
#[test]
fn vertex_offset_binary_search() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = EdgePageStore::create(&dir.path().join("edge.dat")).unwrap();
    for i in 0..30u32 {
        store
            .insert_edge(EdgeKey::new(sid(1), Dir::Out, 10, sid(100 + i), i))
            .unwrap();
    }
    for i in 0..30u32 {
        store
            .insert_edge(EdgeKey::new(sid(1), Dir::Out, 11, sid(200 + i), i))
            .unwrap();
    }
    store.flush().unwrap();

    let edges_p10 = store.scan_edges(sid(1), Dir::Out, Some(10)).unwrap();
    assert_eq!(edges_p10.len(), 30, "VertexOffset 二分定位 p10 范围精确");
    let edges_p11 = store.scan_edges(sid(1), Dir::Out, Some(11)).unwrap();
    assert_eq!(edges_p11.len(), 30, "p11 范围精确");
    let edges_all = store.scan_edges(sid(1), Dir::Out, None).unwrap();
    assert_eq!(edges_all.len(), 60, "全谓语范围");
}

// 覆盖:测试设计§2.5 STO-030（overflow 链：单节点边数超单页容量时链式扩展）
#[test]
fn edge_page_overflow_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = EdgePageStore::create(&dir.path().join("edge.dat")).unwrap();
    // 4KB 页 = (4096-16)/34 = 120 条边/页；插入 300 条触发 overflow
    for i in 0..300u32 {
        store
            .insert_edge(EdgeKey::new(sid(1), Dir::Out, i % 5, sid(1000 + i), i))
            .unwrap();
    }
    store.flush().unwrap();
    let all = store.scan_edges(sid(1), Dir::Out, None).unwrap();
    assert_eq!(all.len(), 300, "overflow 链不丢边");
}

// 覆盖:测试设计§2.5 STO-030（overflow 链：单组跨页——同 (s,dir,pred) 组超单页容量沿连续页续读）
// 补充用例：上面两例的组均 ≤60 条（单页 120 条）不触发"组内跨页"，此处 250 条同组跨 3 页
#[test]
fn edge_page_single_group_spans_pages() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = EdgePageStore::create(&dir.path().join("edge.dat")).unwrap();
    for i in 0..250u32 {
        store
            .insert_edge(EdgeKey::new(sid(1), Dir::Out, 10, sid(1000 + i), i))
            .unwrap();
    }
    store.flush().unwrap();
    let (edges, pages_visited) = store
        .scan_edges_counted(sid(1), Dir::Out, Some(10))
        .unwrap();
    assert_eq!(edges.len(), 250, "单组跨页不丢边");
    assert_eq!(pages_visited, 3, "250 条 = 120+120+10，跨 3 页沿链续读");
    // 组内顺序保持 EdgeKey 序（object 递增）
    assert_eq!(edges[0].key().object(), sid(1000));
    assert_eq!(edges[249].key().object(), sid(1249));
}

// 覆盖:测试设计§2.5 STO-030（单边点查不退化：Edge Page 二分 vs IFA 链表遍历）
#[test]
fn edge_page_single_predicate_no_degradation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = EdgePageStore::create(&dir.path().join("edge.dat")).unwrap();
    for pred in 0..5u32 {
        for i in 0..60u32 {
            store
                .insert_edge(EdgeKey::new(
                    sid(1),
                    Dir::Out,
                    pred,
                    sid(pred * 1000 + i),
                    i,
                ))
                .unwrap();
        }
    }
    store.flush().unwrap();
    let p3_edges = store.scan_edges(sid(1), Dir::Out, Some(3)).unwrap();
    assert_eq!(p3_edges.len(), 60, "单边点查只返回该谓语的边");
    let (edges, pages_visited) = store.scan_edges_counted(sid(1), Dir::Out, Some(3)).unwrap();
    assert_eq!(edges.len(), 60);
    assert!(
        pages_visited <= 3,
        "单边点查只访问目标页 + overflow，不全扫"
    );
}
