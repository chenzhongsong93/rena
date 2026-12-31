//! 批 AK（向量·其三：HNSW 启发式邻选 + 持久化 + sidecar，ADR-AK1/AK2）行为锁。
//!
//! 覆盖面：
//! - **STO-098**：论文 Alg 4 启发式邻选单元锚（多样性选择 vs 朴素 top-M 的
//!   可观测差异 + keepPruned 回填开关两态 + 确定性）；
//! - **STO-099（a~d）**：召回矩阵**预注册复测**（同批 AH 口径 N ∈ {1k, 10k} ×
//!   dim ∈ {8, 64}、k=10、对拍朴素全量扫描）——启发式升级后目标 **≥ 0.99**
//!   （批 AH 阈 0.98 收紧；ef 敏感性探针 = `sto_ak_recall_probe` #[ignore]
//!   本地复跑，数字入台账前后对比表）；
//! - **STO-100**：持久化 roundtrip 逐字等价（export → import ⇒ PartialEq
//!   全结构相等，含 rng 终态/generation/墓碑；导出字节确定性）；
//! - **STO-101**：坏输入 fail-closed（坏魔数/坏版本/截断/位腐校验和/尾部
//!   残余/结构坏但校验和修复的越界 id）；
//! - **STO-102**：DiskDataset sidecar 全链（首建落盘 → 世代匹配装载可观测
//!   〔换锚索引证明走了装载〕→ 世代漂移重建回写 → 命名图面）；
//! - **STO-103**：keep_pruned=false 建图可用性（小图 ef=N 与暴力对拍）。

use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_storage::hnsw::{
    select_neighbors_heuristic, DistId, HnswIndex, HnswParams, SplitMix64, HNSW_FILE_MAGIC,
    HNSW_FILE_VERSION,
};
use rena_storage::{Dataset, DiskDataset, Graph, WriteTx};
use std::collections::HashSet;

/// 均匀 [-1,1) 随机向量集（固定种子确定性——同批 AH 口径）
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

// 覆盖:测试设计批 AK 段 STO-098（Alg 4 启发式邻选单元锚：多样性选择保留
// 方向覆盖点、丢弃近旁冗余——与朴素 top-M 可观测差异；keepPruned 回填两态）
#[test]
fn sto_ak_heuristic_selection_anchor() {
    // 锚点 q = (0,0)；四个候选（升序 id0 < id1 < id2 < id3）：
    //   id0 (0.9, 0.1)   d² = 0.82   —— 近且唯一方向 → 首选
    //   id1 (0.95,-0.05) d² = 0.905  —— id0 近旁冗余（d(id1,id0)² = 0.025）→ 弃
    //   id2 (2.8,-0.5)   d² = 8.09   —— 与 id0 同侧冗余（d²(id2,id0) = 3.97 < 8.09）→ 弃
    //   id3 (-3.0, 0.2)  d² = 9.04   —— **远但新方向**（d²(id3,id0) = 15.22 > 9.04）→ 保
    let vectors = vec![
        vec![0.9, 0.1],    // id 0
        vec![0.95, -0.05], // id 1
        vec![2.8, -0.5],   // id 2
        vec![-3.0, 0.2],   // id 3
    ];
    let cands: Vec<DistId> = vectors
        .iter()
        .enumerate()
        .map(|(id, v)| DistId {
            d2: dist2(v, &[0.0, 0.0]),
            id,
        })
        .collect();
    // M=2：启发式 = [0, 3]（多样性）——朴素 top-M = [0, 1]（近旁冗余），可观测差异锚
    assert_eq!(
        select_neighbors_heuristic(&vectors, &cands, 2, false),
        vec![0, 3],
        "启发式保留方向覆盖点 id3、弃近旁冗余 id1（朴素 top-M 会取 [0,1]）"
    );
    assert_eq!(
        select_neighbors_heuristic(&vectors, &cands, 2, true),
        vec![0, 3],
        "已满 M——keepPruned 无回填面，两态同果"
    );
    // M=3 keep_pruned=true：回填被弃者近序 → [0, 3, 1]；false → 有机选中 [0, 3]
    assert_eq!(
        select_neighbors_heuristic(&vectors, &cands, 3, true),
        vec![0, 3, 1],
        "keepPruned 回填至 M（被弃近序 id1 先于 id2）"
    );
    assert_eq!(
        select_neighbors_heuristic(&vectors, &cands, 3, false),
        vec![0, 3],
        "不回填 = 有机选中数可 < M（论文纯启发式降度形态）"
    );
    // 候选数 ≤ M：全取（论文 |C| < M 情形）
    assert_eq!(
        select_neighbors_heuristic(&vectors, &cands, 10, true),
        vec![0, 1, 2, 3],
        "|C| ≤ M 全取"
    );
    // 确定性：同输入两次调用同输出（纯函数——重复调用锚）
    for keep in [true, false] {
        assert_eq!(
            select_neighbors_heuristic(&vectors, &cands, 2, keep),
            select_neighbors_heuristic(&vectors, &cands, 2, keep),
            "给定候选序输出确定（确定性军规）"
        );
    }
}

// 覆盖:测试设计批 AK 段 STO-099（召回矩阵预注册复测：启发式邻选 + 缺省档
// efc=100/efs=300〔批 AK 调参后缺省，见 hnsw.rs Default 注释〕，四格
// recall@10 ≥ 0.99——批 AH 阈 0.98 收紧；实测值打印 --nocapture 入台账；
// 每格独立测试函数 = CI 并行省墙钟，同批 AH 口径）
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
fn sto_ak_recall_n1000_dim8() {
    assert!(
        recall_cell(1_000, 8) >= 0.99,
        "recall@10 低于预注册阈值 0.99"
    );
}

#[test]
fn sto_ak_recall_n1000_dim64() {
    assert!(
        recall_cell(1_000, 64) >= 0.99,
        "recall@10 低于预注册阈值 0.99"
    );
}

#[test]
fn sto_ak_recall_n10000_dim8() {
    assert!(
        recall_cell(10_000, 8) >= 0.99,
        "recall@10 低于预注册阈值 0.99"
    );
}

#[test]
fn sto_ak_recall_n10000_dim64() {
    assert!(
        recall_cell(10_000, 64) >= 0.99,
        "recall@10 低于预注册阈值 0.99"
    );
}

/// ef 敏感性探针（#[ignore]——本地复跑取台账数字，不进 CI 门禁）：
/// 启发式邻选应降低对 ef 的敏感（批 AH 朴素选择 efs=100 时 dim=64/N=10k
/// recall 0.867~0.880 塌陷，见台账 batchAH §2/踩坑②）
#[test]
#[ignore]
fn sto_ak_recall_probe_ef_sensitivity() {
    for (n, dim) in [(1_000, 8), (1_000, 64), (10_000, 8), (10_000, 64)] {
        let vectors = gen_vectors(n, dim, 0x0094_0000 + n as u64 + dim as u64);
        let idx = build_index(&vectors);
        let queries = gen_vectors(5, dim, 0x9400_0000 + dim as u64);
        for ef in [100usize, 200, 300] {
            let mut total = 0.0;
            for q in &queries {
                let ann: Vec<usize> = idx
                    .search_with_ef(q, 10, ef)
                    .into_iter()
                    .map(|(p, _)| *p)
                    .collect();
                total += recall_at_k(&ann, &brute_topk(&vectors, q, 10));
            }
            println!(
                "[probe] recall@10 [N={n}, dim={dim}, ef={ef}] = {:.4}",
                total / queries.len() as f64
            );
        }
    }
}

/// 调参探针（#[ignore]，台账批 AK §1 调参过程复现源）：dim=64/N=10k 掉档格
/// 的 (efc, efs) 组合扫描
#[test]
#[ignore]
fn sto_ak_recall_probe_tuning_grid() {
    let vectors = gen_vectors(10_000, 64, 0x0094_0000 + 10_000 + 64);
    let queries = gen_vectors(5, 64, 0x9400_0000 + 64);
    for efc in [100usize, 200, 300] {
        let mut idx = HnswIndex::new(HnswParams {
            ef_construction: efc,
            ..HnswParams::default()
        });
        for (i, v) in vectors.iter().enumerate() {
            idx.insert(v.clone(), i);
        }
        for efs in [200usize, 300, 400] {
            let mut total = 0.0;
            for q in &queries {
                let ann: Vec<usize> = idx
                    .search_with_ef(q, 10, efs)
                    .into_iter()
                    .map(|(p, _)| *p)
                    .collect();
                total += recall_at_k(&ann, &brute_topk(&vectors, q, 10));
            }
            println!(
                "[grid] recall@10 [efc={efc}, efs={efs}] = {:.4}",
                total / queries.len() as f64
            );
        }
    }
}

// 覆盖:测试设计批 AK 段 STO-100（持久化 roundtrip 逐字等价：export →
// import ⇒ PartialEq 全结构相等（含 rng 终态/generation/params/墓碑）；
// 导出字节确定性；导入后查询可用 + 续插行为 = 从未导出等价）
#[test]
fn sto_ak_persistence_roundtrip() {
    let vectors = gen_vectors(120, 6, 0x0100);
    let mut idx = build_index(&vectors);
    // 墓碑 + 世代面一并入锁
    assert!(idx.delete(3));
    assert!(idx.delete(17));
    idx.set_generation(42);
    let bytes = idx.export_bytes();
    // 导出字节确定性（同索引两次导出逐字节相等）
    assert_eq!(bytes, idx.export_bytes(), "导出字节序确定");
    let rt = HnswIndex::<usize>::import_bytes(&bytes).expect("roundtrip import");
    assert_eq!(rt, idx, "export → import ⇒ 全结构逐字等价（PartialEq）");
    assert_eq!(rt.generation(), 42, "世代随文件持久化");
    assert_eq!(rt.dim(), 6);
    assert_eq!(rt.len(), 120);
    assert_eq!(rt.alive_len(), 118, "墓碑状态保持");
    assert!(rt.is_deleted(3) && rt.is_deleted(17) && !rt.is_deleted(4));
    // 导入后查询 = 原索引查询（逐位含距离）
    let q = &[0.5, -0.5, 0.25, 0.125, -0.75, 0.625];
    let a = idx.search_with_ef(q, 7, 200);
    let b = rt.search_with_ef(q, 7, 200);
    assert_eq!(a.len(), b.len());
    for ((pa, da), (pb, db)) in a.iter().zip(b.iter()) {
        assert_eq!(pa, pb);
        assert!((da - db).abs() < 1e-15);
    }
    // 续插行为等价：roundtrip 索引与原索引各续插同两点 ⇒ 仍全结构相等
    //（rng 终态随文件持久化的意义锚）
    let extra = gen_vectors(2, 6, 0x0101);
    let mut ia = idx;
    let mut ib = rt;
    for v in &extra {
        ia.insert(v.clone(), 999);
        ib.insert(v.clone(), 999);
    }
    assert_eq!(ia, ib, "rng 终态持久化 ⇒ 续插序列与从未导出等价");
    // Term payload 面（查询承载特化 codec）：全变体编码往返
    let mut tidx: HnswIndex<Term> = HnswIndex::new(HnswParams::default());
    let terms = [
        Term::NamedNode(NamedNode::new("http://ex/n")),
        Term::BlankNode("b0".into()),
        Term::Literal(Literal {
            lexical: "向量,载荷".into(),
            datatype: Some(NamedNode::new("http://ex/dt")),
            lang: None,
            dir: None,
        }),
        Term::Literal(Literal {
            lexical: "dir 文本".into(),
            datatype: None,
            lang: Some("zh".into()),
            dir: Some(BaseDir::Ltr),
        }),
    ];
    for (i, t) in terms.iter().enumerate() {
        tidx.insert(vec![i as f64, 0.5], t.clone());
    }
    let trt = HnswIndex::<Term>::import_bytes(&tidx.export_bytes()).expect("Term roundtrip");
    assert_eq!(
        trt, tidx,
        "Term payload（含 dir/lang/datatype）roundtrip 等价"
    );
    // 空索引 roundtrip（入口哨兵/零点数边界）
    let empty: HnswIndex<usize> = HnswIndex::new(HnswParams::default());
    assert_eq!(
        HnswIndex::<usize>::import_bytes(&empty.export_bytes()).unwrap(),
        empty,
        "空索引 roundtrip"
    );
}

// 覆盖:测试设计批 AK 段 STO-101（坏输入 fail-closed：坏魔数/坏版本/截断/
// 位腐校验和不匹配/尾部残余字节/结构坏但校验和修复的越界 id——全部 Err）
#[test]
fn sto_ak_import_fail_closed() {
    let vectors = gen_vectors(40, 3, 0x0101);
    let idx = build_index(&vectors);
    let good = idx.export_bytes();

    // FNV-1a（与实现同参数——构造「校验和合法但结构坏」的对抗样本）
    let fnv = |bytes: &[u8]| -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    };
    let reseal = |bytes: &mut Vec<u8>| {
        let body = bytes.len() - 8;
        let h = fnv(&bytes[..body]);
        bytes[body..].copy_from_slice(&h.to_le_bytes());
    };

    // 坏魔数
    let mut bad = good.clone();
    bad[0] = b'X';
    reseal(&mut bad);
    assert!(HnswIndex::<usize>::import_bytes(&bad).is_err(), "坏魔数");
    // 坏版本（版本 +1 后重封）
    let mut bad = good.clone();
    let voff = HNSW_FILE_MAGIC.len();
    bad[voff..voff + 4].copy_from_slice(&(HNSW_FILE_VERSION + 1).to_le_bytes());
    reseal(&mut bad);
    assert!(HnswIndex::<usize>::import_bytes(&bad).is_err(), "坏版本");
    // 截断（各长度）
    for cut in [0usize, 5, 20, good.len() / 2, good.len() - 1] {
        assert!(
            HnswIndex::<usize>::import_bytes(&good[..cut]).is_err(),
            "截断于 {cut} 应 Err"
        );
    }
    // 位腐（校验和未修复）→ 校验和拦截
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xFF;
    assert!(
        HnswIndex::<usize>::import_bytes(&bad).is_err(),
        "位腐且校验和不匹配"
    );
    // 尾部残余字节（校验和修复后仍 Err——结构区长度不符）
    let mut bad = good.clone();
    bad.push(0);
    reseal(&mut bad);
    assert!(
        HnswIndex::<usize>::import_bytes(&bad).is_err(),
        "尾部残余字节"
    );
    // 结构坏但校验和合法：邻接 id 越界（扫描一个 4 字节 u32 LE 窗口改为越界值，
    // 修复校验和后必须仍 Err——防「只靠校验和」的漏网面）
    //
    // 结构区中大量 u32：点数 len=40，把某个邻接 id 字段（值 < 40 的 u32）改为
    // 0xFFFF_FFFF；以「扫描结构区找值 == 39 的 u32 改 0xFFFF_FFFF」近似命中
    //（39 = 末点 id，作为邻居 id 高频出现在邻接表）
    let mut bad = good.clone();
    let body_end = bad.len() - 8;
    let mut patched = false;
    let mut off = 5 + 4 + 8 + (4 * 3 + 1 + 8 + 8 + 4 + 8 + 8 + 8); // 跳过头部（magic+ver+gen+m/efc/efs/kp+seed+rng+dim+len+entry+max_level）
    while off + 4 <= body_end && !patched {
        let v = u32::from_le_bytes(bad[off..off + 4].try_into().unwrap());
        if v == 39 {
            bad[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            patched = true;
        }
        off += 4;
    }
    assert!(patched, "对抗样本构造前提：结构区应含邻居 id 39");
    reseal(&mut bad);
    assert!(
        HnswIndex::<usize>::import_bytes(&bad).is_err(),
        "邻接 id 越界（校验和合法）fail-closed"
    );
    // 好样本自身必须可导入（对照锚——上述 Err 非误伤）
    assert!(
        HnswIndex::<usize>::import_bytes(&good).is_ok(),
        "好样本对照"
    );
}

/// DiskDataset 播种：dim 维 embedding 三元组（默认图或命名图）
fn seed_disk(dir: &std::path::Path, quads: Vec<Quad>) -> DiskDataset {
    let ds = DiskDataset::open(dir, 7).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for q in &quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    ds
}

fn emb_quad(node: &str, vec: &[f64], graph: Option<&str>) -> Quad {
    let lex = vec
        .iter()
        .map(|f| format!("{f:?}"))
        .collect::<Vec<_>>()
        .join(",");
    let l = Term::Literal(Literal {
        lexical: lex,
        datatype: None,
        lang: None,
        dir: None,
    });
    match graph {
        None => Quad::triple(
            Term::NamedNode(NamedNode::new(node)),
            NamedNode::new(rena_storage::hnsw::RENA_EMBEDDING),
            l,
        ),
        Some(g) => Quad {
            g: Some(NamedNode::new(g)),
            s: Term::NamedNode(NamedNode::new(node)),
            p: NamedNode::new(rena_storage::hnsw::RENA_EMBEDDING),
            o: l,
        },
    }
}

// 覆盖:测试设计批 AK 段 STO-102（DiskDataset sidecar 全链：首建落盘 →
// 世代匹配装载【换锚索引证明走了装载而非重建】→ 世代漂移重建回写 →
// 命名图面 + 维度不匹配重建）
#[test]
fn sto_ak_disk_sidecar_flow() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = dir.path().join("hnsw-index.bin");
    let vectors = gen_vectors(30, 4, 0x0102);
    let quads: Vec<Quad> = vectors
        .iter()
        .enumerate()
        .map(|(i, v)| emb_quad(&format!("http://ak/n{i}"), v, None))
        .collect();
    let ds = seed_disk(dir.path(), quads);

    let gen1 = ds.default_graph().unwrap().snapshot_txid().unwrap();

    // ① 首建：文件不存在 → 重建 + 回写
    let idx = ds.hnsw_sidecar(4, None, &sidecar).unwrap();
    assert!(sidecar.exists(), "首建后 sidecar 落盘");
    assert_eq!(idx.len(), 30);
    assert_eq!(idx.generation(), gen1, "世代 = DiskGraph snapshot_txid");
    let hits: Vec<String> = idx
        .search_with_ef(&vectors[0], 3, 200)
        .into_iter()
        .map(|(t, _)| match t {
            Term::NamedNode(n) => n.0.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0], "http://ak/n0", "查询向量 = 数据点 ⇒ top-1 自身");

    // ② 世代匹配装载【可观测】：手工替换 sidecar 为「同世代锚点索引」——
    // 只含 1 个远点 <http://ak/decoy>；下次调用若走装载则返回 decoy 索引，
    // 若重建则返回 30 点真索引——装载语义的黑盒证明
    let mut decoy: HnswIndex<Term> = HnswIndex::new(HnswParams::default());
    decoy.insert(
        vec![9.9, 9.9, 9.9, 9.9],
        Term::NamedNode(NamedNode::new("http://ak/decoy")),
    );
    decoy.set_generation(gen1);
    std::fs::write(&sidecar, decoy.export_bytes()).unwrap();
    let loaded = ds.hnsw_sidecar(4, None, &sidecar).unwrap();
    assert_eq!(loaded.len(), 1, "世代匹配 → 装载 sidecar（decoy 锚）");
    assert_eq!(loaded.generation(), gen1);

    // ③ 世代漂移：写入 2 条新 embedding（txid 推进）→ 重建 + 回写
    //（decoy 被覆盖：文件内容 = 真索引）
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&emb_quad("http://ak/x1", &[0.5, 0.5, 0.5, 0.5], None))
            .unwrap();
        tx.insert(&emb_quad("http://ak/x2", &[-0.5, -0.5, -0.5, -0.5], None))
            .unwrap();
        tx.commit().unwrap();
    }
    let gen2 = ds.default_graph().unwrap().snapshot_txid().unwrap();
    assert!(gen2 > gen1, "写提交后 snapshot_txid 应单调递增");
    let rebuilt = ds.hnsw_sidecar(4, None, &sidecar).unwrap();
    assert_eq!(rebuilt.len(), 32, "世代漂移 → 重建");
    assert_eq!(rebuilt.generation(), gen2);
    let from_file = HnswIndex::<Term>::import_bytes(&std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(from_file, rebuilt, "重建索引已回写（decoy 被覆盖）");

    // 重启后 snapshot_txid 持久保持，sidecar 仍命中（免重建）
    drop(ds);
    let ds = DiskDataset::open(dir.path(), 7).unwrap();
    assert_eq!(ds.default_graph().unwrap().snapshot_txid().unwrap(), gen2);
    let after_restart = ds.hnsw_sidecar(4, None, &sidecar).unwrap();
    assert_eq!(after_restart, rebuilt, "重启后 sidecar 仍应直接命中");

    // ④ 命名图面 + ⑤ 维度不匹配（同世代但 dim≠）→ 重建
    let gq: Vec<Quad> = vectors
        .iter()
        .enumerate()
        .take(10)
        .map(|(i, v)| emb_quad(&format!("http://ak/g{i}"), v, Some("urn:ak:g")))
        .collect();
    {
        let mut tx = ds.begin_write().unwrap();
        for q in &gq {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    let gen3 = ds.default_graph().unwrap().snapshot_txid().unwrap();
    assert!(gen3 > gen2);
    let gside = dir.path().join("hnsw-g.bin");
    let gidx = ds
        .hnsw_sidecar(4, Some(&NamedNode::new("urn:ak:g")), &gside)
        .unwrap();
    assert_eq!(gidx.len(), 10, "命名图 sidecar：只含该图 embedding");
    assert_eq!(gidx.generation(), gen3);
    // dim 不匹配（文件 dim=4，请求 dim=8）→ 重建为空索引（无 8 维向量）
    // + 回写；世代相同但维度是独立匹配键
    let dim_mismatch = ds
        .hnsw_sidecar(8, Some(&NamedNode::new("urn:ak:g")), &gside)
        .unwrap();
    assert_eq!(dim_mismatch.len(), 0, "dim 不匹配 → 重建（8 维向量不存在）");
    assert_eq!(dim_mismatch.dim(), 0);
    assert_eq!(dim_mismatch.generation(), gen3);
    // 此后 4 维请求在回写后的文件上又可装载（dim=4 面）
    let again = ds
        .hnsw_sidecar(4, Some(&NamedNode::new("urn:ak:g")), &gside)
        .unwrap();
    assert_eq!(again.len(), 10);
}

// 覆盖:测试设计批 AK 段 STO-103（keep_pruned=false 建图可用性：纯启发式
// 降度形态——小图 ef=N 全探索与暴力对拍逐位一致）
#[test]
fn sto_ak_keep_pruned_off_build() {
    let vectors = gen_vectors(80, 5, 0x0103);
    let mut idx = HnswIndex::new(HnswParams {
        keep_pruned: false,
        ..HnswParams::default()
    });
    for (i, v) in vectors.iter().enumerate() {
        idx.insert(v.clone(), i);
    }
    // 确定性：同参重建全结构相等
    let mut idx2 = HnswIndex::new(HnswParams {
        keep_pruned: false,
        ..HnswParams::default()
    });
    for (i, v) in vectors.iter().enumerate() {
        idx2.insert(v.clone(), i);
    }
    assert_eq!(idx, idx2, "keep_pruned=false 同种子重建确定");
    // ef=N 全探索 = 暴力对拍（连通性未因降度破坏——ef 覆盖全图下界锚）
    let q = &[0.3, -0.7, 0.1, 0.9, -0.2];
    let got = idx.search_with_ef(q, 6, 80);
    let exact = brute_topk(&vectors, q, 6);
    assert_eq!(got.len(), exact.len());
    for ((payload, dist), &eid) in got.iter().zip(exact.iter()) {
        assert_eq!(**payload, eid, "keep_pruned=false ef=N 与暴力逐位一致");
        assert!((dist - dist2(&vectors[eid], q).sqrt()).abs() < 1e-12);
    }
}

#[test]
fn issue137_hnsw_sidecar_inplace_overwrite_invalidates() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = dir.path().join("hnsw-issue137.bin");
    let g = "urn:example:demo:data";
    let gnode = NamedNode::new(g);
    let q_a_1 = emb_quad("http://example/kg#a", &[1.0, 0.0], Some(g));
    let q_b_0 = emb_quad("http://example/kg#b", &[0.0, 1.0], Some(g));
    let ds = seed_disk(dir.path(), vec![q_a_1.clone(), q_b_0.clone()]);

    let idx1 = ds.hnsw_sidecar(2, Some(&gnode), &sidecar).unwrap();
    let hit1 = idx1.search(&[1.0, 0.0], 1);
    assert_eq!(
        hit1[0].0,
        &Term::NamedNode(NamedNode::new("http://example/kg#a"))
    );

    // 同一事务内删除旧向量并写入反转新向量（总三元组数仍为 2）
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&q_a_1).unwrap();
        tx.remove(&q_b_0).unwrap();
        tx.insert(&emb_quad("http://example/kg#a", &[0.0, 1.0], Some(g)))
            .unwrap();
        tx.insert(&emb_quad("http://example/kg#b", &[1.0, 0.0], Some(g)))
            .unwrap();
        tx.commit().unwrap();
    }

    let idx2 = ds.hnsw_sidecar(2, Some(&gnode), &sidecar).unwrap();
    let hit2 = idx2.search(&[1.0, 0.0], 1);
    assert_eq!(
        hit2[0].0,
        &Term::NamedNode(NamedNode::new("http://example/kg#b")),
        "Issue #137: hnsw_sidecar 在等量原地覆盖写后必须重建，不得命中旧计数代际"
    );
}
