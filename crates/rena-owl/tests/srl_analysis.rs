//! SRL-023~029 L1 行为锁（批 S T3，ADR-S3）——良构性 + 依赖图/分层算法逐锚锁
//!
//! 逐套件文件语义点锚定（wellformed-bad-NN / stratification-bad-NN）；套件全量绿
//! 由 conf_srl12_006/007 runner 承担。

use rena_owl::srl::{check_wellformed, parse_ruleset, stratify_ruleset};

fn wf_ok(text: &str) {
    let rs = parse_ruleset(text).unwrap();
    check_wellformed(&rs).unwrap_or_else(|e| panic!("应良构: {e}\n---\n{text}"));
}

fn wf_err(text: &str) -> String {
    let rs = parse_ruleset(text).unwrap();
    match check_wellformed(&rs) {
        Ok(_) => panic!("应拒却通过:\n{text}"),
        Err(e) => e.to_string(),
    }
}

fn strat_ok(text: &str) -> Vec<rena_owl::srl::Stratum> {
    let rs = parse_ruleset(text).unwrap();
    stratify_ruleset(&rs).unwrap_or_else(|e| panic!("应可分层: {e}\n---\n{text}"))
}

fn strat_err(text: &str) -> String {
    let rs = parse_ruleset(text).unwrap();
    match stratify_ruleset(&rs) {
        Ok(l) => panic!("应拒却分层成功 {l:?}:\n{text}"),
        Err(e) => e.to_string(),
    }
}

/// 覆盖：SRL-023 良构正形态四件（wellformed-01~04：纯模式 / FILTER 后置 /
/// SET 引入新变量入流 / NOT 后继续使用先绑变量）
#[test]
fn srl023_wellformed_positive_forms() {
    wf_ok("PREFIX : <http://example>\nRULE { ?s ?p ?o } WHERE { ?s ?p ?o }");
    wf_ok("PREFIX : <http://example>\nRULE { ?s ?p ?o } WHERE { ?s ?p ?o . FILTER(?o < 50) }");
    wf_ok("PREFIX : <http://example/>\nRULE { ?s ?p ?o } WHERE { ?s :p ?o . SET ( ?p := :p ) }");
    wf_ok(
        "PREFIX : <http://example/>\nRULE { ?s ?p ?o } WHERE { ?s :p :z . NOT { ?s :q ?y } ?s :q ?o SET(?p := :p) }",
    );
}

/// 覆盖：SRL-024 良构负形态四件（bad-01 赋值变量已在流 / bad-02 双重赋值同变量 /
/// bad-03 FILTER 变量先于绑定 / bad-04 头变量未在体绑定）
#[test]
fn srl024_wellformed_negative_forms() {
    let e =
        wf_err("PREFIX : <http://example/>\nRULE { ?s ?p ?o } WHERE { ?s ?p ?o SET(?o := 123) }");
    assert!(
        e.contains("?o") || e.contains("流中"),
        "bad-01 须指认赋值变量: {e}"
    );
    let e =
        wf_err("PREFIX : <http://example/>\nRULE { :s :p ?x } WHERE { SET(?x := 1) SET(?x := 1) }");
    assert!(e.contains("?x"), "bad-02 须指认: {e}");
    let e =
        wf_err("PREFIX : <http://example/>\nRULE { ?s ?p ?o } WHERE { FILTER(?o < 50) ?s ?p ?o }");
    assert!(e.contains("FILTER"), "bad-03 须指认 FILTER: {e}");
    let e = wf_err("PREFIX : <http://example/>\nRULE { ?s ?p ?o } WHERE { ?s ?p ?z }");
    assert!(
        e.contains("?o") && e.contains("头"),
        "bad-04 须指认头变量: {e}"
    );
}

/// 覆盖：SRL-025 NOT 体递归语义——内层可用外层已绑变量（V_{i-1} 初集）+
/// 内层未绑拒 + NOT 不向外层贡献变量（NOT 内独占变量出 NOT 后使用拒）
#[test]
fn srl025_not_recursion_semantics() {
    // 内层引用外层先绑变量：良构（wellformed-04 同形态）
    wf_ok("PREFIX : <http://example/>\nRULE { ?s :r ?o } WHERE { ?s :p ?o NOT { ?s :q ?o FILTER(?o > 1) } }");
    // 内层 FILTER 引用全域未绑变量：拒
    let e = wf_err("PREFIX : <http://example/>\nRULE { ?s :p ?o } WHERE { ?s :p ?o NOT { :x :y :z FILTER(?free > 1) } }");
    assert!(e.contains("?free"), "NOT 内未绑须指认: {e}");
    // NOT 内变量不外流：?y 仅见于 NOT 体，头用之 → 拒
    let e =
        wf_err("PREFIX : <http://example/>\nRULE { ?s :p ?y } WHERE { ?s :p ?o NOT { ?s :q ?y } }");
    assert!(e.contains("?y"), "NOT 变量不外流: {e}");
}

/// 覆盖：SRL-026 分层正形态（stratification-01~05：空体 / 无依赖 / NOT 无匹配头 /
/// 字面量不等不构依赖 / bnode 头无依赖）+ 层结构断言
#[test]
fn srl026_stratification_positive_forms() {
    // 01：空规则
    let l = strat_ok("PREFIX : <http://example/>\nRULE {} WHERE {}");
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].general, vec![0]);

    // 03：NOT 模式无匹配头 → 无 closed 边 → 可分层
    strat_ok("PREFIX : <http://example/>\nRULE {} WHERE {:s :p ?o . NOT { :x :data ?z } }");

    // 04：NOT(?s :p \"XYZ\") vs 头(:s :p \"ABC\") 字面量不等 → 无依赖（字面量项等锚）
    let l = strat_ok(
        "PREFIX : <http://example/>\nRULE { ?s :p \"abc\" } WHERE { NOT { ?s :p \"XYZ\" } SET ( ?s := :sz ) }\nRULE { :s :p \"ABC\" } WHERE { ?s :q :z }",
    );
    assert_eq!(l.len(), 1, "无依赖 → 单层");
    // R0 含赋值 → run-once；R1 一般
    assert_eq!(l[0].once, vec![0]);
    assert_eq!(l[0].general, vec![1]);

    // 05：bnode 头无依赖 → 可分层且 run-once
    let l = strat_ok("PREFIX : <http://example/>\nRULE { [] :q \"Rule\" } WHERE { ?s :z ?o }");
    assert_eq!(l[0].once, vec![0], "bnode 头 = run-once");
}

/// 覆盖：SRL-027 分层负形态五件（bad-01 自 closed 环 / bad-02 双规则 closed 互环 /
/// bad-03 bnode 头自依赖升格 / bad-04 三规则环含 closed / bad-05 赋值升格自环）
#[test]
fn srl027_stratification_negative_forms() {
    strat_err("PREFIX : <http://example/>\nRULE { ?s :p \"ABC\" } WHERE { ?s :data \"\" . NOT { ?s :p \"ABC\" } }");
    strat_err(
        "PREFIX : <http://example/>\nRULE { ?s :p \"abc\" } WHERE { ?s :data \"\" . NOT { ?s :p \"ABC\" } }\nRULE { :s :p \"ABC\" } WHERE { NOT { ?x :p \"abc\" } ?s :data \"\" }",
    );
    strat_err("PREFIX : <http://example/>\nRULE { [] :q \"Rule\" } WHERE { ?s :q ?o }");
    strat_err(
        "PREFIX : <http://example/>\nRULE { [] :q ?o } WHERE { ?s :p ?o }\nRULE { ?s :p \"Rule\" } WHERE { ?s ?p \"Rule\" }\nRULE { ?s :q \"Rule\" } WHERE { ?s :q ?o }",
    );
    strat_err(
        "PREFIX : <http://example/>\nPREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\nRULE { ?x :distanceKm ?kilometers } WHERE { ?x :distanceMiles ?miles NOT { ?x :distanceKm ?km } SET ( ?kilometers := xsd:integer(?miles * 1.60934) ) }",
    );
}

/// 覆盖：SRL-028 open 依赖排序——开链不抬层（同层即可，迭代求值面消化）
/// + 谓词变量通配依赖（bad-04 R2 形态对照：?p 匹配任意头谓词）
#[test]
fn srl028_open_dependency_layering() {
    // R0 体 (?x :p2 ?y) 匹配 R1 头 → open 边；二者同层合法
    let l = strat_ok(
        "PREFIX : <http://example/>\nRULE { ?x :p1 ?y } WHERE { ?x :p2 ?y }\nRULE { ?x :p2 ?y } WHERE { ?x :p3 ?y }",
    );
    assert_eq!(l.len(), 1, "open 链不抬层（规范松弛：open 仅 s[p] ≥ s[q]）");
    assert_eq!(l[0].general.len(), 2);
}

/// 覆盖：SRL-029 closed 依赖严格抬层 + run-once 二分（NOT 依赖头生成规则 →
/// 依赖方入更高层；赋值规则落 once 集）
#[test]
fn srl029_closed_dependency_layering() {
    // R0 依 NOT 闭边依赖 R1 → R0 层 > R1 层
    let l = strat_ok(
        "PREFIX : <http://example/>\nRULE { ?x :status :safe } WHERE { ?x a :C . NOT { ?x :status :crit } }\nRULE { ?x :status :crit } WHERE { ?x :exposed ?v }",
    );
    assert_eq!(l.len(), 2, "closed 边严格抬层");
    assert_eq!(l[0].general, vec![1], "R1（被依赖方）低层");
    assert_eq!(l[1].general, vec![0], "R0（NOT 依赖方）高层");
}

/// 覆盖：SPARQL 1.2 RL `inScope` / `inUse` 变量安全分析（嵌套 triple term、reified、GROUP）
#[test]
fn sparql12_rl_inscope_inuse_and_group_wellformed() {
    // GROUP 合法：key 变量在 P 内绑定，agg 变量新鲜且可用于头模板；P 外变量可引 key
    wf_ok(
        "PREFIX : <http://example/>\nRULE { ?k :count ?n } WHERE { GROUP BY ?k { ?k :p ?v } [ ?n := COUNT(?v) ] }",
    );
    wf_ok(
        "PREFIX : <http://example/>\nRULE { ?x :cnt ?n } WHERE { ?x a :C . GROUP { ?y :p ?v } [ ?n := COUNT(*) ] }",
    );
    // 嵌套 triple term 绑定内层变量 → 头模板可用；仅在 FILTER/NOT 中出现而未绑定则拒
    wf_ok("PREFIX : <http://example/>\nRULE { ?s :val ?o } WHERE { ?x :reifies <<( ?s :p ?o )>> }");
    wf_err(
        "PREFIX : <http://example/>\nRULE { ?s :val ?o } WHERE { ?x :p ?o . FILTER(<<( ?s :q ?o )>> = <<( :a :q ?o )>>) }",
    );
    // GROUP：聚集结果变量覆盖已在作用域的变量 → 拒；聚集参数未在 P 内绑定 → 拒
    wf_err(
        "PREFIX : <http://example/>\nRULE { ?x :cnt ?n } WHERE { ?x :p ?n . GROUP { ?y :q ?z } [ ?n := COUNT(*) ] }",
    );
    wf_err(
        "PREFIX : <http://example/>\nRULE { :r :s ?n } WHERE { GROUP { ?x :p ?y } [ ?n := SUM(?z) ] }",
    );
    // wellformed-group-inuse-bad-01：非 BY 前置变量 ?v 在 GROUP 内模式复用违反 inUse \ inScope
    wf_err(
        "PREFIX : <http://example/>\nRULE { ?x :sum ?s } WHERE { ?x :tag ?v . GROUP BY ?x { ?x :val ?v } [ ?s := SUM(?v) ] }",
    );
    // wellformed-group-inuse-01：BY 包含 ?v 时可在 GROUP 内模式复用，并使用未冲突新变量 ?z
    wf_ok(
        "PREFIX : <http://example/>\nRULE { ?x :n ?c } WHERE { ?x :w ?v . GROUP BY ?x ?v { ?v :m ?z } [ ?c := COUNT(*) ] }",
    );
}

/// 覆盖：SPARQL 1.2 RL `GROUP` closed 边与非 ground triple term 环分层
#[test]
fn sparql12_rl_group_and_triple_term_stratification() {
    // GROUP 规则可依赖低层推导规则，形成 2 层；但依赖成环须拒
    let l = strat_ok(
        "PREFIX : <http://example/>\n\
         RULE { ?x :cnt ?n } WHERE { GROUP BY ?x { ?x :item ?v } [ ?n := COUNT(?v) ] }\n\
         RULE { ?x :item ?v } WHERE { ?x :raw ?v }",
    );
    assert_eq!(l.len(), 2, "GROUP 规则依 closed 边抬高一层");
    assert_eq!(l[0].general, vec![1]);
    assert_eq!(l[1].once, vec![0]);

    strat_err(
        "PREFIX : <http://example/>\nRULE { ?x :item ?n } WHERE { GROUP BY ?x { ?x :item ?v } [ ?n := COUNT(?v) ] }",
    );
    // 非 ground triple term 成环生成 → 无限嵌套风险 → 分层拒绝；ground triple term 允许
    strat_ok(
        "PREFIX : <http://example/>\nRULE { ?x :seen <<( :a :b :c )>> } WHERE { ?x :seen ?t }",
    );
    strat_err(
        "PREFIX : <http://example/>\nRULE { ?x :wrap <<( ?t :p :o )>> } WHERE { ?x :wrap ?t }",
    );
}
