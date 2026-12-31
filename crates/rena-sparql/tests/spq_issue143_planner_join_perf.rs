//! #143 计划器 / 连接 / 开放谓语 / UNION 早停与 W3C 边界等价回归锁。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{
    execute_compiled_select_ask, execute_query_with_config, explain_plan, physical, Bindings,
    CompiledSelectAskPlan, ExecConfig, QueryResult,
};
use rena_sparql::optimize::{MemStatsProvider, StatisticsProvider};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};
use std::collections::BTreeMap;
use std::sync::Arc;

const GRAPH_DATA: &str = "urn:tq:data";
const GRAPH_OTHER: &str = "urn:tq:other";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const NS: &str = "https://novelos.dev/ns/";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn iri(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lang_lit(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
}

fn q_in(g: Option<&str>, s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: g.map(nn),
        s: iri(s),
        p: nn(p),
        o,
    }
}

fn seed_corpus(ds_mem: &MemoryDataset, ds_disk: &DiskDataset) {
    let mut quads = Vec::new();
    let entity_types = ["Character", "Anomaly", "Location", "Object", "Faction"];
    let rel_types = ["RelationshipClaim", "WorldRelation", "Alliance", "Rivalry"];
    let world_types = [
        "WorldRule",
        "Era",
        "Realm",
        "Faction",
        "Location",
        "Object",
        "Anomaly",
        "Character",
    ];

    for ch in 1..=80usize {
        for ty in entity_types {
            let s = format!("{NS}{ty}/{ch:03}");
            quads.push(q_in(
                Some(GRAPH_DATA),
                &s,
                RDF_TYPE,
                iri(&format!("{NS}{ty}")),
            ));
            quads.push(q_in(
                Some(GRAPH_DATA),
                &s,
                &format!("{NS}name"),
                lit(&format!("{ty}-Name-{ch:03}")),
            ));
            if ch % 3 == 0 {
                quads.push(q_in(
                    Some(GRAPH_DATA),
                    &s,
                    &format!("{NS}label"),
                    lit(&format!("{ty}-Label-{ch:03}")),
                ));
            }
            if ch % 11 == 0 {
                quads.push(q_in(
                    Some(GRAPH_DATA),
                    &s,
                    &format!("{NS}alias"),
                    lang_lit(&format!("Alias{ch}"), if ch % 2 == 0 { "en" } else { "EN" }),
                ));
            }
        }
        for rty in rel_types {
            let s = format!("{NS}{rty}/{ch:03}");
            quads.push(q_in(
                Some(GRAPH_DATA),
                &s,
                RDF_TYPE,
                iri(&format!("{NS}{rty}")),
            ));
            quads.push(q_in(
                Some(GRAPH_DATA),
                &s,
                &format!("{NS}name"),
                lit(&format!("{rty}-{ch:03}")),
            ));
            quads.push(q_in(
                Some(GRAPH_DATA),
                &s,
                &format!("{NS}weight"),
                lit(&format!("{ch}")),
            ));
        }
    }
    // 部分实体跨图与默认图（确保 ?w a ?type 测试覆盖多类与 FILTER）
    for (idx, wty) in world_types.iter().enumerate() {
        let s = format!("{NS}WorldItem/{idx:02}");
        quads.push(q_in(
            Some(GRAPH_DATA),
            &s,
            RDF_TYPE,
            iri(&format!("{NS}{wty}")),
        ));
        quads.push(q_in(
            Some(GRAPH_DATA),
            &s,
            &format!("{NS}title"),
            lit(&format!("WorldTitle-{idx}")),
        ));
    }
    quads.push(q_in(
        Some(GRAPH_OTHER),
        &format!("{NS}Other/1"),
        RDF_TYPE,
        iri(&format!("{NS}Character")),
    ));
    quads.push(q_in(
        Some(GRAPH_OTHER),
        &format!("{NS}Other/1"),
        &format!("{NS}name"),
        lit("OtherGraphName"),
    ));
    quads.push(q_in(
        None,
        &format!("{NS}Def/1"),
        RDF_TYPE,
        iri(&format!("{NS}DefEntity")),
    ));
    quads.push(q_in(
        None,
        &format!("{NS}Def/1"),
        &format!("{NS}name"),
        lit("DefName"),
    ));

    let mut mtx = ds_mem.begin_write().expect("mem tx");
    let mut dtx = ds_disk.begin_write().expect("disk tx");
    for q in &quads {
        mtx.insert(q).expect("mem insert");
        dtx.insert(q).expect("disk insert");
    }
    mtx.commit().expect("mem commit");
    dtx.commit().expect("disk commit");
    ds_disk.checkpoint().expect("disk checkpoint");
}

fn canonical_term_for_test(t: &Term) -> Term {
    match t {
        Term::Literal(l) => match &l.lang {
            Some(lang) => Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.clone(),
                lang: Some(lang.to_ascii_lowercase()),
                dir: l.dir,
            }),
            None => t.clone(),
        },
        _ => t.clone(),
    }
}

fn canonical_rows(rows: &[Bindings]) -> Vec<BTreeMap<String, String>> {
    let mut out: Vec<BTreeMap<String, String>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|(k, v)| (k.clone(), format!("{:?}", canonical_term_for_test(v))))
                .collect()
        })
        .collect();
    out.sort_by_key(|m| format!("{m:?}"));
    out
}

fn run_select<D: Dataset>(ds: &D, sparql: &str, cfg: &ExecConfig) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query_with_config(ds, &alg, cfg).expect("exec") {
        QueryResult::Select(rows) => rows,
        other => panic!("expected Select, got {other:?}"),
    }
}

fn run_unoptimized_mem(ds: &MemoryDataset, sparql: &str, cfg: &ExecConfig) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let vars = q.select_projection_vars().unwrap_or_default();
    let alg = algebra::translate(&q).expect("translate");
    let op = physical::plan(&alg.pattern).expect("raw plan");
    let physical = Arc::new(op);
    let var_layout = Arc::new(rena_sparql::exec::slot::VarLayout::from_plan(
        &physical, &vars,
    ));
    let plan = CompiledSelectAskPlan {
        is_ask: false,
        vars,
        physical,
        var_layout,
        from_default: alg.dataset.default,
        from_named: alg.dataset.named,
        needs_hnsw: false,
        needs_custom_fn: false,
        needs_score: false,
        needs_service: false,
        needs_named_graphs: true,
        needs_now: true,
    };
    let mut exec_cfg = cfg.clone();
    exec_cfg.disable_wcoj = true;
    match execute_compiled_select_ask(ds, &plan, &exec_cfg).expect("raw exec") {
        QueryResult::Select(rows) => rows,
        other => panic!("expected Select, got {other:?}"),
    }
}

#[test]
fn spq_143_matrix_a_b_c_d_f_g_h_k_parity_and_explain() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_mem = MemoryDataset::new(143);
    {
        let disk_init = DiskDataset::open(dir.path(), 143).expect("open disk");
        seed_corpus(&ds_mem, &disk_init);
    }
    let ds_disk = DiskDataset::open(dir.path(), 143).expect("reopen disk");

    let stats: Arc<dyn StatisticsProvider + Send + Sync> = {
        let g = ds_mem.default_graph().expect("g");
        Arc::new(MemStatsProvider::collect(&g))
    };
    let cfg_stats = ExecConfig {
        stats: Some(Arc::clone(&stats)),
        ..Default::default()
    };
    let cfg_none = ExecConfig::default();

    let prefix = format!("PREFIX novel: <{NS}>\n");
    let queries = [
        (
            "A_FROM_VALUES_UNION",
            format!(
                "{prefix}SELECT DISTINCT ?name FROM <{GRAPH_DATA}> WHERE {{ \
                 VALUES ?type {{ novel:Character novel:Anomaly novel:Location novel:Object novel:Faction }} \
                 ?s a ?type . {{ ?s novel:name ?name }} UNION {{ ?s novel:label ?name }} \
                 }} LIMIT 300"
            ),
            true,
            true,
        ),
        (
            "B_FROM_VALUES_NO_UNION",
            format!(
                "{prefix}SELECT DISTINCT ?name FROM <{GRAPH_DATA}> WHERE {{ \
                 VALUES ?type {{ novel:Character novel:Anomaly novel:Location novel:Object novel:Faction }} \
                 ?s a ?type ; novel:name ?name . }} LIMIT 300"
            ),
            true,
            false,
        ),
        (
            "C_GRAPH_VALUES_UNION",
            format!(
                "{prefix}SELECT DISTINCT ?name WHERE {{ GRAPH <{GRAPH_DATA}> {{ \
                 VALUES ?type {{ novel:Character novel:Anomaly novel:Location novel:Object novel:Faction }} \
                 ?s a ?type . {{ ?s novel:name ?name }} UNION {{ ?s novel:label ?name }} \
                 }} }} LIMIT 300"
            ),
            true,
            true,
        ),
        (
            "D_GRAPH_FILTER_NO_UNION",
            format!(
                "{prefix}SELECT ?name WHERE {{ GRAPH <{GRAPH_DATA}> {{ \
                 ?s a ?type ; novel:name ?name . \
                 FILTER(?type IN (novel:Character, novel:Anomaly, novel:Location, novel:Object, novel:Faction)) \
                 }} }} LIMIT 300"
            ),
            true,
            false,
        ),
        (
            "F_FROM_VALUES_PO_REORDERED",
            format!(
                "{prefix}SELECT ?rel ?type ?p ?o FROM <{GRAPH_DATA}> WHERE {{ \
                 VALUES ?type {{ novel:RelationshipClaim novel:WorldRelation novel:Alliance novel:Rivalry }} \
                 ?rel ?p ?o . ?rel a ?type . }} LIMIT 12000"
            ),
            false,
            false,
        ),
        (
            "G_GRAPH_VALUES_PO",
            format!(
                "{prefix}SELECT ?rel ?type ?p ?o WHERE {{ GRAPH <{GRAPH_DATA}> {{ \
                 VALUES ?type {{ novel:RelationshipClaim novel:WorldRelation novel:Alliance novel:Rivalry }} \
                 ?rel a ?type ; ?p ?o . }} }} LIMIT 12000"
            ),
            false,
            false,
        ),
        (
            "H_GRAPH_FILTER_PO",
            format!(
                "{prefix}SELECT ?rel ?type ?p ?o WHERE {{ GRAPH <{GRAPH_DATA}> {{ \
                 ?rel ?p ?o . ?rel a ?type . \
                 FILTER(?type IN (novel:RelationshipClaim, novel:WorldRelation, novel:Alliance, novel:Rivalry)) \
                 }} }} LIMIT 12000"
            ),
            false,
            false,
        ),
        (
            "K_WORLD_VALUES_PO",
            format!(
                "{prefix}SELECT ?w ?type ?p ?o WHERE {{ GRAPH <{GRAPH_DATA}> {{ \
                 VALUES ?type {{ novel:WorldRule novel:Era novel:Realm novel:Faction novel:Location novel:Object novel:Anomaly novel:Character }} \
                 ?w a ?type ; ?p ?o . }} }} LIMIT 20000"
            ),
            false,
            false,
        ),
    ];

    for (name, sparql, is_limit_subset, must_have_shared_union_keys) in &queries {
        let q = parse_query(sparql).expect("parse");
        let alg = algebra::translate(&q).expect("translate");
        let plan_json = explain_plan(&ds_disk, &alg, &cfg_stats).expect("explain");
        assert!(
            !plan_json.contains("\"algorithm\":\"IndexNestedLoop { keys: [] }\""),
            "{name} unexpectedly produced empty join keys in plan: {plan_json}"
        );
        if *must_have_shared_union_keys {
            assert!(
                plan_json.contains("\"op\":\"Union\""),
                "{name} expected Union plan: {plan_json}"
            );
        }
        if name.ends_with("_PO_REORDERED") || name.ends_with("_PO") {
            let pos_type = plan_json.find(RDF_TYPE).expect("rdf:type scan in plan");
            let pos_open = plan_json
                .find("Iri(\\\"?p\\\")")
                .expect("open ?p scan in plan");
            assert!(
                pos_type < pos_open,
                "{name} must scan rdf:type before open predicate ?p: {plan_json}"
            );
        }

        let r_disk_stats = run_select(&ds_disk, sparql, &cfg_stats);
        let r_disk_none = run_select(&ds_disk, sparql, &cfg_none);
        let r_mem_stats = run_select(&ds_mem, sparql, &cfg_stats);
        let r_mem_none = run_select(&ds_mem, sparql, &cfg_none);

        if *is_limit_subset {
            // LIMIT 300 任意前 300 序依赖流式拉取，校验各路均满额 300 且每行都来自全量（无 LIMIT）集合
            assert_eq!(r_disk_stats.len(), 300, "{name} disk stats count");
            assert_eq!(r_disk_none.len(), 300, "{name} disk none count");
            assert_eq!(r_mem_stats.len(), 300, "{name} mem stats count");
            assert_eq!(r_mem_none.len(), 300, "{name} mem none count");
            let no_limit = sparql.rsplit_once("LIMIT").expect("limit").0;
            let full = canonical_rows(&run_unoptimized_mem(&ds_mem, no_limit, &cfg_none));
            for (tag, res) in [
                ("disk_stats", &r_disk_stats),
                ("disk_none", &r_disk_none),
                ("mem_stats", &r_mem_stats),
                ("mem_none", &r_mem_none),
            ] {
                let got = canonical_rows(res);
                assert!(
                    got.iter().all(|row| full.contains(row)),
                    "{name} ({tag}) emitted row outside full unoptimized result set"
                );
                if sparql.contains("SELECT DISTINCT") {
                    let unique: std::collections::BTreeSet<_> = got.iter().cloned().collect();
                    assert_eq!(unique.len(), 300, "{name} ({tag}) lost distinctness");
                }
            }
        } else {
            let expected = canonical_rows(&run_unoptimized_mem(&ds_mem, sparql, &cfg_none));
            assert_eq!(
                canonical_rows(&r_disk_stats),
                expected,
                "{name} disk stats parity"
            );
            assert_eq!(
                canonical_rows(&r_disk_none),
                expected,
                "{name} disk none parity"
            );
            assert_eq!(
                canonical_rows(&r_mem_stats),
                expected,
                "{name} mem stats parity"
            );
            assert_eq!(
                canonical_rows(&r_mem_none),
                expected,
                "{name} mem none parity"
            );
            assert!(!expected.is_empty(), "{name} should return non-empty rows");
        }
    }
}

#[test]
fn spq_143_values_undef_hash_join_and_optional_hash_buckets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_mem = MemoryDataset::new(143);
    let ds_disk = DiskDataset::open(dir.path(), 143).expect("open disk");

    let mut quads = Vec::new();
    for i in 1..=160u32 {
        let s = format!("{NS}Item/{i:03}");
        quads.push(q_in(
            None,
            &s,
            &format!("{NS}k1"),
            lit(&format!("A{}", i % 7)),
        ));
        quads.push(q_in(
            None,
            &s,
            &format!("{NS}k2"),
            lit(&format!("B{}", i % 5)),
        ));
        if i % 2 == 0 {
            let mid = format!("{NS}Mid/{i:03}");
            quads.push(q_in(None, &s, &format!("{NS}link"), iri(&mid)));
            quads.push(q_in(None, &mid, &format!("{NS}tag"), lit(&format!("T{i}"))));
        }
    }
    {
        let mut mtx = ds_mem.begin_write().unwrap();
        let mut dtx = ds_disk.begin_write().unwrap();
        for q in &quads {
            mtx.insert(q).unwrap();
            dtx.insert(q).unwrap();
        }
        mtx.commit().unwrap();
        dtx.commit().unwrap();
    }
    ds_disk.checkpoint().unwrap();

    // 1. VALUES 含 UNDEF：部分键未绑定时的 Hash Join 语义（UNDEF 兼容任意绑定值）
    let q_undef = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?a ?b ?s WHERE {{ \
           VALUES (?a ?b) {{ (\"A1\" UNDEF) (UNDEF \"B2\") (\"A3\" \"B4\") }} \
           {{ ?s novel:k1 ?a . ?s novel:k2 ?b }} \
         }}"
    );
    let cfg = ExecConfig::default();
    let expected = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_undef, &cfg));
    assert!(!expected.is_empty());
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_undef, &cfg)),
        expected
    );
    assert_eq!(
        canonical_rows(&run_select(&ds_mem, &q_undef, &cfg)),
        expected
    );

    // 2. 左行数 >128 + 首行部分变量未绑定 + 多三元组 OPTIONAL 走 W3C 安全哈希分桶
    let q_opt = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?s ?mid ?tag WHERE {{ \
           ?s novel:k1 ?v1 . \
           OPTIONAL {{ ?s novel:link ?mid . ?mid novel:tag ?tag }} \
         }}"
    );
    let expected_opt = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_opt, &cfg));
    assert_eq!(expected_opt.len(), 160);
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_opt, &cfg)),
        expected_opt
    );
    assert_eq!(
        canonical_rows(&run_select(&ds_mem, &q_opt, &cfg)),
        expected_opt
    );

    // 首行可选变量缺失 + 后续行绑定的 OPTIONAL 哈希分桶边界
    let q_opt_asym = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?s ?mid ?tag WHERE {{ \
           {{ ?s novel:k1 ?v1 . OPTIONAL {{ ?s novel:link ?mid }} }} \
           OPTIONAL {{ ?mid novel:tag ?tag . ?s novel:k2 ?v2 }} \
         }}"
    );
    let expected_asym = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_opt_asym, &cfg));
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_opt_asym, &cfg)),
        expected_asym
    );
    assert_eq!(
        canonical_rows(&run_select(&ds_mem, &q_opt_asym, &cfg)),
        expected_asym
    );
}

#[test]
fn spq_143_large_minus_inverted_index_and_graph_var_exclusion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_mem = MemoryDataset::new(143);
    let ds_disk = DiskDataset::open(dir.path(), 143).expect("open disk");

    let g1 = "urn:minus:g1";
    let g2 = "urn:minus:g2";
    let mut mtx = ds_mem.begin_write().unwrap();
    let mut dtx = ds_disk.begin_write().unwrap();
    for g in [g1, g2] {
        for i in 0..40u32 {
            let s = format!("{NS}m/{i:02}");
            let mut ins = |q: Quad| {
                mtx.insert(&q).unwrap();
                dtx.insert(&q).unwrap();
            };
            ins(q_in(
                Some(g),
                &s,
                &format!("{NS}item"),
                lit(&format!("item-{i:02}")),
            ));
            if i % 3 == 0 {
                ins(q_in(
                    Some(g),
                    &s,
                    &format!("{NS}tag"),
                    lang_lit(&format!("keep-{i}"), "EN"),
                ));
            }
            if g == g1 && i % 2 == 0 {
                // 在 g1 中排除部分 ?s；另有零共享变量右行 (?other) 绝对不能误排除
                ins(q_in(
                    Some(g),
                    &s,
                    &format!("{NS}dropTag"),
                    lang_lit(&format!("keep-{i}"), "en"),
                ));
            }
            ins(q_in(
                Some(g),
                &format!("{NS}unrelated/{i:02}"),
                &format!("{NS}unrelatedPred"),
                lit("z"),
            ));
        }
    }
    mtx.commit().unwrap();
    dtx.commit().unwrap();
    ds_disk.checkpoint().unwrap();

    // 乘积 >256 触发倒排索引；覆盖零共享变量右支 + GRAPH ?g 排除 + @lang 大小写无关等价
    let q_minus = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?g ?s ?v WHERE {{ \
           GRAPH ?g {{ \
             {{ ?s novel:item ?v . OPTIONAL {{ ?s novel:tag ?t }} }} \
             MINUS \
             {{ {{ ?s novel:dropTag ?t }} UNION {{ ?z novel:unrelatedPred \"z\" }} }} \
           }} \
         }}"
    );
    let cfg = ExecConfig::default();
    let expected = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_minus, &cfg));
    assert!(!expected.is_empty());
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_minus, &cfg)),
        expected
    );
    assert_eq!(
        canonical_rows(&run_select(&ds_mem, &q_minus, &cfg)),
        expected
    );
}

#[test]
fn spq_143_empty_left_non_silent_service_errors_and_silent_ok() {
    let ds = MemoryDataset::new(143);
    let cfg = ExecConfig::default(); // service_executor = None

    // 右支顶层包含 SERVICE(FILTER/Join 左侧) 时，左支为空也必须维持非 SILENT SERVICE 报错语义（不误短路）
    let q_err = "SELECT ?s ?z WHERE { VALUES ?s {} { SERVICE <urn:missing> { ?s <urn:q> ?z } . FILTER(BOUND(?s)) } }";
    let parsed = parse_query(q_err).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let err = execute_query_with_config(&ds, &alg, &cfg)
        .expect_err("non-silent SERVICE must still error when joined with empty left");
    assert!(
        !format!("{err:?}").is_empty(),
        "expected non-empty error for non-silent SERVICE"
    );

    let q_silent = "SELECT ?s ?z WHERE { VALUES ?s {} { SERVICE SILENT <urn:missing> { ?s <urn:q> ?z } . FILTER(BOUND(?s)) } }";
    let rows = run_select(&ds, q_silent, &cfg);
    assert!(rows.is_empty());
}

#[test]
fn spq_143_bound_var_predicate_lang_fallback_and_capped_distinct_filter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_mem = MemoryDataset::new(143);
    let ds_disk = DiskDataset::open(dir.path(), 143).expect("open disk");

    let mut mtx = ds_mem.begin_write().unwrap();
    let mut dtx = ds_disk.begin_write().unwrap();
    let mut ins = |q: Quad| {
        mtx.insert(&q).unwrap();
        dtx.insert(&q).unwrap();
    };
    let p_target = format!("{NS}targetPred");
    let p_a = format!("{NS}alpha");
    let p_b = format!("{NS}beta");
    let p_a_iri = iri(&p_a);
    let p_b_iri = iri(&p_b);

    ins(q_in(
        Some(GRAPH_DATA),
        &format!("{NS}cfg/1"),
        &p_target,
        p_a_iri.clone(),
    ));
    ins(q_in(
        Some(GRAPH_DATA),
        &format!("{NS}cfg/2"),
        &p_target,
        p_b_iri.clone(),
    ));
    for i in 1..=20u32 {
        let s = format!("{NS}E/{i:02}");
        ins(q_in(
            Some(GRAPH_DATA),
            &s,
            RDF_TYPE,
            lang_lit("Kind", if i % 2 == 0 { "en" } else { "EN" }),
        ));
        ins(q_in(Some(GRAPH_DATA), &s, &p_a, lit(&format!("va-{i}"))));
        ins(q_in(
            Some(GRAPH_DATA),
            &s,
            &p_b,
            lit(&format!("vb-{}", i % 4)),
        ));
        ins(q_in(
            Some(GRAPH_DATA),
            &s,
            &format!("{NS}extra"),
            lang_lit("Meta", "fr-FR"),
        ));
    }
    mtx.commit().unwrap();
    dtx.commit().unwrap();
    ds_disk.checkpoint().unwrap();

    let stats: Arc<dyn StatisticsProvider + Send + Sync> = {
        let g = ds_mem.default_graph().unwrap();
        Arc::new(MemStatsProvider::collect(&g))
    };
    let cfg = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };

    // 1. 变量谓语 ?p 来自前序三元组绑定 -> EXPLAIN keys 须含 Variable("p")（无前导 `?`）
    let q_bound_p = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?s ?p ?o WHERE {{ GRAPH <{GRAPH_DATA}> {{ ?cfg novel:targetPred ?p . ?s ?p ?o }} }}"
    );
    let parsed = parse_query(&q_bound_p).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let plan = explain_plan(&ds_disk, &alg, &cfg).unwrap();
    assert!(
        plan.contains("Variable(\\\"p\\\")"),
        "expected stripped ?p join key in plan: {plan}"
    );
    let exp_p = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_bound_p, &cfg));
    assert_eq!(exp_p.len(), 40);
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_bound_p, &cfg)),
        exp_p
    );

    // 2. VALUES 绑定 @EN 反向主语直查回退 + 开放谓语 ?s ?p ?o 直查一致性
    let q_lang_rev = format!(
        "PREFIX novel: <{NS}> \
         SELECT ?s ?p ?o WHERE {{ \
           VALUES ?lbl {{ \"Kind\"@en }} \
           GRAPH <{GRAPH_DATA}> {{ ?s a ?lbl . ?s ?p ?o }} \
         }}"
    );
    let exp_lang = canonical_rows(&run_unoptimized_mem(&ds_mem, &q_lang_rev, &cfg));
    assert_eq!(exp_lang.len(), 80);
    assert_eq!(
        canonical_rows(&run_select(&ds_disk, &q_lang_rev, &cfg)),
        exp_lang
    );

    // 3. CappedPuller: SELECT DISTINCT + FILTER + VALUES + UNION + OFFSET + LIMIT 多批次缓冲对拍
    let q_capped_distinct = format!(
        "PREFIX novel: <{NS}> \
         SELECT DISTINCT ?o WHERE {{ \
           VALUES ?p {{ <{p_a}> <{p_b}> }} \
           GRAPH <{GRAPH_DATA}> {{ \
             {{ ?s ?p ?o }} UNION {{ ?s <{p_b}> ?o }} \
             FILTER(STRSTARTS(STR(?o), \"v\")) \
           }} \
         }} OFFSET 2 LIMIT 5"
    );
    let got_capped = canonical_rows(&run_select(&ds_disk, &q_capped_distinct, &cfg));
    assert_eq!(got_capped.len(), 5);
    let q_full = q_capped_distinct.split("OFFSET").next().unwrap();
    let full_distinct = canonical_rows(&run_select(&ds_disk, q_full, &cfg));
    assert!(got_capped.iter().all(|row| full_distinct.contains(row)));
}
