//! 批 AH（向量·其二：HNSW 近似 kNN，ADR-AH1~AH3）行为锁。
//!
//! 对照锚 = 批 AD 精确 kNN（O(N·dim) 暴力扫描）——本文件内朴素 brute_topk
//! 全量扫描对拍；召回矩阵**预注册**：N ∈ {1_000, 10_000} × dim ∈ {8, 64}
//! × k=10，目标 recall@10 ≥ 0.98（实测值登记台账 batchAH-hnsw.md——若某格
//! 未达须如实记录调参过程，不许虚报）。数据 = SplitMix64 固定种子均匀
//! [-1,1) 随机向量（确定性军规：禁依赖墙钟）。STO-092 起。

use rena_storage::hnsw::{HnswIndex, HnswParams, SplitMix64, RENA_EMBEDDING};
use std::collections::HashSet;

/// 均匀 [-1,1) 随机向量集（固定种子确定性）
fn gen_vectors(n: usize, dim: usize, seed: u64) -> Vec<Vec<f64>> {
    let mut rng = SplitMix64::new(seed);
    (0..n)
        .map(|_| {
            (0..dim)
                .map(|_| rng.next_u64() as f64 / u64::MAX as f64 * 2.0 - 1.0)
                .collect()
        })
        .collect()
}

/// 欧氏距离平方（与 HnswIndex 内部比较同口径）
fn dist2(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// 对拍基准：朴素全量扫描 top-k（批 AD 精确路径同算法，正确性单源）
fn brute_topk(vectors: &[Vec<f64>], q: &[f64], k: usize) -> Vec<usize> {
    let mut ids: Vec<(usize, f64)> = vectors
        .iter()
        .enumerate()
        .map(|(i, v)| (i, dist2(v, q)))
        .collect();
    ids.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    ids.truncate(k);
    ids.into_iter().map(|(i, _)| i).collect()
}

/// recall@k = |ann ∩ exact| / k
fn recall_at_k(ann: &[usize], exact: &[usize]) -> f64 {
    let set: HashSet<usize> = ann.iter().copied().collect();
    exact.iter().filter(|e| set.contains(*e)).count() as f64 / exact.len() as f64
}

/// 建索引（缺省参数 + usize payload，插入序 = id 序——确定性）
fn build_index(vectors: &[Vec<f64>]) -> HnswIndex<usize> {
    let mut idx = HnswIndex::new(HnswParams::default());
    for (i, v) in vectors.iter().enumerate() {
        idx.insert(v.clone(), i);
    }
    idx
}

// 覆盖:测试设计批 AH 段 STO-092（建图确定性：同种子同插入序列 = 全结构相等）
#[test]
fn sto_ah_deterministic_build() {
    let vectors = gen_vectors(200, 8, 0x0092);
    let a = build_index(&vectors);
    let b = build_index(&vectors);
    assert_eq!(a, b, "同种子 + 同插入序列 ⇒ 逐字段相同索引（含 rng 终态）");
    assert_eq!(a.len(), 200);
    assert_eq!(a.alive_len(), 200);
    // 异种子：建图不 panic、查询返回合法子集（结构差异不锁——同构概率非零，
    // 只锁确定性正向面）
    let mut c = HnswIndex::new(HnswParams {
        seed: 0xDEAD_BEEF,
        ..HnswParams::default()
    });
    for (i, v) in vectors.iter().enumerate() {
        c.insert(v.clone(), i);
    }
    let hits = c.search(&vectors[0], 10);
    assert_eq!(hits.len(), 10, "异种子查询正常返回 top-k");
    assert_eq!(*hits[0].0, 0, "查询向量 = 自身数据点 ⇒ top-1 距离 0");
    // 承载谓语常量单源锁（查询面 rena-sparql 引用此值——批 AD 对齐）
    assert_eq!(RENA_EMBEDDING, "https://rena.dev/ns#embedding");
}

// 覆盖:测试设计批 AH 段 STO-093（小规模精确对拍：ef ≥ N 全探索 = 与暴力
// 全量扫描逐字等值）
#[test]
fn sto_ah_small_exact_parity() {
    let vectors = gen_vectors(60, 4, 0x0093);
    let idx = build_index(&vectors);
    let queries = gen_vectors(6, 4, 0x93_00);
    for q in &queries {
        // ef = N：候选集宽度覆盖全图可达点——近似路径退化为精确
        let ann = idx.search_with_ef(q, 5, 60);
        let exact = brute_topk(&vectors, q, 5);
        assert_eq!(ann.len(), exact.len(), "k=5 行数一致");
        for ((payload, dist), &eid) in ann.iter().zip(exact.iter()) {
            assert_eq!(**payload, eid, "ef=N 全探索 = 暴力对拍逐位一致");
            let want = dist2(&vectors[eid], q).sqrt();
            assert!(
                (dist - want).abs() < 1e-12,
                "距离逐字一致：{dist} vs {want}"
            );
        }
    }
}

// 覆盖:测试设计批 AH 段 STO-094（召回矩阵：N × dim 预注册四格，k=10，
// recall ≥ 0.98——实测值入台账；每格独立测试函数 = CI 并行省墙钟）
/// 单格召回：5 查询点平均 recall@10（打印实测值——`--nocapture` 复现台账数字）
fn recall_cell(n: usize, dim: usize) -> f64 {
    let vectors = gen_vectors(n, dim, 0x0094_0000 + n as u64 + dim as u64);
    let idx = build_index(&vectors);
    let queries = gen_vectors(5, dim, 0x9400_0000 + dim as u64);
    let mut total = 0.0;
    for q in &queries {
        let ann: Vec<usize> = idx.search(q, 10).into_iter().map(|(p, _)| *p).collect();
        total += recall_at_k(&ann, &brute_topk(&vectors, q, 10));
    }
    let recall = total / queries.len() as f64;
    println!("recall@10 [N={n}, dim={dim}] = {recall:.4}");
    recall
}

#[test]
fn sto_ah_recall_n1000_dim8() {
    assert!(
        recall_cell(1_000, 8) >= 0.98,
        "recall@10 低于预注册阈值 0.98"
    );
}

#[test]
fn sto_ah_recall_n1000_dim64() {
    assert!(
        recall_cell(1_000, 64) >= 0.98,
        "recall@10 低于预注册阈值 0.98"
    );
}

#[test]
fn sto_ah_recall_n10000_dim8() {
    assert!(
        recall_cell(10_000, 8) >= 0.98,
        "recall@10 低于预注册阈值 0.98"
    );
}

#[test]
fn sto_ah_recall_n10000_dim64() {
    assert!(
        recall_cell(10_000, 64) >= 0.98,
        "recall@10 低于预注册阈值 0.98"
    );
}

// 覆盖:测试设计批 AH 段 STO-095（参数边界：m/ef 下限钳制、ef<k 钳至 k、
// k=0/空索引/k 超存量）
#[test]
fn sto_ah_param_edges() {
    // 下限钳制：m=0 → 2（mL 除零防护）；ef_construction/ef_search=0 → 1
    //（批 AK：+ keep_pruned 字段——钳制不涉布尔）
    let clamped = HnswIndex::<usize>::new(HnswParams {
        m: 0,
        ef_construction: 0,
        ef_search: 0,
        seed: 1,
        keep_pruned: true,
    })
    .params();
    assert_eq!(clamped.m, 2);
    assert_eq!(clamped.ef_construction, 1);
    assert_eq!(clamped.ef_search, 1);

    let vectors = gen_vectors(30, 4, 0x0095);
    let idx = build_index(&vectors);
    let q = &vectors[7];
    // ef < k：内部钳至 ≥ k——返回满 k 行
    let ef2k5 = idx.search_with_ef(q, 5, 2);
    assert_eq!(ef2k5.len(), 5, "ef=2 < k=5 钳至 k");
    // k=0：零行
    assert!(idx.search_with_ef(q, 0, 10).is_empty(), "k=0 零行");
    // k 超存量 = 全量截断（批 AD 口径）
    let full = idx.search_with_ef(q, 100, 100);
    assert_eq!(full.len(), 30, "k 超存量 = 全量截断不报错");
    // 空索引：零行
    let empty = HnswIndex::<usize>::new(HnswParams::default());
    assert!(empty.search(q, 3).is_empty());
    // 极小 m=2 建图可用
    let mut tiny = HnswIndex::new(HnswParams {
        m: 2,
        ef_construction: 8,
        ef_search: 16,
        seed: 2,
        keep_pruned: true,
    });
    for (i, v) in vectors.iter().enumerate().take(20) {
        tiny.insert(v.clone(), i);
    }
    assert_eq!(tiny.search(q, 10).len(), 10, "m=2 极小图查询正常");
}

// 覆盖:测试设计批 AH 段 STO-096（k=1 与全量：查询=数据点 ⇒ top-1 距离 0；
// k=N（M ≥ N 小图全连通）⇒ 全量升序与暴力对拍一致）
#[test]
fn sto_ah_k1_and_full() {
    // N=8 < m=16：top-M 选择全取 ⇒ 层 0 图全连通——k=N 语义可硬锁
    let vectors = gen_vectors(8, 3, 0x0096);
    let idx = build_index(&vectors);
    // k=1：查询向量 = 数据点 5 ⇒ top-1 = 自身、距离 0
    let top1 = idx.search(&vectors[5], 1);
    assert_eq!(top1.len(), 1);
    assert_eq!(*top1[0].0, 5, "查询=数据点 ⇒ top-1 命中自身");
    assert_eq!(top1[0].1, 0.0, "自身距离恒 0");
    // k=N 全量：升序与暴力对拍逐位一致
    let q = &[0.25, -0.5, 0.75];
    let full = idx.search(q, 8);
    assert_eq!(full.len(), 8, "k=N = 全量");
    let exact = brute_topk(&vectors, q, 8);
    for ((payload, dist), &eid) in full.iter().zip(exact.iter()) {
        assert_eq!(**payload, eid);
        assert!((dist - dist2(&vectors[eid], q).sqrt()).abs() < 1e-12);
    }
}

// 覆盖:测试设计批 AH 段 STO-097（插入删除后查询：墓碑软删——删除点从结果
// 面排除、路由面保留；对拍基准 = 存活集暴力扫描）
#[test]
fn sto_ah_delete_then_search() {
    let vectors = gen_vectors(50, 4, 0x0097);
    let mut idx = build_index(&vectors);
    let q = &vectors[11];
    // 基准：全量 top-5 → 删除其 top-1 与任两点 → 存活集暴力 top-5 对拍
    let exact_all = brute_topk(&vectors, q, 5);
    let victims = [exact_all[0], 23, 41];
    for &v in &victims {
        assert!(idx.delete(v), "首次删除翻转");
        assert!(!idx.delete(v), "重复删除不翻转");
    }
    assert!(!idx.delete(999), "越界删除不翻转");
    assert_eq!(idx.len(), 50, "墓碑不缩 len（路由面保留）");
    assert_eq!(idx.alive_len(), 47);
    assert!(idx.is_deleted(victims[0]));
    // ef = N：墓碑仅占输出位不占召回面——存活 top-5 精确对拍
    //（对拍基准索引映射回原 id：alive 切片序号 ≠ 原插入 id）
    let alive_ids: Vec<usize> = (0..vectors.len())
        .filter(|i| !victims.contains(i))
        .collect();
    let alive: Vec<Vec<f64>> = alive_ids.iter().map(|&i| vectors[i].clone()).collect();
    let exact_alive: Vec<usize> = brute_topk(&alive, q, 5)
        .into_iter()
        .map(|i| alive_ids[i])
        .collect();
    let got = idx.search_with_ef(q, 5, 50);
    assert_eq!(got.len(), 5);
    for ((payload, _), &eid) in got.iter().zip(exact_alive.iter()) {
        assert_eq!(**payload, eid, "删除后 top-5 = 存活集精确 top-5");
    }
}
