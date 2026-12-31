//! Update 数据操作执行（批 E T2；ADR-E2 逐操作原子 / ADR-E3 物化+先删后插 / ADR-E6 WITH）
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::parse_update;
use rena_sparql::update::{execute_update, execute_update_with_hook};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

const EX: &str = "PREFIX : <http://example.org/>\n";

fn default_count(ds: &MemoryDataset) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .count()
}

fn graph_count(ds: &MemoryDataset, iri: &str) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(&NamedNode::new(iri.to_string()), None, None, None)
        .count()
}

fn run(ds: &MemoryDataset, text: &str) {
    let u = parse_update(text).expect("parse_update");
    execute_update(ds, &u).expect("execute_update");
}

fn term_iri(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        other => panic!("应为 IRI: {other:?}"),
    }
}

// 覆盖:批 E 出口「写后读一致性」（INT-009 库级前身）+ SPQ-021 执行侧
#[test]
fn insert_data_write_read_visible() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :p 1 . :a :q \"x\"@zh }}"),
    );
    assert_eq!(default_count(&ds), 2, "INSERT DATA 提交后读视图立即可见");
}

// 覆盖:#债36（P1-I T3 补丁轮）查询侧归一——INSERT DATA 的 `"pei"^^xsd:string`
// 落库为 canonical simple literal（datatype None；RDF 1.1 §3.3 plain ≡ xsd:string），
// plain 字面量 pattern 与之 derived 判等（修复前 Some(xsd:string) ≠ None，历史差分
// 差分 q02/q14-q17/u03 豁免根因）
#[test]
fn insert_data_xsd_string_lands_canonical() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!(
            "{EX}INSERT DATA {{ :a :characterId \"pei\"^^<http://www.w3.org/2001/XMLSchema#string> }}"
        ),
    );
    let g = ds.default_graph().expect("default_graph");
    let objs: Vec<Term> = g.quads(None, None, None).map(|q| q.o.clone()).collect();
    assert_eq!(objs.len(), 1);
    assert_eq!(
        objs[0],
        Term::Literal(rena_rdf::term::Literal {
            lexical: "pei".into(),
            datatype: None,
            lang: None,

            dir: None,
        }),
        "xsd:string 类型字面量落库应为 canonical simple literal（#债36）"
    );
}

// 覆盖:SPQ-021 执行侧（GRAPH 限定落入命名图，默认图不串扰）
#[test]
fn insert_data_named_graph() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :p 1 }} :a :p 2 }}"),
    );
    assert_eq!(default_count(&ds), 1);
    assert_eq!(graph_count(&ds, "http://example.org/g1"), 1);
}

// 覆盖:SPQ-022 执行侧（DELETE DATA 仅删目标；删除不存在的 quad 幂等不报错）
#[test]
fn delete_data_removes_only_target() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a :p 1 . :a :q 2 }}"));
    run(&ds, &format!("{EX}DELETE DATA {{ :a :p 1 }}"));
    assert_eq!(default_count(&ds), 1);
    run(&ds, &format!("{EX}DELETE DATA {{ :a :p 1 }}"));
    assert_eq!(default_count(&ds), 1, "删除不存在的 quad 应幂等 no-op");
}

// 覆盖:SPQ-024 执行侧（DELETE WHERE 模板即模式）
#[test]
fn delete_where_removes_matches() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :knows :b . :a :knows :c . :d :knows :e }}"),
    );
    run(&ds, &format!("{EX}DELETE WHERE {{ :a :knows ?b }}"));
    assert_eq!(default_count(&ds), 1, "仅 :d :knows :e 存活");
}

// 覆盖:SPQ-022/024 解析侧（C2：DELETE 侧 bnode 一律 Parse 拒绝——
// W3C bad-10/11/12 三形态 + syntax-update-54 跨操作标签复用，负语法背书）
#[test]
fn delete_side_bnode_parse_rejected() {
    for bad in [
        "DELETE WHERE { _:a <http://e/p> <http://e/o> }", // bad-10：DELETE WHERE bnode
        "DELETE { <http://e/s> <http://e/p> [] } WHERE { ?x <http://e/p> <http://e/o> }", // bad-11：DELETE 模板匿名 bnode
        "DELETE DATA { _:a <http://e/p> <http://e/o> }", // bad-12：DELETE DATA bnode
    ] {
        assert!(
            parse_update(bad).is_err(),
            "DELETE 侧 bnode 应 Parse 拒绝（非跳过/变量化）: {bad:?}"
        );
    }
    // syntax-update-54：跨操作复用 bnode 标签 → Parse 拒绝（同操作内同标签合法）
    let cross_op = "INSERT DATA { _:b1 <http://e/p> <http://e/o> } ; INSERT DATA { _:b1 <http://e/p> <http://e/o> }";
    assert!(
        parse_update(cross_op).is_err(),
        "跨操作复用 bnode 标签应 Parse 拒绝（syntax-update-54）"
    );
    let same_op =
        "INSERT DATA { _:b1 <http://e/p> <http://e/o> . _:b1 <http://e/q> <http://e/o2> }";
    assert!(
        parse_update(same_op).is_ok(),
        "INSERT DATA 单操作内同标签应合法（insert-data-same-bnode 语义保留）"
    );
}

// 覆盖:I4（bnode fresh 跨请求唯一：全局原子计数器，连续两请求同标签不撞签）
#[test]
fn bnode_fresh_unique_across_requests() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ _:x :p 1 }}"));
    run(&ds, &format!("{EX}INSERT DATA {{ _:x :p 2 }}"));
    let g = ds.default_graph().expect("default_graph");
    let p = NamedNode::new("http://example.org/p");
    let quads: Vec<Quad> = g.quads(None, Some(&p), None).collect();
    assert_eq!(quads.len(), 2);
    assert_ne!(
        quads[0].s, quads[1].s,
        "跨请求同标签 bnode 应为不同 fresh 节点"
    );
}

// 覆盖:SPQ-023 执行侧（DELETE/INSERT 同一快照——halloween problem，功能详细设计 §3.2.7）
#[test]
fn modify_delete_insert_same_snapshot() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :knows :b . :b :knows :c }}"),
    );
    // 快照语义：WHERE 全量物化后先删后插，knows 关系整体翻转且不发散
    run(
        &ds,
        &format!(
            "{EX}DELETE {{ ?a :knows ?b }} INSERT {{ ?b :knows ?a }} WHERE {{ ?a :knows ?b }}"
        ),
    );
    assert_eq!(default_count(&ds), 2, "先删后插同一快照：边数不变");
    let g = ds.default_graph().expect("default_graph");
    let knows = NamedNode::new("http://example.org/knows");
    let pairs: Vec<(String, String)> = g
        .quads(None, Some(&knows), None)
        .map(|q| (term_iri(&q.s), term_iri(&q.o)))
        .collect();
    assert!(pairs.contains(&("http://example.org/b".into(), "http://example.org/a".into())));
    assert!(pairs.contains(&("http://example.org/c".into(), "http://example.org/b".into())));
}

// 覆盖:SPQ-023 执行侧（含未绑定变量的模板三元组静默跳过，SPARQL 1.1 §3.1.3）
#[test]
fn modify_unbound_template_triple_skipped() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a a :T }}"));
    run(
        &ds,
        &format!("{EX}INSERT {{ ?s :p \"hit\" . ?unbound :q ?s }} WHERE {{ ?s a :T }}"),
    );
    let g = ds.default_graph().expect("default_graph");
    let p = NamedNode::new("http://example.org/p");
    let q = NamedNode::new("http://example.org/q");
    assert_eq!(g.quads(None, Some(&p), None).count(), 1);
    assert_eq!(
        g.quads(None, Some(&q), None).count(),
        0,
        "未绑定变量模板应跳过"
    );
}

// 覆盖:SPQ-023 执行侧（INSERT 模板 bnode 行级 + 操作级 fresh，ADR-E3；
// W3C insert-where-same-bnode 裁定：同请求两 INSERT 的同名 bnode 非同一节点）
#[test]
fn modify_insert_bnode_fresh_per_row_and_op() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a a :T . :b a :T }}"));
    run(
        &ds,
        &format!("{EX}INSERT {{ _:x :owner ?s }} WHERE {{ ?s a :T }}"),
    );
    let g = ds.default_graph().expect("default_graph");
    let owner = NamedNode::new("http://example.org/owner");
    let owners: Vec<Quad> = g.quads(None, Some(&owner), None).collect();
    assert_eq!(owners.len(), 2);
    assert_ne!(owners[0].s, owners[1].s, "行级 fresh：两行 bnode 应不同");

    let ds2 = MemoryDataset::new(1);
    run(&ds2, &format!("{EX}INSERT DATA {{ :a :p :o }}"));
    run(
        &ds2,
        &format!(
            "{EX}INSERT {{ GRAPH :g1 {{ _:b :p :o }} }} WHERE {{ :a :p :o }} ; INSERT {{ GRAPH :g2 {{ _:b :p :o }} }} WHERE {{ :a :p :o }}"
        ),
    );
    let g2 = ds2.default_graph().expect("default_graph");
    let g1 = NamedNode::new("http://example.org/g1");
    let gg2 = NamedNode::new("http://example.org/g2");
    let s1: Vec<Quad> = g2.quads_in_graph(&g1, None, None, None).collect();
    let s2: Vec<Quad> = g2.quads_in_graph(&gg2, None, None, None).collect();
    assert_eq!(s1.len(), 1);
    assert_eq!(s2.len(), 1);
    assert_ne!(s1[0].s, s2[0].s, "操作级 fresh：两 INSERT 的 _:b 应不同");
}

// 覆盖:批 E 出口「逐操作原子」（INT-010 库级前身，ADR-E2）：
// 失败操作之前的操作保持已提交（SPARQL 1.1 §3 多操作语义）
#[test]
fn multi_op_partial_failure_keeps_prior_commits() {
    let ds = MemoryDataset::new(1);
    let u = parse_update(&format!(
        "{EX}INSERT DATA {{ :a :p 1 }} ; LOAD <http://remote.invalid/x.ttl>"
    ))
    .expect("parse_update");
    let err = execute_update(&ds, &u);
    assert!(err.is_err(), "非 SILENT 远程 LOAD 应 Unsupported（ADR-E5）");
    assert_eq!(
        default_count(&ds),
        1,
        "失败操作之前的 INSERT DATA 应保持已提交"
    );
}

// 覆盖:SPQ-028 执行侧（WITH 活动图重定向：模板与 WHERE 均命中命名图，ADR-E6）
#[test]
fn modify_with_redirects_active_graph() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :knows :b . :b :p 1 }} }}"),
    );
    run(
        &ds,
        &format!("{EX}WITH :g1 DELETE {{ ?s :p ?o }} WHERE {{ :a :knows ?s . ?s :p ?o }}"),
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        1,
        "WITH 应删除 g1 中 :b :p 1（余 :a :knows :b）"
    );
    assert_eq!(default_count(&ds), 0, "WITH 操作不应触碰默认图");
}

// 覆盖:批 E 决策 ADR-E2（PostWriteHook 接线位：先删后插完成后 commit 前回调，delta 可见）
#[test]
fn hook_receives_delete_insert_deltas() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a :knows :b }}"));
    let u = parse_update(&format!(
        "{EX}DELETE {{ ?a :knows ?b }} INSERT {{ ?b :knows ?a }} WHERE {{ ?a :knows ?b }}"
    ))
    .expect("parse_update");
    let mut captured: Vec<(usize, usize)> = Vec::new();
    {
        let mut hook = |_tx: &mut dyn WriteTx,
                        del: &[Quad],
                        ins: &[Quad]|
         -> Result<(), rena_sparql::QueryError> {
            captured.push((del.len(), ins.len()));
            Ok(())
        };
        execute_update_with_hook(&ds, &u, &mut hook).expect("execute_update_with_hook");
    }
    assert_eq!(
        captured,
        vec![(1, 1)],
        "Modify 应先删 1 后插 1 并经钩子上报 delta"
    );
}

// 覆盖:SPQ-028 执行侧（单 USING 活动图重定向：WHERE 裹 GRAPH 重写，ADR-E6；质量评审 Important1）
#[test]
fn modify_single_using_redirects_where() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :knows :b . :b :p 1 }} }}"),
    );
    // 单 USING <g1>（无 USING NAMED）：WHERE 在 g1 求值，模板无 GRAPH 限定仍落默认图（USING 不影响模板，spec）
    run(
        &ds,
        &format!("{EX}INSERT {{ ?s :p \"hit\" }} USING :g1 WHERE {{ :a :knows ?s }}"),
    );
    let g = ds.default_graph().expect("default_graph");
    let p = NamedNode::new("http://example.org/p");
    let hits: Vec<Quad> = g.quads(None, Some(&p), None).collect();
    assert!(
        hits.iter()
            .any(|q| q.g.is_none() && matches!(&q.o, Term::Literal(l) if l.lexical == "hit")),
        "USING 重定向 WHERE 到 g1 命中 :b，模板落默认图: {hits:?}"
    );
}

// 覆盖:SPQ-028 执行侧（批 J T3 改判：多 USING / USING NAMED 解除 Unsupported——
// 原 ADR-E6 v1 裁剪锁定 Unsupported，T3 数据集 override 落地后按 SPARQL 1.1 §19.4
// 语义实现：多 USING = 默认图并集、USING NAMED = 命名图集替换；此测试由
// modify_multi_using_unsupported 改写为支持态断言，W3C 侧
// basic-update#insert-using-01 为套件锚）
#[test]
fn modify_multi_using_supported() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a :p 1 }}"));
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :p 1 }} GRAPH :g2 {{ :b :p 1 }} }}"),
    );
    // 多 USING：WHERE 在 g1 ∪ g2 并集上求值 → ?s=:a/:b 两行 → 模板落默认图
    run(
        &ds,
        &format!("{EX}INSERT {{ ?s :p 2 }} USING :g1 USING :g2 WHERE {{ ?s :p ?o }}"),
    );
    let g = ds.default_graph().expect("default_graph");
    let p = NamedNode::new("http://example.org/p");
    let twos: Vec<Term> = g
        .quads(None, Some(&p), None)
        .filter(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "2"))
        .map(|q| q.s)
        .collect();
    assert_eq!(twos.len(), 2, "多 USING 并集应命中 :a/:b 两行写入默认图");
    // USING NAMED：默认图为空（无 USING），GRAPH ?g 只枚举命名图集 {g2}
    run(
        &ds,
        &format!("{EX}INSERT {{ ?s :p 3 }} USING NAMED :g2 WHERE {{ GRAPH ?g {{ ?s :p ?o }} }}"),
    );
    let g = ds.default_graph().expect("default_graph");
    let threes: Vec<Term> = g
        .quads(None, Some(&p), None)
        .filter(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "3"))
        .map(|q| q.s)
        .collect();
    assert_eq!(threes.len(), 1, "USING NAMED 应只枚举 g2 命中 :b 一行");
    assert!(
        threes
            .iter()
            .any(|s| matches!(s, Term::NamedNode(n) if n.0 == "http://example.org/b")),
        "USING NAMED 行应为 :b: {threes:?}"
    );
}

#[test]
fn protocol_using_applies_and_rejects_in_body_conflicts() {
    use rena_sparql::{
        apply_protocol_using, execute_update_with_protocol, execute_update_with_protocol_and_hook,
        QueryError,
    };

    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :p 1 }} GRAPH :g2 {{ :b :p 1 }} }}"),
    );

    let upd = parse_update(&format!(
        "{EX}INSERT {{ ?s :tag \"p\" }} WHERE {{ ?s :p 1 }}"
    ))
    .unwrap();
    let untouched = apply_protocol_using(&upd, &[], &[]).unwrap();
    assert_eq!(untouched, upd);

    let default_u = vec!["http://example.org/g1".to_string()];
    let named_u = vec!["http://example.org/g2".to_string()];
    execute_update_with_protocol(&ds, &upd, &default_u, &[]).unwrap();
    let g = ds.default_graph().expect("default_graph");
    let tag_p = NamedNode::new("http://example.org/tag");
    let tagged: Vec<Term> = g.quads(None, Some(&tag_p), None).map(|q| q.s).collect();
    assert_eq!(
        tagged,
        vec![Term::NamedNode(NamedNode::new("http://example.org/a"))]
    );

    let named_upd = parse_update(&format!(
        "{EX}INSERT {{ ?s :tag2 \"n\" }} WHERE {{ GRAPH ?g {{ ?s :p 1 }} }}"
    ))
    .unwrap();
    let mut hook_written = 0usize;
    execute_update_with_protocol_and_hook(&ds, &named_upd, &[], &named_u, &mut |_tx, _del, ins| {
        hook_written += ins.len();
        Ok(())
    })
    .unwrap();
    assert_eq!(hook_written, 1);
    let g = ds.default_graph().expect("default_graph");
    let tag2_p = NamedNode::new("http://example.org/tag2");
    let tagged2: Vec<Term> = g.quads(None, Some(&tag2_p), None).map(|q| q.s).collect();
    assert_eq!(
        tagged2,
        vec![Term::NamedNode(NamedNode::new("http://example.org/b"))]
    );

    for conflicting in [
        format!("{EX}INSERT {{ ?s :x 1 }} USING :g1 WHERE {{ ?s :p 1 }}"),
        format!("{EX}INSERT {{ ?s :x 1 }} USING NAMED :g2 WHERE {{ GRAPH ?g {{ ?s :p 1 }} }}"),
        format!("{EX}WITH :g1 INSERT {{ ?s :x 1 }} WHERE {{ ?s :p 1 }}"),
        format!("{EX}INSERT DATA {{ :z :p 1 }}; WITH :g1 INSERT {{ ?s :x 1 }} WHERE {{ ?s :p 1 }}"),
    ] {
        let cu = parse_update(&conflicting).unwrap();
        let err1 = apply_protocol_using(&cu, &default_u, &[]).unwrap_err();
        assert!(matches!(err1, QueryError::Parse(_)), "{err1:?}");
        let err2 = execute_update_with_protocol(&ds, &cu, &[], &named_u).unwrap_err();
        assert!(matches!(err2, QueryError::Parse(_)), "{err2:?}");
    }
}
