//! 批 BN（ADR-BN1）：MemoryDataset miss 模式扫描数量级锁。
//!
//! 背景（Oxigraph 对标 §3-1 误归因的证伪面）：对标报告将 rena-wasm 单发
//! 「双 miss 谓语查询 ~52s」归因为 MemoryDataset miss 路径退化。批 BN 深挖
//! 证伪：native MemoryDataset 双 miss 扫描 O(log n) 点查（µs 级），wasm 病态
//! 实为**首次装载税**（V8 memory.grow realloc+copy × dlmalloc 缺省 64KB
//! 细粒度堆增长 = 拷贝风暴，与查询形态无关——详见 wasm_alloc.rs 模块注）。
//! 本文件锁**存储侧 miss 扫描不退化**（s 绑定 miss = by_s 点查早退，不落入
//! 图段全迭代），防未来索引改动把 miss 形态推回全扫。
//!
//! 覆盖：
//! - **STO-111**：命中/单 miss/双 miss/三 miss 四形态扫描数量级锁（50k
//!   quads 装载后全形态毫秒内；数量级断言防 CI 抖动误报）+ 结果集形状锁
//!   （miss 恒空、命中非空）。
//! - **STO-112**：装载后重复 miss 扫描稳定性（第二次起零首查税——
//!   native 侧本无此税，锁「重复扫描不慢于首次 ×2」防缓存性回归）。
//!
//! wasm 分配器功能面锁在 src/wasm_alloc.rs 单测（STO-113，cfg wasm32，
//! 仅 wasm 构建编入）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::time::Instant;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// 50k quads：100 主语 × 50 谓语 × 10 宾语（字典序分散，模拟典型业务
/// 分片装载形态——多谓语共现）
fn load_50k() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for si in 0..100u32 {
        let s = Term::NamedNode(nn(&format!("https://example.org/s{si}")));
        for pi in 0..50u32 {
            let p = nn(&format!("https://example.org/p{pi}"));
            for oi in 0..10u32 {
                tx.insert(&Quad {
                    g: None,
                    s: s.clone(),
                    p: p.clone(),
                    o: lit(&format!("o{si}-{pi}-{oi}")),
                })
                .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    ds
}

/// 数量级上界（宽松 ×1000 余量：实测全部 µs 级）——CI 抖动安全
const SCAN_BUDGET_MS: u64 = 200;

/// STO-111：四形态扫描数量级 + 形状锁——s 绑定 miss 必须 O(log n) 点查
/// 早退（批 L T2 ADR-L1 方案 A 语义），不得退化为图段全迭代
#[test]
fn sto111_miss_pattern_scan_magnitude() {
    let ds = load_50k();
    let g = ds.default_graph().unwrap();
    let hit_s = Term::NamedNode(nn("https://example.org/s42"));
    let miss_s = Term::NamedNode(nn("https://example.org/nope-s"));
    let miss_p = nn("https://example.org/nope-p");
    let miss_o = lit("nope-o");

    // 命中：s 绑定（500 行）
    let t = Instant::now();
    let rows: Vec<_> = g.quads(Some(&hit_s), None, None).collect();
    let hit_ms = t.elapsed().as_millis();
    assert_eq!(rows.len(), 500, "s 命中段 = 50 谓语 × 10 宾语");
    assert!(
        t.elapsed().as_millis() < SCAN_BUDGET_MS as u128,
        "命中扫描 {hit_ms}ms"
    );

    // 单 miss：s 命中 + p miss（O(log) 双层点查早退）
    let t = Instant::now();
    let rows: Vec<_> = g.quads(Some(&hit_s), Some(&miss_p), None).collect();
    assert!(rows.is_empty(), "s 命中 + p miss 恒空");
    assert!(
        t.elapsed().as_millis() < SCAN_BUDGET_MS as u128,
        "单 miss（s 命中 p miss）{}ms",
        t.elapsed().as_millis()
    );

    // 单 miss：s miss + p 自由（by_s 点查早退——不得落入全迭代）
    let t = Instant::now();
    let rows: Vec<_> = g.quads(Some(&miss_s), None, None).collect();
    assert!(rows.is_empty(), "s miss 恒空");
    assert!(
        t.elapsed().as_millis() < SCAN_BUDGET_MS as u128,
        "单 miss（s miss p 自由）{}ms",
        t.elapsed().as_millis()
    );

    // 双 miss：s miss + p miss（对标报告「病态」形态——同为点查早退）
    let t = Instant::now();
    let rows: Vec<_> = g.quads(Some(&miss_s), Some(&miss_p), None).collect();
    assert!(rows.is_empty(), "双 miss 恒空");
    assert!(
        t.elapsed().as_millis() < SCAN_BUDGET_MS as u128,
        "双 miss（s miss + p miss）{}ms",
        t.elapsed().as_millis()
    );

    // 三 miss：s/p/o 全 miss（contains 路径同型）
    let t = Instant::now();
    let rows: Vec<_> = g
        .quads(Some(&miss_s), Some(&miss_p), Some(&miss_o))
        .collect();
    assert!(rows.is_empty(), "三 miss 恒空");
    assert!(
        t.elapsed().as_millis() < SCAN_BUDGET_MS as u128,
        "三 miss {}ms",
        t.elapsed().as_millis()
    );
}

/// STO-112：重复 miss 扫描稳定性——第二次同型扫描不慢于首次的 2×
/// （防引入随扫描次数累积的缓存性/泄漏性回归）
#[test]
fn sto112_miss_scan_repeat_stability() {
    let ds = load_50k();
    let g = ds.default_graph().unwrap();
    let miss_s = Term::NamedNode(nn("https://example.org/nope"));
    let miss_p = nn("https://example.org/nope-p");
    let t1 = Instant::now();
    assert!(g.quads(Some(&miss_s), Some(&miss_p), None).next().is_none());
    let d1 = t1.elapsed();
    let t2 = Instant::now();
    assert!(g.quads(Some(&miss_s), Some(&miss_p), None).next().is_none());
    let d2 = t2.elapsed();
    // 数量级比较（µs 级抖动下 2× 界宽松；两值均远低于 SCAN_BUDGET_MS）
    assert!(
        d2.as_micros() <= (d1.as_micros() * 2).max(500),
        "重复 miss 扫描不劣化：首 {:?} vs 次 {:?}",
        d1,
        d2
    );
}
