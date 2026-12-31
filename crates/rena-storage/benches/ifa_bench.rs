//! 基准（P1 批 B T7）：3+ 跳深遍历 + 单边点查 + 写放大
//! - ifa_bfs_3hop / index_scan_3hop_baseline：合成链式图 1000 节点 3 跳 BFS
//!   （覆盖测试设计§2.5 STO-032：IFA 路径 vs 三索引全扫对照基线；TDB2 对标属 E2E-020 留批 I）
//! - edge_page_single_predicate_lookup / ifa_single_predicate_lookup：超点
//!   （度数 1000，5 谓语 × 200）单谓语点查（覆盖 STO-030：Edge Page 二分定位 vs
//!   IFA 内存 out 表范围扫）
//! - ifa_bulk_insert_1k：DiskDataset 批量插入 1k quad + 写放大登记
//!   （wal.log 字节数 vs 逻辑 1k×28B，沿用批 A T7 report_write_amplification 模式）
//!
//! 设计调整（相对子计划 T7 Step 1 原文）：装配路径方案 b 下 Edge Page 是 write-only
//! （查询统一走 IfaSnapshot 内存 out 表，vo_table 重载不存在，无可用 scan 入口），
//! 故单边点查基准用**独立路径** EdgePageStore（T3 API：create/insert_edge/flush/
//! scan_edges，VertexOffset 二分定位）对比 IfaIndex 内存 out 表（range_rec48 范围扫），
//! 量化"二分定位 + 只读目标页"与"内存全组范围扫"的差异。
//!
//! 运行：cargo bench -p rena-storage --bench ifa_bench -- --quick

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use rena_rdf::dict::make_term_id;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::ifa::edge_page::EdgePageStore;
use rena_storage::ifa::{Direction, IfaIndex};
use rena_storage::index::triple::TripleIndex;
use rena_storage::index::EdgeKey;
use rena_storage::{Dataset, DiskDataset, WriteTx};

/// 合成 TermId（type_tag=0 命名节点，ordinal 直编号；仅进 IFA/三索引/Edge Page 合成数据，
/// 不经字典编码，与字典 TermId 无交互）
fn sid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

/// 合成链式图：s0 -> s1 -> ... -> sN（每跳一条边，谓语 p=10）
/// 覆盖 STO-032 基准数据形态：链式图深遍历只触达 frontier 邻居
fn chain_graph(n: u32) -> (IfaIndex, TripleIndex) {
    let mut ifa = IfaIndex::default();
    let mut ix = TripleIndex::default();
    for i in 0..n {
        ifa.insert_out(sid(i), 10, sid(i + 1));
        ix.insert(sid(i), 10, sid(i + 1));
    }
    (ifa, ix)
}

/// 覆盖 STO-032：3 跳深遍历（IFA BFS vs 三索引全扫递归展开基线）
fn bench_ifa_bfs_3hop(c: &mut Criterion) {
    let (ifa, ix) = chain_graph(1000);
    c.bench_function("ifa_bfs_3hop", |b| {
        b.iter(|| {
            black_box(ifa.bfs_neighbors(black_box(sid(0)), 3, Some(10)));
        })
    });
    // 对照基线：三索引按 (s,p) 前缀扫递归展开 3 跳（无邻接表时每跳一次前缀扫）
    c.bench_function("index_scan_3hop_baseline", |b| {
        b.iter(|| {
            let mut frontier = vec![sid(0)];
            for _ in 0..3 {
                let mut next = Vec::new();
                for &f in &frontier {
                    for (_, _, o) in ix.scan(Some(f), Some(10), None) {
                        next.push(o);
                    }
                }
                frontier = next;
            }
            black_box(frontier);
        })
    });
}

/// 覆盖 STO-030：超点单谓语点查——独立路径 EdgePageStore（VertexOffset 二分定位
/// + 只读目标页/overflow 链）vs IfaIndex 内存 out 表（range_rec48 范围扫）。
///
/// 超点 s1：5 谓语 × 200 条边 = 度数 1000（远超 EDGE_PAGE_THRESHOLD 50）。
/// 附 scan_edges_counted 页数观测（println 登记台账"点查不退化"证据）
fn bench_edge_page_single_predicate(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = EdgePageStore::create(&dir.path().join("edge.dat")).unwrap();
    let mut ifa = IfaIndex::default();
    for pred in 0..5u32 {
        for i in 0..200u32 {
            let o = sid(100 + pred * 1000 + i);
            store
                .insert_edge(EdgeKey::new(sid(1), Direction::Out, pred, o, 0))
                .unwrap();
            ifa.insert_out(sid(1), pred, o);
        }
    }
    store.flush().unwrap();

    // 点查页数观测：200 条 × 34B = 6800B → 2 页数据（4KB 页 120 条/页），
    // 断言不全扫（台账"单边点查不退化"证据，对齐 tests/edge_page.rs STO-030 断言）
    let (_, pages) = store
        .scan_edges_counted(sid(1), Direction::Out, Some(3))
        .unwrap();
    println!("edge_page_single_predicate pages_visited={pages}（200 条/组，预期 ≤3 页）");

    c.bench_function("edge_page_single_predicate_lookup", |b| {
        b.iter(|| {
            black_box(
                store
                    .scan_edges(black_box(sid(1)), Direction::Out, black_box(Some(3)))
                    .unwrap(),
            );
        })
    });
    // 对照：IFA 内存 out 表单谓语范围扫（方案 b 装配路径的查询权威，同谓语过滤语义）
    c.bench_function("ifa_single_predicate_lookup", |b| {
        b.iter(|| {
            black_box(ifa.neighbors_out(black_box(sid(1)), black_box(Some(3))));
        })
    });
}

/// 逻辑记录定长：QuadRec = (g u64, s u64, p_ord u32, o u64) = 28B
const BULK_N: u32 = 1000;
const LOGICAL_BYTES: u64 = BULK_N as u64 * 28;

fn quad_at(i: u32) -> Quad {
    Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new(format!("http://b/s{}", i % 100))),
        p: NamedNode::new(format!("http://b/p{}", i % 10)),
        o: Term::NamedNode(NamedNode::new(format!("http://b/o{i}"))),
    }
}

/// 单事务批量插入 1k 并 commit（计时主体）
fn bulk_insert_once(ds: &DiskDataset) {
    let mut tx = ds.begin_write().unwrap();
    for i in 0..BULK_N {
        tx.insert(&quad_at(i)).unwrap();
    }
    tx.commit().unwrap();
}

/// 写放大登记：独立全新库，单事务 1k 后读 wal.log 字节数 vs 逻辑 1k×28B。
/// IFA 邻接维护不产生额外 WAL 记录（ADR-B3：commit_apply 内存维护，
/// Edge Page 序列化推迟到 checkpoint 影子写），预期与批 A 同量级
fn report_write_amplification() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    bulk_insert_once(&ds);
    let wal_bytes = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
    println!(
        "write_amplification: wal.log={wal_bytes}B logical={LOGICAL_BYTES}B ratio={:.2}x",
        wal_bytes as f64 / LOGICAL_BYTES as f64
    );
}

/// 批量插入基准（iter_batched 每次迭代全新库，避免幂等 false 污染计时——批 A T7 模式）
fn bench_ifa_bulk_insert(c: &mut Criterion) {
    // 写放大登记（先于计时基准，独立全新库一次测量）
    report_write_amplification();

    c.bench_function("ifa_bulk_insert_1k", |b| {
        b.iter_batched(
            || {
                let d = tempfile::tempdir().unwrap();
                // 先开库再移动 d（tuple 内联会先移 d 后借 d.path()，E0382）
                let ds = DiskDataset::open(d.path(), 1).unwrap();
                (d, ds)
            },
            |(_d, ds)| bulk_insert_once(black_box(&ds)),
            BatchSize::PerIteration,
        )
    });
}

criterion_group!(
    benches,
    bench_ifa_bfs_3hop,
    bench_edge_page_single_predicate,
    bench_ifa_bulk_insert
);
criterion_main!(benches);
