//! SPARQL 1.1 Update 解析正反例（测试设计§2.2 SPQ-021~030 段，批 E T1）
//! 注：SPQ-021 在本文件为 Update 段起始——批 D tests/parse.rs 既有「SPQ-021（PREFIX 展开）」
//! 标注保留不动；用例段归属以测试设计.md §2.2 状态列重映射为准（M2，T6 文档回刷注明）。
use rena_sparql::ast::{GraphRefLit, GraphTarget, TermPat, UpdateOperation};
use rena_sparql::parse_update;

const EX: &str = "PREFIX : <http://example.org/>\n";

// 覆盖:测试设计§2.2 SPQ-021（INSERT DATA：默认图 + GRAPH 限定 + 多操作 `;` 分隔）
#[test]
fn spq021_insert_data_parse() {
    let u = parse_update(&format!(
        "{EX}INSERT DATA {{ :a :p 1 . GRAPH :g1 {{ :b :p \"x\" }} }}"
    ))
    .expect("parse_update");
    assert_eq!(u.operations.len(), 1);
    let UpdateOperation::InsertData { quads } = &u.operations[0] else {
        panic!("应为 InsertData: {:?}", u.operations[0])
    };
    assert_eq!(quads.len(), 2);
    assert!(quads[0].g.is_none(), "默认图 quad 无 GRAPH 限定");
    assert!(
        matches!(&quads[1].g, Some(TermPat::Iri(g)) if g == "http://example.org/g1"),
        "GRAPH :g1 限定应展开为完整 IRI"
    );
    // 多操作 `;` 分隔
    let u2 = parse_update(&format!(
        "{EX}INSERT DATA {{ :a :p 1 }} ; INSERT DATA {{ :a :p 2 }}"
    ))
    .expect("multi-op");
    assert_eq!(u2.operations.len(), 2);
}

// 覆盖:测试设计§2.2 SPQ-022（DELETE DATA 解析 + 反例：DATA 块变量/GRAPH ?g 拒绝）
#[test]
fn spq022_delete_data_parse_and_var_rejected() {
    let u = parse_update(&format!("{EX}DELETE DATA {{ :a :p 1 }}")).expect("parse");
    assert!(matches!(
        u.operations[0],
        UpdateOperation::DeleteData { .. }
    ));
    // 反例（不变量 8：错误返回非 panic）
    assert!(
        parse_update(&format!("{EX}DELETE DATA {{ :a :p ?x }}")).is_err(),
        "DATA 块含变量应 Parse 拒绝"
    );
    assert!(
        parse_update(&format!("{EX}INSERT DATA {{ GRAPH ?g {{ :a :p 1 }} }}")).is_err(),
        "DATA 块 GRAPH ?g 应 Parse 拒绝"
    );
}

// 覆盖:测试设计§2.2 SPQ-023（DELETE/INSERT WHERE 三段 + DELETE 单段）
#[test]
fn spq023_delete_insert_where_parse() {
    let u = parse_update(&format!(
        "{EX}DELETE {{ ?a :knows ?b }} INSERT {{ ?b :knows ?a }} WHERE {{ ?a :knows ?b }}"
    ))
    .expect("parse");
    let UpdateOperation::Modify {
        delete,
        insert,
        with,
        using,
        ..
    } = &u.operations[0]
    else {
        panic!("应为 Modify: {:?}", u.operations[0])
    };
    assert_eq!(delete.len(), 1);
    assert_eq!(insert.len(), 1);
    assert!(with.is_none());
    assert!(using.is_empty());
    // DELETE 单段（无 INSERT 子句）
    let u2 = parse_update(&format!(
        "{EX}DELETE {{ ?a :knows ?b }} WHERE {{ ?a :knows ?b }}"
    ))
    .expect("parse delete-only");
    let UpdateOperation::Modify { delete, insert, .. } = &u2.operations[0] else {
        panic!("应为 Modify")
    };
    assert_eq!(delete.len(), 1);
    assert!(insert.is_empty());
}

// 覆盖:测试设计§2.2 SPQ-024（DELETE WHERE：模板即模式；GRAPH 限定 + GRAPH ?g 模板）
#[test]
fn spq024_delete_where_parse() {
    let u = parse_update(&format!(
        "{EX}DELETE WHERE {{ :a :knows ?b . GRAPH :g {{ ?b :p ?o }} }}"
    ))
    .expect("parse");
    let UpdateOperation::DeleteWhere { quads } = &u.operations[0] else {
        panic!("应为 DeleteWhere")
    };
    assert_eq!(quads.len(), 2);
    assert!(matches!(&quads[1].g, Some(TermPat::Iri(_))));
    // GRAPH ?g 模板合法（QuadPattern 允许 VarOrIri 图名）
    let u2 = parse_update(&format!("{EX}DELETE WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"))
        .expect("graph var template");
    let UpdateOperation::DeleteWhere { quads } = &u2.operations[0] else {
        panic!("应为 DeleteWhere")
    };
    assert!(matches!(&quads[0].g, Some(TermPat::Var(_))));
}

// 覆盖:测试设计§2.2 SPQ-025（LOAD：SILENT + INTO [GRAPH]）
#[test]
fn spq025_load_parse() {
    let u = parse_update("LOAD <http://example.org/data.ttl>").expect("parse");
    let UpdateOperation::Load {
        silent,
        source,
        dest,
    } = &u.operations[0]
    else {
        panic!("应为 Load")
    };
    assert!(!silent);
    assert_eq!(source, "http://example.org/data.ttl");
    assert!(dest.is_none());
    let u2 = parse_update("LOAD SILENT <http://example.org/x> INTO GRAPH <http://example.org/g>")
        .expect("parse silent into");
    let UpdateOperation::Load { silent, dest, .. } = &u2.operations[0] else {
        panic!("应为 Load")
    };
    assert!(*silent);
    assert_eq!(dest.as_deref(), Some("http://example.org/g"));
    // INTO 后 GRAPH 关键字可省略（文法 'INTO' 'GRAPH'? iri）
    let u3 = parse_update("LOAD <http://e/x> INTO <http://e/g>").expect("into without GRAPH");
    assert!(matches!(
        &u3.operations[0],
        UpdateOperation::Load { dest: Some(_), .. }
    ));
}

// 覆盖:测试设计§2.2 SPQ-026（CLEAR/DROP 四图目标 + SILENT）
#[test]
fn spq026_clear_drop_targets_parse() {
    for (text, want) in [
        ("CLEAR DEFAULT", GraphTarget::Default),
        ("CLEAR NAMED", GraphTarget::Named),
        ("CLEAR ALL", GraphTarget::All),
        (
            "CLEAR GRAPH <http://e/g>",
            GraphTarget::Graph("http://e/g".into()),
        ),
        ("CLEAR SILENT ALL", GraphTarget::All),
        ("DROP DEFAULT", GraphTarget::Default),
        (
            "DROP SILENT GRAPH <http://e/g>",
            GraphTarget::Graph("http://e/g".into()),
        ),
    ] {
        let u = parse_update(text).expect(text);
        match &u.operations[0] {
            UpdateOperation::Clear { target, .. } | UpdateOperation::Drop { target, .. } => {
                assert_eq!(*target, want, "{text}");
            }
            other => panic!("{text} 应为 Clear/Drop: {other:?}"),
        }
    }
}

// 覆盖:测试设计§2.2 SPQ-027（CREATE/COPY/MOVE/ADD 图管理解析）
#[test]
fn spq027_graph_management_parse() {
    let u = parse_update("CREATE SILENT GRAPH <http://e/g>").expect("create");
    assert!(
        matches!(&u.operations[0], UpdateOperation::Create { silent: true, graph } if graph == "http://e/g")
    );
    let u = parse_update("COPY DEFAULT TO <http://e/g1>").expect("copy");
    let UpdateOperation::Copy {
        source,
        dest,
        silent,
    } = &u.operations[0]
    else {
        panic!("应为 Copy")
    };
    assert!(!silent);
    assert_eq!(*source, GraphRefLit::Default);
    assert_eq!(*dest, GraphRefLit::Graph("http://e/g1".into()));
    let u = parse_update("MOVE DEFAULT TO <http://e/g1>").expect("move");
    assert!(matches!(
        &u.operations[0],
        UpdateOperation::Move {
            source: GraphRefLit::Default,
            ..
        }
    ));
    let u = parse_update("ADD SILENT GRAPH <http://e/a> TO GRAPH <http://e/b>").expect("add");
    let UpdateOperation::Add {
        silent,
        source,
        dest,
    } = &u.operations[0]
    else {
        panic!("应为 Add")
    };
    assert!(*silent);
    assert_eq!(*source, GraphRefLit::Graph("http://e/a".into()));
    assert_eq!(*dest, GraphRefLit::Graph("http://e/b".into()));
}

// 覆盖:测试设计§2.2 SPQ-028（WITH / USING / USING NAMED 解析 + WITH 与 USING 共存，I2）
#[test]
fn spq028_with_using_parse() {
    let u = parse_update(&format!(
        "{EX}WITH :g1 DELETE {{ ?s ?p ?o }} WHERE {{ :a :knows ?s . ?s :p ?o }}"
    ))
    .expect("with");
    let UpdateOperation::Modify { with, .. } = &u.operations[0] else {
        panic!("应为 Modify")
    };
    assert_eq!(with.as_deref(), Some("http://example.org/g1"));
    let u2 = parse_update(&format!(
        "{EX}INSERT {{ ?s :p \"q\" }} USING :g1 USING NAMED :g2 WHERE {{ ?s ?p ?o }}"
    ))
    .expect("using");
    let UpdateOperation::Modify {
        using, using_named, ..
    } = &u2.operations[0]
    else {
        panic!("应为 Modify")
    };
    assert_eq!(using, &["http://example.org/g1".to_string()]);
    assert_eq!(using_named, &["http://example.org/g2".to_string()]);
    // WITH 与 USING 共存（文法 [32] Modify：UsingClause* 不与 WITH 互斥，
    // W3C syntax-update-32 正语法背书，I2）
    let u3 = parse_update(&format!(
        "{EX}WITH :g DELETE {{ <s> ?p ?o }} INSERT {{ ?s ?p <o> }} USING :g1 USING NAMED :g2 WHERE {{ ?s ?p ?o }}"
    ))
    .expect("with+using coexists (syntax-update-32 form)");
    let UpdateOperation::Modify {
        with,
        using,
        using_named,
        ..
    } = &u3.operations[0]
    else {
        panic!("应为 Modify")
    };
    assert_eq!(with.as_deref(), Some("http://example.org/g"));
    assert_eq!(using, &["http://example.org/g1".to_string()]);
    assert_eq!(using_named, &["http://example.org/g2".to_string()]);
}

// 覆盖:测试设计§2.2 SPQ-029（多操作序列 + 操作间序言 + 逗号多宾语/分号多谓语展开）
#[test]
fn spq029_multi_op_interleaved_prologue_parse() {
    // 文法允许操作间序言，本例自构造（syntax-update-37 实测无 BASE）
    let text = "CREATE GRAPH <http://e/g> ;\nLOAD <http://e/remote> INTO GRAPH <http://e/g> ;\nBASE <http://foo.com/>\nINSERT DATA { GRAPH <http://e/g> { <a> <b> 0, 1, 2 . <c> <d> \"x\"; <e> \"y\" } }";
    let u = parse_update(text).expect("multi-op");
    assert_eq!(u.operations.len(), 3);
    assert!(matches!(&u.operations[0], UpdateOperation::Create { .. }));
    assert!(matches!(&u.operations[1], UpdateOperation::Load { .. }));
    let UpdateOperation::InsertData { quads } = &u.operations[2] else {
        panic!("应为 InsertData")
    };
    assert_eq!(
        quads.len(),
        5,
        "逗号多宾语(3) + 分号多谓语(2) 应展开为 5 条模板"
    );
    assert!(
        quads
            .iter()
            .all(|q| matches!(&q.g, Some(TermPat::Iri(g)) if g == "http://e/g")),
        "GRAPH <http://e/g> 限定应作用于全部模板"
    );
}

// 覆盖:测试设计§2.2 SPQ-030（负语法：返回 Parse 错误非 panic，不变量 8）
#[test]
fn spq030_negative_syntax_returns_parse_error() {
    // 空请求（含仅序言/仅注释）非负语法：文法 [29] 操作部分可选，合法 no-op
    // （W3C syntax-update-38/39/40 正语法背书，批 E T5 修复；原「空请求负语法」锁定有误）
    assert!(
        parse_update("").is_ok_and(|u| u.operations.is_empty()),
        "空请求应解析为零操作 no-op"
    );
    for bad in [
        "INSERT { <http://e/a> <http://e/b> <http://e/c> }", // 缺 WHERE
        "DELETE { ?s ?p ?o }",                               // 缺 WHERE
        "CLEAR",                                             // 缺图目标
        "COPY DEFAULT",                                      // 缺 TO
        "CREATE <http://e/g>",                               // 缺 GRAPH 关键字
        "LOAD",                                              // 缺源 IRI
        "INSERT DATA { ?s <http://e/p> <http://e/o> }",      // DATA 块变量
    ] {
        assert!(
            parse_update(bad).is_err(),
            "负语法应返回 Parse 错误（非 panic）: {bad:?}"
        );
    }
}

// 覆盖:测试设计§2.2 SPQ-030（C2/I1 负语法锁死，质量评审 Minor2）
#[test]
fn spq030_c2_i1_negative_syntax_locked() {
    for bad in [
        // bad-10：DELETE WHERE 模板含 bnode 标签
        "DELETE WHERE { _:a <http://e/p> <http://e/o> }",
        // bad-11：DELETE 模板含匿名 bnode `[]`
        "DELETE { <http://e/s> <http://e/p> [] } WHERE { <http://e/s> <http://e/p> ?o }",
        // bad-12：DELETE DATA 含 bnode
        "DELETE DATA { _:a <http://e/p> <http://e/o> }",
        // syntax-update-54：bnode 标签跨操作复用
        "INSERT DATA { _:b1 <http://e/p> <http://e/o> } ; INSERT DATA { _:b1 <http://e/p> <http://e/o> }",
        // bad-07：操作间缺 `;`
        "INSERT DATA { <http://e/a> <http://e/p> 1 } INSERT DATA { <http://e/a> <http://e/p> 2 }",
        // bad-08：操作间连续 `;;`
        "INSERT DATA { <http://e/a> <http://e/p> 1 } ;; INSERT DATA { <http://e/a> <http://e/p> 2 }",
    ] {
        assert!(
            parse_update(bad).is_err(),
            "C2/I1 负语法应返回 Parse 错误（非 panic）: {bad:?}"
        );
    }
    // 对照正例不回归：单操作内同标签共享同一 bnode 合法
    assert!(
        parse_update(
            "INSERT DATA { _:b1 <http://e/p> <http://e/o> . _:b1 <http://e/q> <http://e/r> }"
        )
        .is_ok(),
        "单操作内同标签共享应解析成功"
    );
}
