//! 批 J T4：静态作用域校验 4 条 NegativeSyntax 转绿 + update 侧 WHERE 配对锁（P1-J T4）
//!
//! 红绿证据：红步 = spq_j_scope_bindscope6/7/8 + spq_j_scope_selectscope2 四条在实现前
//! FAIL——parser 无全查询作用域分析（仅同层 AS 去重）：BIND 目标已被同组先行元素/
//! UNION 支/子查询投影引入时仍放行解析成功（W3C NegativeSyntax 应拒而接受）；
//! post-parse 作用域校验 pass（SPARQL 1.1 §18.2.1 在域变量表 + (expr AS v) 约束）
//! 落地后 4 条转绿。
//! 回归锁 = spq_j_update_where_pairing（改造前即 PASS，非红步）：update 侧 WHERE
//! 配对为既有实现（parser.rs finish_modify expect_kw("WHERE") L2409 + DELETE WHERE
//! 简写 consume_kw("WHERE") L2297，批 J T4 双审 M-6 裁决：「无 WHERE 语法被拒」=
//! 正确行为误判不偿——SPARQL 1.1 文法 [6] WhereClause ::= 'WHERE'? GroupGraphPattern：
//! 组图模式必选、仅 WHERE 关键字可省，parser 拒绝 `SELECT (expr AS ?v)` 无组图模式
//! 与 Jena/ARQ 同拒；本锁闭环 Debt #48 该子项（T4 无任何「放行」改动）。
//! 未知函数报错（查询级 QueryError::UnknownFunction → HTTP 400）为 T1 已实现锁定
//! （spq_j_functions.rs::spq_j_unknown_function_query_error / fuseki
//! fsk_unknown_function_returns_400 + 静态预检 precheck_unknown_functions），
//! T4 不重复实现，仅确认在案跑绿。
//!
//! 批 J T4 双审修复（P1-J T4 评审修复，HEAD 32f2128 之后）：
//! - B M-1（必修）：check_pattern_scope 单遍累积 + Bind 链迭代化——红：2000 BIND 链
//!   debug 21.4s / release 139s、5000 链 STATUS_STACK_OVERFLOW（0xc00000fd）；
//!   绿：2000 链 ~5ms（debug）、5000 链解析成功不溢出（spq_j_scope_bind_chain_perf_lock
//!   仅断言解析成功不测耗时，防 CI 波动）。差分实证：旧/新实现判定在生成探针组
//!   6050 条 + W3C 语料 563 文件全量逐例一致（17 误拒/12 漏拒探针全保持），
//!   新实现在域序/去重与 pattern_in_scope_vars 完全一致。
//! - B I-1：聚合投影目标在域检查（§18.2.1 SELECT 行字面）——`SELECT (COUNT(?x) AS ?n)
//!   WHERE { ?s :p ?n }` 与 `SELECT (COUNT(?x) AS ?x) WHERE { ?x :p ?o }` 漏拒转拒
//!   （spq_j_scope_agg_target_in_where_1/2）；正例 `WHERE { ?s :p ?o }` 放行
//!   （spq_j_scope_agg_target_fresh_ok，含 GROUP BY/HAVING 形态防过度实现）。
//! - B I-2：update WHERE 侧挂接作用域校验——parse_update 路径原不经过
//!   check_query_scope，Modify 的 WHERE 内 BIND 重绑定三种违规被接受转拒
//!   （spq_j_scope_update_where_bind_rebind / values_bind / subquery_bind）；
//!   正例 WHERE 内 BIND 引入新变量放行（spq_j_scope_update_where_bind_ok）。
//! - B I-3：反向形态补测——UNION 右支变量被后续 BIND 目标（M1 弱变体存活面）与
//!   子查询内部违规（M2 弱变体面，内层 BINDscope6 形态）。
//! - B I-4：FILTER×BIND 子组正例锁——子组 FILTER 不入在域，BIND 放行（防 M4
//!   过度实现回归）。
//! - A I-3 登记（留档不修）：尾挂 VALUES 同名投影组合拒——`SELECT (1 AS ?c) WHERE
//!   { ?s :p ?o } VALUES ?c { 1 }` 与 `SELECT (COUNT(?x) AS ?c) WHERE { ?s :p ?o }
//!   VALUES ?c { 1 }`：尾挂 VALUES 按 Join 并入 pattern（parser.rs L566-570）后，
//!   前者被 extends Bind 外裹（L600-606）、后者被 Group 节点内裹（L583-591）——
//!   VALUES 的 ?c 均计入投影/聚合目标在域 → 拒（I-1 接入后两条路径同口径）；
//!   spec 字面（「SELECT 图模式在域」是否含尾挂 ValuesClause）歧义，W3C 套件
//!   无覆盖（语料扫描确认零命中），行为留档保持，不修。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；批次 base commit：2ca91c2。
//!
//! 批 K T1 移交注记：本文件原批 J C-1 三锁（reject_600_bind / reject_600_filter /
//! bgp_guard_plan_reject_over_128）随 Debt #56 根治（六脊柱 × 十函数迭代化，
//! ADR-K1/K2）删除——同形态正向锚移交 spq_k_iteration.rs（600 BIND / 2000
//! FILTER / 1000 BGP end-to-end 执行成功 + 结果锚）；新增超深面（Drop 胶/
//! 表达式递归）双深度预算护栏锁见 spq_k_budget.rs（SPQ-099，T4 重映射后口径）。within_64
//! 保留为回归基线。
//!
//! 覆盖:W3C 套件 syntax-query#test_60/61a/62a/65（syntax-BINDscope6/7/8.rq +
//!      syntax-SELECTscope2.rq，应 NegativeSyntax——T4 摘 4 条豁免转绿）
//!      + Debt #48 残余面（M-6：「无 WHERE 语法被拒」= 正确行为，无放行改动）
//!      + 双审 M-1/I-1/I-2/I-3/I-4 修复面（本文件尾部，见上）

use rena_sparql::algebra;
use rena_sparql::exec::execute_query;
use rena_sparql::parse_update;
use rena_sparql::parser::parse_query;
use rena_storage::MemoryDataset;

// —— 红步（实现前 FAIL：现接受违规作用域，实现后转绿）——

/// W3C syntax-BINDscope6.rq：BIND 目标 ?o1 已被**同组先行 BGP** `:s :q ?o1` 绑定
/// （§18.2.1「BIND 的 (expr AS v) 要求 v 不在该组图模式先行元素在域」）→ Parse 拒
#[test]
fn spq_j_scope_bindscope6() {
    let q = "PREFIX : <http://www.example.org>\n\
             SELECT *\nWHERE {\n   :s :p ?o .\n   :s :q ?o1 .\n   BIND((1+?o) AS ?o1)\n }";
    let err = parse_query(q).expect_err("BINDscope6 应 NegativeSyntax：?o1 已被同组先行 BGP 绑定");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// W3C syntax-BINDscope7.rq：BIND 目标 ?o1 已被**先行兄弟子组** `{ :s :p ?o . :s :q ?o1 }`
/// 引入外层组在域（子组元素整体计入外层组顺序累积）→ Parse 拒
#[test]
fn spq_j_scope_bindscope7() {
    let q = "PREFIX : <http://www.example.org>\n\
             SELECT *\nWHERE {\n   {\n   :s :p ?o .\n   :s :q ?o1 .\n   }\n\
             BIND((1+?o) AS ?o1)\n }";
    let err =
        parse_query(q).expect_err("BINDscope7 应 NegativeSyntax：?o1 已被先行兄弟子组引入在域");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// W3C syntax-BINDscope8.rq：BIND 目标 ?Y 已被先行 **UNION 元素**（`{ :s :p ?Y } UNION
/// { :s :p ?Z }`）引入外层组在域（UNION 两支行变量均在外层在域）→ Parse 拒
#[test]
fn spq_j_scope_bindscope8() {
    let q = "PREFIX : <http://www.example.org>\n\
             SELECT *\n  {\n    {\n       { :s :p ?Y }\n       UNION\n       { :s :p ?Z }\n    }\n\
             BIND (1 AS ?Y) \n }";
    let err =
        parse_query(q).expect_err("BINDscope8 应 NegativeSyntax：?Y 已被先行 UNION 支引入在域");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// W3C syntax-SELECTscope2.rq：外层 `SELECT (1 AS ?X)` 投影目标 ?X 在**本查询 WHERE**
/// 在域——内层子查询 `SELECT (2 AS ?X) {}` 投影 ?X 使 ?X 在外层组在域（§18.2.1
/// 「SELECT 的 v 不得在该 SELECT 图模式在域」）→ Parse 拒
#[test]
fn spq_j_scope_selectscope2() {
    let q = "SELECT (1 AS ?X )\n  {\n    SELECT (2 AS ?X ) {} \n  }";
    let err = parse_query(q)
        .expect_err("SELECTscope2 应 NegativeSyntax：投影目标 ?X 已在 WHERE（子查询投影）在域");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向投影目标作用域冲突，实际：{err}"
    );
}

// —— 回归锁（改造前即 PASS，非红步；#48「无 WHERE」子项闭环测试面）——

/// update 侧 WHERE 配对锁（parser L2082-2085/L2194 既有实现，T4 只写回归锁防退化）：
/// - DELETE WHERE 简写合法（文法 [35] DeleteWhere，模板即 WHERE 模式）；
/// - INSERT {..} WHERE {..} / DELETE {..} WHERE {..} 配对合法（文法 [32] Modify）；
/// - WITH g DELETE/INSERT {..} WHERE {..} 配对合法；
/// - INSERT DATA / DELETE DATA 无 WHERE 合法（文法 [33]/[34] 数据块形态）；
/// - INSERT/DELETE（非 DATA）缺 WHERE → Parse 拒（M-6：WhereClause ::= 'WHERE'?
///   GroupGraphPattern——组图模式必选仅 WHERE 关键字可省）；
/// - `SELECT (expr AS ?v)` 无组图模式 → Parse 拒 = 正确行为（Jena/ARQ 同拒，M-6
///   误判不偿，本锁闭环 #48「无 WHERE」子项）。
#[test]
fn spq_j_update_where_pairing() {
    // DELETE WHERE 简写合法（模板 = WHERE 模式，bnode 目标 Parse 拒由既有校验兜底）
    assert!(
        parse_update("PREFIX : <http://e/> DELETE WHERE { ?s :p ?o }").is_ok(),
        "DELETE WHERE 简写应合法"
    );
    assert!(
        parse_update("DELETE WHERE { ?s ?p ?o }").is_ok(),
        "DELETE WHERE 简写（无 PREFIX）应合法"
    );
    // INSERT..WHERE / DELETE..WHERE 配对合法
    assert!(
        parse_update("PREFIX : <http://e/> INSERT { ?s :p ?o } WHERE { ?s :p ?o }").is_ok(),
        "INSERT..WHERE 应合法"
    );
    assert!(
        parse_update("PREFIX : <http://e/> DELETE { ?s :p ?o } WHERE { ?s :p ?o }").is_ok(),
        "DELETE..WHERE 应合法"
    );
    assert!(
        parse_update("WITH <http://e/g> INSERT { ?s :p ?o } WHERE { ?s :p ?o }").is_ok(),
        "WITH..INSERT..WHERE 应合法"
    );
    // INSERT DATA 无 WHERE 合法（数据块形态，非 Modify）
    assert!(
        parse_update("INSERT DATA { <http://s> <http://p> <http://o> }").is_ok(),
        "INSERT DATA 无 WHERE 应合法"
    );
    // INSERT/DELETE（非 DATA）缺 WHERE → Parse 拒（M-6 配对语义）
    assert!(
        parse_update("INSERT { ?s ?p ?o }").is_err(),
        "INSERT 无 WHERE（非 DATA）应拒"
    );
    assert!(
        parse_update("DELETE { ?s ?p ?o }").is_err(),
        "DELETE 无 WHERE（非 DATA）应拒"
    );
    assert!(
        parse_update("WITH <http://e/g> INSERT { ?s ?p ?o }").is_err(),
        "WITH..INSERT 无 WHERE 应拒"
    );
    // M-6：#48「SELECT (expr AS ?v) 无组图模式」= 正确行为，无放行改动
    assert!(
        parse_query("SELECT (1 AS ?x)").is_err(),
        "SELECT 无组图模式应拒（WhereClause 组图模式必选，Jena/ARQ 同拒）"
    );
}

// ================= 批 J T4 双审修复面（M-1/I-1/I-2/I-3/I-4，P1-J T4 评审修复） =================

// —— B M-1 性能锁（红：2000 链 21.4s debug / 139s release、5000 链栈溢出 →
//      绿：单遍累积 + 迭代脊柱后 2000 链 ~5ms、5000 链成功；本锁只断言解析成功，
//      不测耗时防 CI 波动——若回归 O(k²)/递归实现，5000 链直接 0xc00000fd 崩测试）——

/// 2000 BIND 左深链：旧实现 check_pattern_scope 每 Bind 全量重扫先行元素 O(k²)
/// 21.4s（debug）；现实现单遍累积 + while-let 脊柱迭代展开 ~5ms。锁解析成功。
#[test]
fn spq_j_scope_bind_chain_perf_lock_2000() {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..2000 {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push('}');
    assert!(
        parse_query(&q).is_ok(),
        "2000 BIND 链应解析成功（M-1 性能锁）"
    );
}

/// 5000 BIND 左深链：旧实现递归无界直接 STATUS_STACK_OVERFLOW（0xc00000fd）；
/// 现实现脊柱迭代展开不递归 Bind 链，解析成功（栈安全锁）。
#[test]
fn spq_j_scope_bind_chain_perf_lock_5000() {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..5000 {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push('}');
    assert!(
        parse_query(&q).is_ok(),
        "5000 BIND 链应解析成功不栈溢出（M-1 栈安全锁）"
    );
}

// —— 链执行锚（批 J 深审 C-1 护栏锁 → 批 K T1 转正注记）——
// 批 K T1（Debt #56 根治）：MAX_CHAIN_DEPTH=64 / MAX_BGP_ELEMS=128 两道 400
// 护栏随六脊柱形态 × 十函数迭代化移除（ADR-K1/K2），原三条「超限拒 400」锁
// （reject_600_bind / reject_600_filter / reject_over_128_bgp）删除——同形态
// 正向锚已由 spq_k_iteration.rs 承接（600 BIND / 2000 FILTER / 1000 BGP
// end-to-end 执行成功 + 结果锚 + 栈安全），本段保留 64 链执行锚作回归基线。

/// 64 元素 BIND 链执行成功：1 行、64 个绑定变量（批 J 时代护栏边界值，
/// 批 K 起为纯回归基线——迭代化后 600/5000 链锚见 spq_k_iteration.rs）。
#[test]
fn spq_j_scope_chain_guard_exec_within_64() {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..64 {
        q.push_str(&format!("BIND({i} AS ?v{i}) . "));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let parsed = parse_query(&q).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let res = execute_query(&ds, &alg).unwrap();
    match res {
        rena_sparql::exec::QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 1, "64 BIND 链应产 1 行，实际 {}", rows.len());
            assert_eq!(rows[0].len(), 64, "行应含 64 个绑定变量");
            // v0 = BIND(0 AS ?v0) → 字面量 "0"
            match rows[0].get("v0") {
                Some(rena_rdf::term::Term::Literal(l)) => assert_eq!(l.lexical, "0"),
                other => panic!("?v0 应为整数 0 字面量，实际 {other:?}"),
            }
        }
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

// —— B I-1 聚合投影目标在域检查（§18.2.1 SELECT 行字面；红：漏拒 → 绿：拒）——

/// §18.2.1「SELECT 的 v 不得在该 SELECT 图模式在域」同样约束聚合投影目标：
/// `SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?n }`——?n 在 WHERE 在域 → Parse 拒
#[test]
fn spq_j_scope_agg_target_in_where_1() {
    let q = "SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?n }";
    let err =
        parse_query(q).expect_err("I-1 应拒：聚合目标 ?n 已在 WHERE 在域（§18.2.1 SELECT 行）");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向聚合目标作用域冲突，实际：{err}"
    );
}

/// 聚合源变量 ?x 与目标 ?x 同名 + ?x 在 WHERE 在域（`{ ?x :p ?o }`）→ 拒
/// （规范边界：目标 ?x 检查的是 WHERE 图模式在域——?x 在 WHERE 在域 → 拒；
/// 与聚合源变量同名的「纯投影源」形态不在此面）
#[test]
fn spq_j_scope_agg_target_in_where_2() {
    let q = "SELECT (COUNT(?x) AS ?x) WHERE { ?x :p ?o }";
    let err = parse_query(q)
        .expect_err("I-1 应拒：聚合目标 ?x 已在 WHERE 在域（含与聚合源变量同名边界）");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向聚合目标作用域冲突，实际：{err}"
    );
}

/// 正例：聚合目标不在 WHERE 在域 → 放行；含 GROUP BY / HAVING 形态（防过度实现回归）
#[test]
fn spq_j_scope_agg_target_fresh_ok() {
    assert!(
        parse_query("SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?o }").is_ok(),
        "I-1 正例：目标 ?n 不在 WHERE 在域应放行"
    );
    assert!(
        parse_query("SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?o } GROUP BY ?s").is_ok(),
        "I-1 正例：GROUP BY 形态应放行"
    );
    assert!(
        parse_query(
            "SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?o } GROUP BY ?s HAVING(COUNT(?x) > 1)"
        )
        .is_ok(),
        "I-1 正例：HAVING 形态应放行"
    );
}

// —— B I-2 update WHERE 侧挂接作用域校验（parse_update 原不经过 check_query_scope，
//      三种违规漏拒 → 拒；正例放行）——

/// 违规①：INSERT..WHERE 内 BIND 重绑定——?x 已被同组先行 BGP 绑定 → Parse 拒
#[test]
fn spq_j_scope_update_where_bind_rebind() {
    let u = "INSERT { ?s :p ?o } WHERE { ?s :p ?x . BIND(1 AS ?x) }";
    let err = parse_update(u).expect_err("I-2 应拒：WHERE 内 BIND 目标 ?x 已被先行 BGP 绑定");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// 违规②：DELETE..WHERE 内 VALUES 后 BIND 同名——VALUES ?x 引入在域后 BIND 重绑定
/// → Parse 拒
#[test]
fn spq_j_scope_update_where_values_bind() {
    let u = "DELETE { ?s :p ?o } WHERE { VALUES ?x { 1 } . BIND(1 AS ?x) }";
    let err = parse_update(u).expect_err("I-2 应拒：WHERE 内 VALUES ?x 后 BIND 目标 ?x 同名");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// 违规③：DELETE..WHERE 内子查询投影后 BIND 同名——子查询投影 ?x 使 ?x 在 WHERE
/// 在域 → Parse 拒（SELECTscope2 同形态的 update 面）
#[test]
fn spq_j_scope_update_where_subquery_bind() {
    let u = "DELETE { ?s :p ?o } WHERE { { SELECT ?x WHERE { ?s :p ?x } } BIND(1 AS ?x) }";
    let err = parse_update(u).expect_err("I-2 应拒：WHERE 内子查询投影 ?x 后 BIND 目标 ?x 同名");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// 正例：WHERE 内 BIND 引入新变量 ?x 放行；模板引用 WHERE 未绑定变量属执行期
/// 未绑定不在此面（模板无 BIND 语法，不受影响）
#[test]
fn spq_j_scope_update_where_bind_ok() {
    assert!(
        parse_update("INSERT { ?s :p ?x } WHERE { ?s :p ?o . BIND(1 AS ?x) }").is_ok(),
        "I-2 正例：WHERE 内 BIND 引入 ?x 应放行"
    );
    assert!(
        parse_update("WITH <http://e/g> INSERT { ?s :p ?o } WHERE { ?s :p ?x . BIND(1 AS ?y) }")
            .is_ok(),
        "I-2 正例：WITH..INSERT..WHERE + 新变量 BIND 应放行"
    );
    assert!(
        parse_update("DELETE WHERE { ?s :p ?o }").is_ok(),
        "I-2 正例：DELETE WHERE 简写（模板无 BIND 语法）应放行"
    );
}

// —— B I-3 反向形态补测（M1/M2 弱变体存活面）——

/// 反向①：UNION **右支**变量 ?Y 被后续 BIND 目标（BINDscope8 的右支变体——
/// 左支不涉 ?Y，仅右支引入，M1 弱变体存活面）→ Parse 拒
#[test]
fn spq_j_scope_union_right_bind_target() {
    let q = "SELECT * WHERE { { ?s :p ?o } UNION { ?s :q ?Y } BIND(1 AS ?Y) }";
    let err = parse_query(q).expect_err("I-3 应拒：UNION 右支 ?Y 已被后续 BIND 目标重绑定");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

/// 反向②：子查询**内部**违规（M2 弱变体面——内层 BINDscope6 形态：内层 BGP 绑定
/// ?x 后同组 BIND 重绑定，外层投影/查询结构均合法）→ Parse 拒
#[test]
fn spq_j_scope_subquery_internal_violation() {
    let q = "SELECT ?x WHERE { { SELECT ?x WHERE { ?a :q ?x . BIND(1 AS ?x) } } }";
    let err = parse_query(q).expect_err("I-3 应拒：子查询内部 BIND 目标 ?x 已被内层 BGP 绑定");
    assert!(
        err.to_string().contains("in-scope"),
        "报错应指向 BIND 目标作用域冲突，实际：{err}"
    );
}

// —— B I-4 FILTER×BIND 子组正例锁（防 M4 过度实现回归）——

/// 子组 `{ FILTER(?x > 0) }` 的 FILTER 表达式变量不入在域（§18.2.1 排除），
/// 后续 BIND(1 AS ?x) 目标不在域 → 放行
#[test]
fn spq_j_scope_filter_subgroup_bind_ok() {
    let q = "SELECT * WHERE { { FILTER(?x > 0) } BIND(1 AS ?x) }";
    assert!(
        parse_query(q).is_ok(),
        "I-4 正例：子组 FILTER 不入在域，BIND 目标 ?x 应放行"
    );
}
