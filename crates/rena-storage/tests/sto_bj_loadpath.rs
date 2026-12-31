//! 批 BJ（ADR-BJ1，R1 装载写路径超线性）：装载热路径回归锁。
//!
//! 根因链（基准工单 R1，~O(n^1.9) 超线性）：
//! GSP POST 成功码判定物化整图并逐条 decode × decode 脏槽覆盖层 O(脏槽数)
//! 线性扫 × 生产路径无 checkpoint（脏槽随新 term 无界增长）= O(n²)。
//! 本批修复三件：①graph_nonempty 快探针（O(log n)，不物化不 decode）；
//! ②dirty_slots Vec→HashMap（覆盖层查找 O(1)）；③NodeStore 槽位页读缓存。
//!
//! 覆盖：
//! - **STO-104**：大脏槽数（不 checkpoint）下 decode roundtrip 全量正确——
//!   索引化改造的正确性面（HashMap 覆盖语义 = 旧 Vec 最后一条写入）。
//! - **STO-105**：graph_nonempty 三态语义（未登记图 false / 有记录 true /
//!   清空后 false）+ DiskGraph/MemoryGraph 双引擎一致性。
//! - **STO-106**：flush（checkpoint）后 decode 走页缓存路径 roundtrip +
//!   重开（drop 全内存态）后仍正确——页缓存失效/重建面。
//! - **STO-107**（#[ignore]，release 规模锚）：5 万 term 不 checkpoint 下
//!   逐条 decode 的墙钟上界——防覆盖层退化回线性扫的性能回归锚
//!   （debug 构建太慢故 ignore；`cargo test --release -- --ignored` 跑）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rena-bj-r1-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// STO-104：3 万新 term 不 checkpoint（全部驻留脏槽覆盖层）→ 逐条
/// decode_to_term roundtrip 全量正确。30k 规模在旧 Vec 线性扫下为
/// ~4.5 亿 comparisons（分钟级），HashMap 下毫秒级——同时锁正确性。
#[test]
fn sto104_dirty_overlay_decode_roundtrip_large() {
    let dir = temp_dir("dirty");
    let ds = DiskDataset::open(&dir, 1).unwrap();
    let n = 30_000u64;
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..n {
            let q = Quad::triple(
                Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{i}"))),
                NamedNode::new("https://ex.dev/p"),
                Term::Literal(Literal {
                    lexical: format!("值-{i}-载荷"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    } // 无 checkpoint：脏槽 = 全部新 term（模拟生产装载中段态）
    let g = ds.default_graph().unwrap();
    let mut count = 0u64;
    for q in g.quads(None, None, None) {
        let Term::NamedNode(ref s) = q.s else {
            panic!("s 非 IRI")
        };
        let idx: u64 = s.0.rsplit_once('s').unwrap().1.parse().unwrap();
        assert_eq!(
            q.o,
            Term::Literal(Literal {
                lexical: format!("值-{idx}-载荷"),
                datatype: None,
                lang: None,
                dir: None,
            }),
            "decode roundtrip 值错位（覆盖层语义回归）"
        );
        count += 1;
    }
    assert_eq!(count, n, "decode 全量行数");
    let _ = std::fs::remove_dir_all(&dir);
}

/// STO-105：graph_nonempty 三态（未登记 → Some(false)；有记录 → Some(true)；
/// 清空 → Some(false)），Disk/Memory 双引擎一致。
#[test]
fn sto105_graph_nonempty_semantics() {
    let g1 = NamedNode::new("urn:g1");
    let mk_quad = |i: u64| Quad {
        g: Some(g1.clone()),
        s: Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{i}"))),
        p: NamedNode::new("https://ex.dev/p"),
        o: Term::NamedNode(NamedNode::new(format!("https://ex.dev/o{i}"))),
    };
    let absent = NamedNode::new("urn:absent");

    // disk 引擎
    let dir = temp_dir("nonempty-disk");
    let ds = DiskDataset::open(&dir, 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&mk_quad(1)).unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.graph_nonempty(&absent), Some(false), "disk 未登记图");
    assert_eq!(g.graph_nonempty(&g1), Some(true), "disk 有记录图");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&mk_quad(1)).unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.graph_nonempty(&g1), Some(false), "disk 清空后图");
    let _ = std::fs::remove_dir_all(&dir);

    // memory 引擎
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&mk_quad(1)).unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.graph_nonempty(&absent), Some(false), "mem 未登记图");
    assert_eq!(g.graph_nonempty(&g1), Some(true), "mem 有记录图");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&mk_quad(1)).unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.graph_nonempty(&g1), Some(false), "mem 清空后图");
}

/// STO-106：checkpoint（flush 落盘 + 页缓存失效）后 decode 正确 +
/// drop 后重开（全内存态清零，走磁盘加载路径）仍正确。
#[test]
fn sto106_flush_page_cache_and_reopen() {
    let dir = temp_dir("flush");
    let n = 5_000u64;
    {
        let ds = DiskDataset::open(&dir, 1).unwrap();
        {
            let mut tx = ds.begin_write().unwrap();
            for i in 0..n {
                tx.insert(&Quad::triple(
                    Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{i}"))),
                    NamedNode::new("https://ex.dev/p"),
                    Term::Literal(Literal {
                        lexical: format!("v{i}"),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap(); // flush：脏槽落盘 + 页缓存整体失效
                                  // flush 后即时 decode（缓存重建路径）
        let g = ds.default_graph().unwrap();
        assert_eq!(g.quads(None, None, None).count() as u64, n, "flush 后行数");
    }
    // 重开：全内存态清零，走 superblock/页加载路径
    let ds2 = DiskDataset::open(&dir, 1).unwrap();
    let g2 = ds2.default_graph().unwrap();
    assert_eq!(g2.quads(None, None, None).count() as u64, n, "重开后行数");
    // 抽样 decode 值正确
    for i in [0u64, 1, n / 2, n - 1] {
        let hit = g2
            .quads(
                Some(&Term::NamedNode(NamedNode::new(format!(
                    "https://ex.dev/s{i}"
                )))),
                None,
                None,
            )
            .next()
            .unwrap_or_else(|| panic!("s{i} 缺席"));
        assert!(matches!(hit.o, Term::Literal(ref l) if l.lexical == format!("v{i}")));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// STO-107（#[ignore] release 锄）：5 万 term 不 checkpoint 下逐条 decode
/// 墙钟上界 2s（release）。旧 Vec 线性扫形态下同负载 ~25 亿 comparisons
/// （分钟级）——防性能回归的量化锚（CI debug 构建不跑，收官/复评时 release 跑）。
#[test]
#[ignore = "release 规模性能锚（STO-107）：debug 构建太慢，--release -- --ignored 跑"]
fn sto107_dirty_overlay_decode_perf_anchor() {
    let dir = temp_dir("perf");
    let ds = DiskDataset::open(&dir, 1).unwrap();
    let n = 50_000u64;
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..n {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{i}"))),
                NamedNode::new("https://ex.dev/p"),
                Term::Literal(Literal {
                    lexical: format!("v{i}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let t0 = std::time::Instant::now();
    let count = g.quads(None, None, None).count() as u64;
    let el = t0.elapsed();
    assert_eq!(count, n);
    assert!(
        el.as_secs_f64() < 2.0,
        "大脏槽 decode 超性能锚：{el:?}（覆盖层回退线性扫？）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// STO-108（批 BJ·R4）：动态库元数据 roundtrip——persist_dynamic_meta →
/// read_dynamic_meta（union 恢复）+ persist_deleted 墓碑（重启扫描跳过依据）。
#[test]
fn sto108_dynamic_meta_roundtrip() {
    let dir = temp_dir("meta");
    let ds = DiskDataset::open(&dir, 1).unwrap();
    assert_eq!(ds.read_dynamic_meta(), None, "未写元数据时 None");
    ds.persist_dynamic_meta(true);
    assert_eq!(
        ds.read_dynamic_meta(),
        Some((true, false)),
        "union=true 落盘回读"
    );
    ds.persist_dynamic_meta(false);
    assert_eq!(
        ds.read_dynamic_meta(),
        Some((false, false)),
        "覆写 union=false"
    );
    ds.persist_deleted();
    assert_eq!(
        ds.read_dynamic_meta(),
        Some((false, true)),
        "删除墓碑覆写（deleted=true）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// STO-109（批 BJ·R4）：checkpoint_hint 透传——superblock 代际推进 +
/// WAL 截断（重启回放量归零面的存储侧锚）。
#[test]
fn sto109_checkpoint_hint_advances_generation() {
    let dir = temp_dir("ckhint");
    let ds = DiskDataset::open(&dir, 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://ex.dev/s")),
            NamedNode::new("https://ex.dev/p"),
            Term::NamedNode(NamedNode::new("https://ex.dev/o")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let (gen0, _) = ds.debug_superblock_state();
    ds.checkpoint_hint().expect("checkpoint_hint 应成功");
    let (gen1, _) = ds.debug_superblock_state();
    assert!(
        gen1 > gen0,
        "checkpoint 后 superblock 代际推进（{gen0}→{gen1}）"
    );
    // checkpoint 后重开：无 WAL 回放（txns=0 的行为面——直接可查）
    drop(ds);
    let ds2 = DiskDataset::open(&dir, 1).unwrap();
    let g = ds2.default_graph().unwrap();
    assert_eq!(g.quads(None, None, None).count(), 1, "重开后数据完整");
    let _ = std::fs::remove_dir_all(&dir);
}

/// STO-110（批 BJ 报告轮 P0 修复）：named_graphs 增量图集——序一致 +
/// 「清空即消失」+ 图 id 集与 gspo 实况恒等（含删除重建往返）。
/// 修复动因：旧实现 O(总记录) 全扫在 exec 装配点每查询调用，10M 档
/// 实测 165ms/查询的隐藏线性税（点查询 187ms 中占 165ms）。
#[test]
fn sto110_named_graphs_incremental_set() {
    use rena_storage::index::graph::GraphIndexes;
    let mut gx = GraphIndexes::default();
    // 三图各若干条
    gx.insert(30, 1, 7, 100);
    gx.insert(10, 1, 7, 100);
    gx.insert(10, 2, 7, 101);
    gx.insert(20, 1, 7, 100);
    assert_eq!(
        gx.named_graphs(),
        vec![10, 20, 30],
        "升序枚举（序 = 旧全扫去重序）"
    );
    // 图 20 清空即消失
    assert!(gx.remove(20, 1, 7, 100));
    assert_eq!(gx.named_graphs(), vec![10, 30], "清空图从枚举消失");
    // 图 20 重插回（删除重建往返——图集同步恢复）
    gx.insert(20, 5, 7, 100);
    assert_eq!(gx.named_graphs(), vec![10, 20, 30], "重建图回到枚举");
    // 图 10 部分删除不消失
    assert!(gx.remove(10, 1, 7, 100));
    assert_eq!(gx.named_graphs(), vec![10, 20, 30], "部分删除图保留");
}
