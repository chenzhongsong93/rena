//! 基准（P1 批 A T7，PoC #11 写放大量化登记）：
//! - bulk_insert_10k_single_tx：10k quad（s 1000 模、p 10 模、o 唯一）单事务 insert+commit
//!   （iter_batched：建库/开库在 setup 不计时，每次迭代全新库避免幂等 false 污染计时）
//! - point_lookup_s_bound：default_graph().quads(Some(s42),None,None) 点查（S 绑定前缀扫）
//! - 写放大登记：单事务 10k quad 后 wal.log 字节数 vs 逻辑 10k×28B（QuadRec 定长记录），
//!   println 实测比率供交接登记
//!
//! 运行：cargo bench -p rena-storage -- --quick

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, WriteTx};

const N: u32 = 10_000;
/// 逻辑记录定长：QuadRec = (g u64, s u64, p_ord u32, o u64) = 28B
const LOGICAL_BYTES: u64 = N as u64 * 28;

fn quad_at(i: u32) -> Quad {
    Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new(format!("http://b/s{}", i % 1000))),
        p: NamedNode::new(format!("http://b/p{}", i % 10)),
        o: Term::NamedNode(NamedNode::new(format!("http://b/o{i}"))),
    }
}

/// 单事务批量插入 10k 并 commit（计时主体）
fn bulk_insert_once(ds: &DiskDataset) {
    let mut tx = ds.begin_write().unwrap();
    for i in 0..N {
        tx.insert(&quad_at(i)).unwrap();
    }
    tx.commit().unwrap();
}

/// 写放大登记：独立全新库，单事务 10k 后读 wal.log 字节数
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

fn bench_bulk_insert_and_point_lookup(c: &mut Criterion) {
    // 写放大登记（先于计时基准，独立全新库一次测量）
    report_write_amplification();

    // 点查基线库：开库 + 灌入 10k（setup 不计时）
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    bulk_insert_once(&ds);

    c.bench_function("bulk_insert_10k_single_tx", |b| {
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

    c.bench_function("point_lookup_s_bound", |b| {
        let s = Term::NamedNode(NamedNode::new("http://b/s42"));
        b.iter(|| {
            let g = ds.default_graph().unwrap();
            black_box(g.quads(Some(black_box(&s)), None, None).count());
        })
    });
}

criterion_group!(benches, bench_bulk_insert_and_point_lookup);
criterion_main!(benches);
