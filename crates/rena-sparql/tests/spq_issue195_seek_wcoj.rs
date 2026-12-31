//! Issue `#195`（`RENA-QUERY-I195-02`）原位 Seekable WCOJ + CBO + Morsel 并行 TDD 回归测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_sparql::algebra::{self};
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{execute_algebra_with_config, explain_plan, Bindings, ExecConfig};
use rena_sparql::optimize::StatisticsProvider;
use rena_sparql::parser::{parse_query, parse_update};
use rena_sparql::update::execute_update;
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn lang_lit(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
}

fn norm_rows(rows: &[Bindings]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            let mut pairs: Vec<String> = r.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            pairs.sort();
            format!("{{{}}}", pairs.join(" "))
        })
        .collect();
    out.sort();
    out
}

/// 强制引导环形 BGP 走 Leapfrog 路由的统计桩（多跳高估计连接使 AGM 严格胜过二元联结）
struct HighFanoutRingStats {
    totals: HashMap<String, u64>,
    default_total: u64,
}

impl HighFanoutRingStats {
    fn uniform(total: u64) -> Self {
        Self {
            totals: HashMap::new(),
            default_total: total,
        }
    }
    fn with_map(default_total: u64, pairs: &[(&str, u64)]) -> Self {
        Self {
            totals: pairs.iter().map(|(k, v)| ((*k).to_string(), *v)).collect(),
            default_total,
        }
    }
}

impl StatisticsProvider for HighFanoutRingStats {
    fn predicate_total(&self, p: &NamedNode) -> Option<u64> {
        Some(self.totals.get(&p.0).copied().unwrap_or(self.default_total))
    }
    fn predicate_distinct_subject(&self, _p: &NamedNode) -> Option<u64> {
        Some(4)
    }
    fn predicate_distinct_object(&self, _p: &NamedNode) -> Option<u64> {
        Some(4)
    }
    fn pair_count(&self, _p1: &NamedNode, _p2: &NamedNode) -> Option<u64> {
        None
    }
    fn epoch(&self) -> u64 {
        1
    }
}

fn disk_opts_paged() -> DiskOptions {
    DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    }
}

fn routed_cfg(stats: Arc<dyn StatisticsProvider>) -> ExecConfig {
    ExecConfig {
        stats: Some(stats),
        ..ExecConfig::default()
    }
}

fn binary_cfg(stats: Arc<dyn StatisticsProvider>) -> ExecConfig {
    ExecConfig {
        stats: Some(stats),
        disable_wcoj: true,
        ..ExecConfig::default()
    }
}

fn assert_disk_parity(ds: &DiskDataset, sparql: &str, stats: Arc<dyn StatisticsProvider>) -> usize {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let r_cfg = routed_cfg(Arc::clone(&stats));
    let plan_json = explain_plan(ds, &alg, &r_cfg).unwrap();
    assert!(
        plan_json.contains("\"op\":\"Leapfrog\""),
        "expected Leapfrog route in plan: {plan_json}"
    );
    let routed = execute_algebra_with_config(ds, &alg, &r_cfg).unwrap();
    let binary = execute_algebra_with_config(ds, &alg, &binary_cfg(stats)).unwrap();
    assert_eq!(
        norm_rows(&routed),
        norm_rows(&binary),
        "SeekWcoj parity mismatch on: {sparql}"
    );
    routed.len()
}

#[test]
fn triangle_square_pentagon_k4_cold_hot_and_tombstone_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 19510, disk_opts_paged()).unwrap();
    let pk = "http://w.example.org/k";
    let pe1 = "http://w.example.org/e1";
    let pe2 = "http://w.example.org/e2";
    let pe3 = "http://w.example.org/e3";

    // 验证仅 DiskGraph 开启 native seek WCOJ；MemoryGraph 关闭
    assert!(ds.default_graph().unwrap().supports_native_seek_wcoj());
    assert!(!MemoryDataset::new(0)
        .default_graph()
        .unwrap()
        .supports_native_seek_wcoj());

    // TX1 + checkpoint -> 冷压缩块
    {
        let mut tx = ds.begin_write().unwrap();
        let edges_k = [
            ("a1", "a2"),
            ("a2", "a3"),
            ("a3", "a1"),
            ("a1", "a3"),
            ("a3", "a4"),
            ("a4", "a1"),
            ("b1", "b2"),
            ("b2", "b3"),
            ("b3", "b4"),
            ("b4", "b1"),
            ("p1", "p2"),
            ("p2", "p3"),
            ("p3", "p4"),
            ("p4", "p5"),
            ("p5", "p1"),
            // K4 全连接团
            ("k1", "k2"),
            ("k2", "k1"),
            ("k1", "k3"),
            ("k3", "k1"),
            ("k1", "k4"),
            ("k4", "k1"),
            ("k2", "k3"),
            ("k3", "k2"),
            ("k2", "k4"),
            ("k4", "k2"),
            ("k3", "k4"),
            ("k4", "k3"),
        ];
        for (u, v) in edges_k {
            tx.insert(&Quad::triple(
                iri(&format!("http://w.example.org/{u}")),
                nn(pk),
                iri(&format!("http://w.example.org/{v}")),
            ))
            .unwrap();
        }
        // 多谓词非均匀基数环 + 悬垂节点
        for (u, p, v) in [
            ("x1", pe1, "y1"),
            ("y1", pe2, "z1"),
            ("z1", pe3, "x1"),
            ("x2", pe1, "y2"),
            ("y2", pe2, "z2"),
            ("z2", pe3, "x2"),
            ("dead", pe1, "end"),
        ] {
            tx.insert(&Quad::triple(
                iri(&format!("http://w.example.org/{u}")),
                nn(p),
                iri(&format!("http://w.example.org/{v}")),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // TX2 热插 + TX3 墓碑删（覆盖冷块 + hot_ins + hot_del 归并）
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("http://w.example.org/x3"),
            nn(pe1),
            iri("http://w.example.org/y3"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://w.example.org/y3"),
            nn(pe2),
            iri("http://w.example.org/z3"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://w.example.org/z3"),
            nn(pe3),
            iri("http://w.example.org/x3"),
        ))
        .unwrap();
        tx.remove(&Quad::triple(
            iri("http://w.example.org/z2"),
            nn(pe3),
            iri("http://w.example.org/x2"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let stats: Arc<dyn StatisticsProvider> = Arc::new(HighFanoutRingStats::uniform(5_000));
    assert_eq!(
        assert_disk_parity(
            &ds,
            "PREFIX : <http://w.example.org/> SELECT ?a ?b ?c WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }",
            Arc::clone(&stats),
        ),
        30 // (a1,a2,a3) 3 + (a1,a3,a4) 3 + K4 (4*3*2=24) = 30
    );
    assert!(
        assert_disk_parity(
            &ds,
            "PREFIX : <http://w.example.org/> SELECT ?a ?b ?c ?d WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?d . ?d :k ?a }",
            Arc::clone(&stats),
        ) > 0
    );
    assert!(
        assert_disk_parity(
            &ds,
            "PREFIX : <http://w.example.org/> SELECT ?a ?b ?c ?d ?e WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?d . ?d :k ?e . ?e :k ?a }",
            Arc::clone(&stats),
        ) >= 5
    );
    // 多跳三角形含热插 x3 与墓碑删 x2
    assert_eq!(
        assert_disk_parity(
            &ds,
            "PREFIX : <http://w.example.org/> SELECT ?x ?y ?z WHERE { ?x :e1 ?y . ?y :e2 ?z . ?z :e3 ?x }",
            Arc::clone(&stats),
        ),
        2
    );
}

#[test]
fn probe_lower_bound_all_branches_and_dense_distractor_ping_pong_protection() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 19511, disk_opts_paged()).unwrap();
    // 按字典创建序确保 p_low_dense < p_probe_target < p_high_dense（校验 ProbeLowerBound 四分支）
    let p_low = "http://probe.example.org/p0_low_dense";
    let p_target = "http://probe.example.org/p1_target";
    let p_high = "http://probe.example.org/p2_high_dense";
    let p_drv = "http://probe.example.org/p3_drv";
    {
        let mut tx = ds.begin_write().unwrap();
        for p in [p_low, p_target, p_high, p_drv] {
            tx.insert(&Quad::triple(
                iri("http://probe.example.org/seed"),
                nn(p),
                iri("http://probe.example.org/seed_o"),
            ))
            .unwrap();
        }
        // 1600 个主体拥有稠密 p_low 与 p_high 干扰谓词，仅稀疏 12 个同时闭合三角环
        for i in 0..1600u32 {
            let u = iri(&format!("http://probe.example.org/n_{i:05}"));
            let v = iri(&format!("http://probe.example.org/m_{:05}", i % 40));
            let w = iri(&format!("http://probe.example.org/k_{:05}", i % 20));
            tx.insert(&Quad::triple(u.clone(), nn(p_drv), v.clone()))
                .unwrap();
            if i % 2 == 0 {
                tx.insert(&Quad::triple(
                    u.clone(),
                    nn(p_low),
                    iri("http://probe.example.org/d1"),
                ))
                .unwrap();
            }
            if i % 3 == 0 {
                tx.insert(&Quad::triple(
                    u.clone(),
                    nn(p_high),
                    iri("http://probe.example.org/d2"),
                ))
                .unwrap();
            }
            if i < 120 && i % 10 == 0 {
                tx.insert(&Quad::triple(v.clone(), nn(p_target), w.clone()))
                    .unwrap();
                tx.insert(&Quad::triple(w, nn(p_low), u)).unwrap();
            }
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let stats: Arc<dyn StatisticsProvider> = Arc::new(HighFanoutRingStats::with_map(
        4_000,
        &[(p_target, 12), (p_low, 1_800), (p_drv, 1_600)],
    ));
    let n = assert_disk_parity(
        &ds,
        "PREFIX : <http://probe.example.org/> SELECT ?u ?v ?w WHERE { ?u :p3_drv ?v . ?v :p1_target ?w . ?w :p0_low_dense ?u }",
        stats,
    );
    assert!(n >= 1);
}

#[test]
fn lang_tag_case_and_triple_term_bit_probe_fallback_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 19512, disk_opts_paged()).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        // @lang 字面量仅大小写不同，3u64 << 61 探针必命并稳妥退回 BucketTable 保持匹配
        tx.insert(&Quad::triple(
            iri("http://lang.example.org/a"),
            nn("http://lang.example.org/hasTag"),
            lang_lit("Rena", "en-US"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://lang.example.org/c"),
            nn("http://lang.example.org/wantTag"),
            lang_lit("Rena", "EN-us"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://lang.example.org/c"),
            nn("http://lang.example.org/rel"),
            iri("http://lang.example.org/a"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let stats: Arc<dyn StatisticsProvider> = Arc::new(HighFanoutRingStats::uniform(5_000));
    let matched_lang = assert_disk_parity(
        &ds,
        "PREFIX : <http://lang.example.org/> SELECT ?a ?t ?c WHERE { ?a :hasTag ?t . ?c :wantTag ?t . ?c :rel ?a }",
        Arc::clone(&stats),
    );
    assert_eq!(
        matched_lang, 1,
        "@en-US and @EN-us must join identically via safe fallback"
    );

    // 含嵌套 @lang TripleTerm（4u64 << 61）独立验证
    let dir_tt = tempfile::tempdir().unwrap();
    let ds_tt = DiskDataset::open_with_options(dir_tt.path(), 19513, disk_opts_paged()).unwrap();
    {
        let mut tx = ds_tt.begin_write().unwrap();
        let tt1 = Term::Triple(Arc::new(TripleTerm::new(
            iri("http://tt.example.org/s"),
            nn("http://tt.example.org/p"),
            lang_lit("Ciao", "it"),
        )));
        let tt2 = Term::Triple(Arc::new(TripleTerm::new(
            iri("http://tt.example.org/s"),
            nn("http://tt.example.org/p"),
            lang_lit("Ciao", "IT"),
        )));
        tx.insert(&Quad::triple(
            iri("http://tt.example.org/x"),
            nn("http://tt.example.org/l"),
            tt1,
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://tt.example.org/y"),
            nn("http://tt.example.org/m"),
            tt2,
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("http://tt.example.org/y"),
            nn("http://tt.example.org/r"),
            iri("http://tt.example.org/x"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds_tt.checkpoint().unwrap();
    let matched_tt = assert_disk_parity(
        &ds_tt,
        "PREFIX : <http://tt.example.org/> SELECT ?x ?t ?y WHERE { ?x :l ?t . ?y :m ?t . ?y :r ?x }",
        stats,
    );
    assert_eq!(matched_tt, 1);
}

#[test]
fn tracking_graph_update_and_named_graph_wcoj_preserve_occ_and_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 19514, disk_opts_paged()).unwrap();
    let g_name = "http://ng.example.org/g1";
    {
        let mut tx = ds.begin_write().unwrap();
        for (u, v) in [("n1", "n2"), ("n2", "n3"), ("n3", "n1")] {
            tx.insert(&Quad {
                g: None,
                s: iri(&format!("http://ng.example.org/{u}")),
                p: nn("http://ng.example.org/k"),
                o: iri(&format!("http://ng.example.org/{v}")),
            })
            .unwrap();
            tx.insert(&Quad {
                g: Some(nn(g_name)),
                s: iri(&format!("http://ng.example.org/{u}")),
                p: nn("http://ng.example.org/k"),
                o: iri(&format!("http://ng.example.org/{v}")),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let stats: Arc<dyn StatisticsProvider> = Arc::new(HighFanoutRingStats::uniform(5_000));
    let n_named = assert_disk_parity(
        &ds,
        "PREFIX : <http://ng.example.org/> SELECT ?a ?b ?c WHERE { GRAPH <http://ng.example.org/g1> { ?a :k ?b . ?b :k ?c . ?c :k ?a } }",
        stats,
    );
    assert_eq!(n_named, 3);

    // SPARQL UPDATE WHERE 经 TrackingGraph 绝不可绕过读写模式追踪（supports_native_seek_wcoj == false）
    let upd = parse_update(
        "PREFIX : <http://ng.example.org/> INSERT { ?a :triHit ?c } WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }",
    )
    .unwrap();
    execute_update(&ds, &upd).unwrap();
    let g = ds.default_graph().unwrap();
    let hits: Vec<_> = g
        .quads(None, Some(&nn("http://ng.example.org/triHit")), None)
        .collect();
    assert_eq!(hits.len(), 3);
}

#[test]
fn tight_memory_pool_rejects_full_edge_materialization_and_parallel_morsel_wcoj_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 19515, disk_opts_paged()).unwrap();
    let p1 = "http://big.example.org/p1";
    let p2 = "http://big.example.org/p2";
    let p3 = "http://big.example.org/p3";
    {
        let mut tx = ds.begin_write().unwrap();
        // 5000 条有效/干扰边 -> driver_est >= 4096 激活并行 Morsel，且旧全边物化 WCOJ 内存远超 256 KiB
        for i in 0..5_000u32 {
            let a = iri(&format!("http://big.example.org/a_{i:05}"));
            let b = iri(&format!("http://big.example.org/b_{i:05}"));
            tx.insert(&Quad::triple(a.clone(), nn(p1), b.clone()))
                .unwrap();
            if i < 20 {
                let c = iri(&format!("http://big.example.org/c_{i:05}"));
                tx.insert(&Quad::triple(b, nn(p2), c.clone())).unwrap();
                tx.insert(&Quad::triple(c, nn(p3), a)).unwrap();
            } else {
                tx.insert(&Quad::triple(
                    iri(&format!("http://big.example.org/xb_{i:05}")),
                    nn(p2),
                    iri(&format!("http://big.example.org/xc_{i:05}")),
                ))
                .unwrap();
                tx.insert(&Quad::triple(
                    iri(&format!("http://big.example.org/xc_{i:05}")),
                    nn(p3),
                    iri(&format!("http://big.example.org/xd_{i:05}")),
                ))
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let sparql = "PREFIX : <http://big.example.org/> SELECT ?a ?b ?c WHERE { ?a :p1 ?b . ?b :p2 ?c . ?c :p3 ?a }";
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let stats: Arc<dyn StatisticsProvider> = Arc::new(HighFanoutRingStats::uniform(5_000));

    // 1. 256 KiB 全局内存池上限下：旧全边表物化 OOM (GlobalMemoryExhausted)，原位 SeekWcoj 仅 O(depth) 稳健成功！
    let tight_pool = Arc::new(GlobalQueryMemoryPool::new(256 * 1024));
    {
        let lease = tight_pool.try_acquire_lease().unwrap().unwrap();
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 10_000,
            memory_lease: Some(lease),
        });
        let rows = execute_algebra_with_config(&ds, &alg, &routed_cfg(Arc::clone(&stats))).unwrap();
        assert_eq!(rows.len(), 20);
    }
    assert_eq!(tight_pool.used_bytes(), 0);

    // 2. 充足内存池（64 MiB）触发 ParallelSeekWcoj Morsel 并行执行，对拍二进制连接与 0 字节泄漏
    let big_pool = Arc::new(GlobalQueryMemoryPool::new(64 * 1024 * 1024));
    {
        let lease = big_pool.try_acquire_lease().unwrap().unwrap();
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: Some(lease),
        });
        assert_eq!(assert_disk_parity(&ds, sparql, Arc::clone(&stats)), 20);
    }
    assert_eq!(big_pool.used_bytes(), 0);

    // 3. max_records 护栏在并行/串行 WCOJ 均严格阻断超限输出
    {
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 5,
            memory_lease: None,
        });
        let err = execute_algebra_with_config(&ds, &alg, &routed_cfg(stats)).unwrap_err();
        assert!(matches!(err, QueryError::ResourceLimit(_)), "got {err:?}");
    }
}
