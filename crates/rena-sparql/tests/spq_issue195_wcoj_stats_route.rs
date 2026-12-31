//! Issue `#195`（`RENA-QUERY-I195-02`）真实 `MemStatsProvider` 下的 CBO 倾斜环 WCOJ 路由回归测试。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra_with_config, explain_plan, Bindings, ExecConfig};
use rena_sparql::optimize::{MemStatsProvider, StatisticsProvider};
use rena_sparql::parser::parse_query;
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, WriteTx};
use std::sync::Arc;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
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

#[test]
fn real_mem_stats_routes_skewed_bowtie_and_4hop_cycles_to_leapfrog_while_rejecting_1to1() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 19516, opts).unwrap();
    let ns = "http://skew195.example.org/";
    {
        let mut tx = ds.begin_write().unwrap();
        let mut add = |u: String, p: &str, v: String| {
            tx.insert(&Quad::triple(
                iri(&format!("{ns}{u}")),
                nn(&format!("{ns}{p}")),
                iri(&format!("{ns}{v}")),
            ))
            .unwrap();
        };

        // 1. 倾斜领结 3-hop 环 (N=150 -> 22,500 中间元组/步，1 + 3*150 = 451 个真三角形)
        add("ta0".into(), "e1", "tb0".into());
        add("tb0".into(), "e2", "tc0".into());
        add("tc0".into(), "e3", "ta0".into());
        for i in 1..=150u32 {
            add("ta0".into(), "e1", format!("tb{i}"));
            add(format!("ta{i}"), "e1", "tb0".into());
            add("tb0".into(), "e2", format!("tc{i}"));
            add(format!("tb{i}"), "e2", "tc0".into());
            add("tc0".into(), "e3", format!("ta{i}"));
            add(format!("tc{i}"), "e3", "ta0".into());
        }

        // 2. 4-hop 倾斜干扰环 (N=150 -> 每对邻接边 22,500 中间行，仅 5 个闭合真 4-环)
        for k in 0..5u32 {
            add(format!("ca{k}"), "q1", format!("cb{k}"));
            add(format!("cb{k}"), "q2", format!("cc{k}"));
            add(format!("cc{k}"), "q3", format!("cd{k}"));
            add(format!("cd{k}"), "q4", format!("ca{k}"));
        }
        for i in 0..150u32 {
            add(format!("da0_{i}"), "q1", "hub1".into());
            add("hub0".into(), "q1", format!("db1_{i}"));
            add("hub1".into(), "q2", format!("da2_{i}"));
            add(format!("db1_{i}"), "q2", "hub2".into());
            add(format!("da2_{i}"), "q3", "hub3".into());
            add("hub2".into(), "q3", format!("dz3_{i}"));
            add("hub3".into(), "q4", format!("db0_{i}"));
            add(format!("da3_{i}"), "q4", "hub0".into());
        }

        // 3. 100 组 1-to-1 独立三角形（无倾斜，必须保留走二元 Join 不误路由 Leapfrog）
        for i in 0..100u32 {
            add(format!("ua_{i}"), "u1", format!("ub_{i}"));
            add(format!("ub_{i}"), "u2", format!("uc_{i}"));
            add(format!("uc_{i}"), "u3", format!("ua_{i}"));
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let stats: Arc<dyn StatisticsProvider + Send + Sync> =
        Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    let cfg_w = ExecConfig {
        stats: Some(Arc::clone(&stats)),
        ..ExecConfig::default()
    };
    let cfg_b = ExecConfig {
        stats: Some(stats),
        disable_wcoj: true,
        ..ExecConfig::default()
    };

    for (sparql, expected_rows) in [
        (
            format!("PREFIX : <{ns}> SELECT ?a ?b ?c WHERE {{ ?a :e1 ?b . ?b :e2 ?c . ?c :e3 ?a }}"),
            451usize,
        ),
        (
            format!("PREFIX : <{ns}> SELECT ?a ?b ?c ?d WHERE {{ ?a :q1 ?b . ?b :q2 ?c . ?c :q3 ?d . ?d :q4 ?a }}"),
            5usize,
        ),
    ] {
        let alg = algebra::translate(&parse_query(&sparql).unwrap()).unwrap();
        let plan = explain_plan(&ds, &alg, &cfg_w).unwrap();
        assert!(
            plan.contains("\"op\":\"Leapfrog\""),
            "expected Leapfrog under real MemStatsProvider: {plan}"
        );
        let routed = execute_algebra_with_config(&ds, &alg, &cfg_w).unwrap();
        let binary = execute_algebra_with_config(&ds, &alg, &cfg_b).unwrap();
        assert_eq!(routed.len(), expected_rows);
        assert_eq!(norm_rows(&routed), norm_rows(&binary));
    }

    let q_1to1 =
        format!("PREFIX : <{ns}> SELECT ?a ?b ?c WHERE {{ ?a :u1 ?b . ?b :u2 ?c . ?c :u3 ?a }}");
    let alg_1to1 = algebra::translate(&parse_query(&q_1to1).unwrap()).unwrap();
    let plan_1to1 = explain_plan(&ds, &alg_1to1, &cfg_w).unwrap();
    assert!(
        !plan_1to1.contains("\"op\":\"Leapfrog\""),
        "1-to-1 triangles must stay on binary join: {plan_1to1}"
    );
    let rows_1to1 = execute_algebra_with_config(&ds, &alg_1to1, &cfg_w).unwrap();
    assert_eq!(rows_1to1.len(), 100);
}
