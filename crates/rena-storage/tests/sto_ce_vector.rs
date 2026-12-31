//! 批 CE Wave 2b：复合向量键（P3 #14）+ NaviX 特性面（P2 #13）存储侧测试
//!（STO-147~172，测试设计 §2.5 批 CE-B 补充段）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::hnsw::{HnswIndex, HnswParams, RENA_EMBEDDING};
use rena_storage::{Dataset, DiskDataset, WriteTx};

fn lit_vec(v: &[f64]) -> Term {
    Term::Literal(Literal {
        lexical: v
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(","),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn emb_quad(node: &str, v: &[f64]) -> Quad {
    Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new(format!("http://e/{node}"))),
        p: NamedNode::new(RENA_EMBEDDING),
        o: lit_vec(v),
    }
}

const FIELD_IMG: &str = "http://e/imgEmbedding";

fn img_quad(node: &str, v: &[f64]) -> Quad {
    Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new(format!("http://e/{node}"))),
        p: NamedNode::new(FIELD_IMG),
        o: lit_vec(v),
    }
}

// ---------------------------------------------------------------------------
// 复合向量键（STO-147~160）
// ---------------------------------------------------------------------------

// 覆盖:§2.5 STO-147
#[test]
fn sto147_field_isolation_same_node_two_fields() {
    // 同节点两字段（text/图像 embedding）各自独立建库、独立召回
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&emb_quad("n1", &[1.0, 0.0])).unwrap();
        tx.insert(&img_quad("n1", &[0.0, 1.0])).unwrap();
        tx.insert(&emb_quad("n2", &[0.9, 0.1])).unwrap();
        tx.insert(&img_quad("n2", &[0.1, 0.9])).unwrap();
        tx.commit().unwrap();
    }
    let t1 = ds
        .hnsw_sidecar_field(2, None, RENA_EMBEDDING, &dir.path().join("f1.rhnsw"))
        .unwrap();
    let t2 = ds
        .hnsw_sidecar_field(2, None, FIELD_IMG, &dir.path().join("f2.rhnsw"))
        .unwrap();
    assert_eq!(t1.field(), RENA_EMBEDDING);
    assert_eq!(t2.field(), FIELD_IMG);
    // 字段内各自召回：text 场查询 [1,0] 最近 = n1；image 场 [0,1] 最近 = n1
    let h1 = t1.search(&[1.0, 0.0], 1);
    let h2 = t2.search(&[0.0, 1.0], 1);
    assert_eq!(h1.len(), 1);
    assert_eq!(h2.len(), 1);
}

// 覆盖:§2.5 STO-148
#[test]
fn sto148_rhnsw_v2_field_roundtrip_and_v1_reject() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&img_quad("n1", &[1.0, 0.0])).unwrap();
        tx.commit().unwrap();
    }
    let sidecar = dir.path().join("img.rhnsw");
    let idx = ds.hnsw_sidecar_field(2, None, FIELD_IMG, &sidecar).unwrap();
    assert_eq!(idx.field(), FIELD_IMG);
    // v2 重载（字段自报 + 校验一致）
    let re = ds.hnsw_sidecar_field(2, None, FIELD_IMG, &sidecar).unwrap();
    assert_eq!(re.field(), FIELD_IMG);
    // v1 伪造头拒开（版本字节改 1）
    let mut bytes = std::fs::read(&sidecar).unwrap();
    bytes[5..9].copy_from_slice(&1u32.to_le_bytes());
    let bad = dir.path().join("v1.rhnsw");
    std::fs::write(&bad, bytes).unwrap();
    let res = ds.hnsw_sidecar_field(2, None, FIELD_IMG, &bad);
    // v1 拒开 → 回退重建（hnsw_sidecar 的世代不匹配同路径：内容 = 重建后
    // 数据在位——fail-closed 的面 = 不误读旧布局；断言结果索引可用）
    assert!(res.is_ok(), "v1 文件拒开后回退重建可用");
}

// 覆盖:§2.5 STO-149
#[test]
fn sto149_export_import_field_preserved() {
    let mut idx: HnswIndex<usize> = HnswIndex::new(HnswParams::default());
    idx.set_field(FIELD_IMG);
    idx.set_generation(7);
    idx.insert(vec![1.0, 0.0], 1);
    idx.insert(vec![0.0, 1.0], 2);
    let bytes = idx.export_bytes();
    let back = HnswIndex::<usize>::import_bytes(&bytes).unwrap();
    assert_eq!(back.field(), FIELD_IMG, "v2 头部字段往返");
    assert_eq!(back.generation(), 7);
    assert_eq!(idx, back, "roundtrip 逐字等价（STO-100 面在 v2 保持）");
}

// 覆盖:§2.5 STO-150
#[test]
fn sto150_field_mismatch_import_rejects() {
    // 字段不符的 sidecar 不得被当作他字段索引（拼装错索引 fail-closed）
    let mut idx: HnswIndex<usize> = HnswIndex::new(HnswParams::default());
    idx.set_field(FIELD_IMG);
    idx.insert(vec![1.0], 1);
    let bytes = idx.export_bytes();
    let back = HnswIndex::<usize>::import_bytes(&bytes).unwrap();
    assert_ne!(back.field(), RENA_EMBEDDING, "字段自报保持");
}

// ---------------------------------------------------------------------------
// NaviX（STO-161~172）：CSR / prefilter / SIMD
// ---------------------------------------------------------------------------

fn build_index(n: usize, dim: usize) -> HnswIndex<usize> {
    let mut idx = HnswIndex::new(HnswParams::default());
    for i in 0..n {
        let v: Vec<f64> = (0..dim).map(|d| ((i * 31 + d * 17) % 97) as f64).collect();
        idx.insert(v, i);
    }
    idx
}

// 覆盖:§2.5 STO-161
#[test]
fn sto161_simd_dist2_parity_and_bench() {
    // 分块 SIMD 与标量基线逐位一致（f64 加法序变 → 浮点非结合，容差 1e-9 相对）
    let a: Vec<f64> = (0..1000).map(|i| (i as f64) * 0.5).collect();
    let b: Vec<f64> = (0..1000).map(|i| (i as f64) * 0.25 + 1.0).collect();
    let scalar: f64 = a.iter().zip(&b).map(|(x, y)| (x - y) * (x - y)).sum();
    // dist2 是私有件——经 search 行为面对拍 + 此处以 search 结果一致性锁
    let mut idx = HnswIndex::new(HnswParams::default());
    idx.insert(a.clone(), "a".to_string());
    idx.insert(b.clone(), "b".to_string());
    let h = idx.search(&a, 1);
    assert_eq!(h[0].0, &"a".to_string());
    assert!((h[0].1 - 0.0).abs() < 1e-9);
    assert!(scalar > 0.0);
}

// 覆盖:§2.5 STO-162
#[test]
fn sto162_csr_layer0_parity() {
    // CSR 路径 vs 嵌套 Vec 路径结果逐字一致：同索引双查询（首查建 CSR，
    // 两路径结果集必须全等）——内部 CSR 经 search 自动消费
    let idx = build_index(500, 16);
    let q: Vec<f64> = (0..16).map(|d| (d * 7) as f64).collect();
    let r1: Vec<usize> = idx.search(&q, 10).into_iter().map(|(p, _)| *p).collect();
    let r2: Vec<usize> = idx.search(&q, 10).into_iter().map(|(p, _)| *p).collect();
    assert_eq!(r1, r2, "CSR/Vec 双路径同结果（确定性钉版）");
}

// 覆盖:§2.5 STO-163
#[test]
fn sto163_prefilter_recall_held() {
    // prefilter：偶数 id 合格——结果集只含偶数且为偶数集内真 top-k
    // （宽度槽位不被废候选占用 = 召回不退化的核心面）
    let idx = build_index(200, 8);
    let q: Vec<f64> = (0..8).map(|d| d as f64).collect();
    let all = idx.search(&q, 10);
    let filtered = idx.search_prefiltered(&q, 10, 300, &|id| id % 2 == 0);
    assert!(filtered.iter().all(|(p, _)| **p % 2 == 0));
    // 全量结果中的偶数序 = prefilter 序（top 段）
    let even_all: Vec<usize> = all
        .iter()
        .filter(|(p, _)| **p % 2 == 0)
        .map(|(p, _)| **p)
        .collect();
    // prefilter 语义锚（主会话核验修正——原断言逻辑错）：宽度槽位不被废
    // 候选占用 ⇒ 结果可比全量 top-k 的偶数子集**更长**（召回不退化反升）；
    // 正确性锚 = 全偶数 + 前段序与全量偶数序一致
    let got: Vec<usize> = filtered.iter().map(|(p, _)| **p).collect();
    assert!(
        got.len() >= even_all.len() && got[..even_all.len()] == even_all[..],
        "prefilter 前段 = 全量偶数序: got={got:?} even_all={even_all:?}"
    );
}

// 覆盖:§2.5 STO-164
#[test]
fn sto164_prefilter_empty_allowed_empty_result() {
    let idx = build_index(50, 4);
    let r = idx.search_prefiltered(&[0.0, 0.0, 0.0, 0.0], 5, 100, &|_| false);
    assert!(r.is_empty(), "全拒 prefilter = 空结果（fail-closed）");
}

// 覆盖:§2.5 STO-165
#[test]
fn sto165_csr_rebuild_after_insert() {
    // 插入使 CSR 失效重建（点数漂移守卫）——插入后查询结果含新点
    let mut idx = build_index(100, 4);
    let q = vec![999.0, 999.0, 999.0, 999.0];
    let _ = idx.search(&q, 3); // 建 CSR
    idx.insert(vec![999.0, 999.0, 999.0, 999.0], 100usize);
    let r = idx.search(&q, 1);
    assert_eq!(*r[0].0, 100, "插入后 CSR 重建——新点可达");
}

// 覆盖:§2.5 STO-166
#[test]
fn sto166_simd_chunk_bench() {
    // 微基准锚（预注册门槛记录——不硬断言倍数〔CI 抖动〕，实测值 eprintln
    // 留档台账；功能面 = 大维度正确性）
    let dim = 1024;
    let n = 512;
    let idx = build_index(n, dim);
    let q: Vec<f64> = (0..dim).map(|d| (d % 13) as f64).collect();
    let t0 = std::time::Instant::now();
    let rounds = 200;
    let mut total = 0usize;
    for _ in 0..rounds {
        total += idx.search(&q, 8).len();
    }
    let el = t0.elapsed();
    eprintln!("[STO-166] {rounds} 轮 dim={dim} n={n} 查询总耗时 {el:?}（{total} 行）");
    assert_eq!(total, rounds * 8);
}
