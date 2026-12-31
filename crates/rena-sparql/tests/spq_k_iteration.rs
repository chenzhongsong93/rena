//! 批 K T1：Debt #56 plan/execute 左深递归迭代化根治——目标态测试（SPQ-099/100，P1-K T1）
//!
//! 红绿证据：红步 = 本文件 9 条在实现前全 FAIL——7 条为批 J 终审深审 C-1 三道防线
//! 护栏（translate_group 链深 >64 / plan_depth >64 / plan_bgp 元素 >128 → Err(Unsupported)，
//! HTTP 400 语义；定标依据见批次 base 的 physical.rs MAX_CHAIN_DEPTH/MAX_BGP_ELEMS 注释：
//! debug 2MB 栈 BIND 链 92 层/平铺 BGP 300 层即溢出）；**2 条（2000_union/2000_optional）
//! 为 parse 期 STATUS_STACK_OVERFLOW（0xc00000fd）——红步实证新面：parser
//! check_pattern_scope_acc 的 Union/Optional/Minus 左脊柱递归无界（parser.rs:349-364，
//! 批 J 只迭代化 Bind/Filter 脊柱），bisect 300 OK / 500 溢出（临时探针实测后删）**；
//! 绿步 = 六脊柱形态 {Extend, Filter, Join-left, Union-left, Minus-left, LeftJoin-left}
//! × 十函数 {translate_group, plan_depth, plan_with_graph_depth, execute_inner,
//! normalize::run, push_filters::run, reorder::run, precheck walk_pattern, substitute 族,
//! parser check_pattern_scope_acc} 迭代化（while-let 收脊柱 + 自底向上，ADR-K1）
//! + 护栏移除（ADR-K2）后全转绿（9/9，2MB 测试线程 0.18s）。
//!
//! 绿步实证第二新面（矩阵扩面，R2 命中）：十函数迭代化后 2000_filter 仍崩——
//! 分阶段探针（parse→translate→clone→optimize→plan→execute，实测后删）定位
//! **derive Clone 递归**为残余无界面：`alg.pattern.clone()`（exec/mod.rs 执行装配
//! 唯一点）在 2000 FILTER 链 8MB 主线程栈即溢出（debug derive 帧极肥）。根治：
//! GraphPattern/PhysicalOp 去 derive Clone、手写六脊柱迭代 Clone（右支急切克隆
//! 有界 + 叶臂组嵌套封顶 + .rev() 重建）；Drop 递归面实测安全（2000 链 2MB
//! 线程 drop 胶通过，本文件断言覆盖）；Debug/PartialEq derive 保留（有界使用面）。
//!
//! 沿革（批 J C-1 → 批 K T1）：spq_j_scope.rs 三锁（reject_600_bind / reject_600_filter /
//! bgp_guard_plan_reject_over_128）本为「护栏拒绝」锁；根治后护栏无面（递归消失），
//! 三锁移交本文件转正为「执行成功 + 结果锚」——原 C-1 红绿证据（debug 92/300 层溢出
//! bisect）在批 J 终审深审修复 commit 留档，本文件不重复实测崩溃点（断言本身不触发
//! 崩溃：护栏移除后链/BGP 为堆上迭代，5000 BIND/1000 BGP 断言不逼近任何栈阈值）。
//!
//! MAX_EXEC_DEPTH=256 兜底重定标（Step 4，depth_probe 实测后删）：子查询嵌套
//! 60 层（≤63 封顶附近）/ 组嵌套 55 层 / 嵌套 EXISTS 25 层执行成功未触兜底；
//! 嵌套 EXISTS 40 层被 parser MAX_PARSE_DEPTH=128 解析期拒——合法最深查询
//! （子查询 ~60 层 × 2-3 帧 ≈ 120-180）< 256 < debug 崩溃阈值，两约束核对成立。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；
//! 批次 base commit：f5f0557（子计划 3008716）。
//!
//! 覆盖:测试设计§2.2 SPQ-099（脊柱迭代化栈安全）/ SPQ-100（超限查询执行目标态）
//!      （SPQ 重映射注记：原挂 094/095，T4 发现与批 D 占用冲突——093=spq093 冒烟/
//!      093~098 为 v2 StatisticsProvider 保留段——重映射 099~103，测试设计 §2.2 留说明）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::error::QueryError;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

/// 默认图插入辅助
fn insert(ds: &MemoryDataset, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(nn(s), NamedNode::new(p), nn(o)))
        .unwrap();
    tx.commit().unwrap();
}

/// 全管线辅助：parse + translate + execute_query（T1 前护栏在 translate/plan 触发 Err）
fn run(q: &str, ds: &MemoryDataset) -> Result<QueryResult, QueryError> {
    let parsed = parse_query(q)?;
    let alg = algebra::translate(&parsed)?;
    execute_query(ds, &alg)
}

/// 取 Select 行集
fn rows_of(res: QueryResult) -> Vec<rena_sparql::exec::Bindings> {
    match res {
        QueryResult::Select(rows) => rows,
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

/// 整数字面量词法断言辅助
fn assert_int(row: &rena_sparql::exec::Bindings, var: &str, expect: &str) {
    match row.get(var) {
        Some(Term::Literal(Literal { lexical, .. })) => {
            assert_eq!(lexical, expect, "?{var} 词法不符")
        }
        other => panic!("?{var} 应为整数字面量 {expect}，实际 {other:?}"),
    }
}

/// 600 BIND 递推链（v{i} = i）：护栏移除后执行成功 + 末变量值锚
/// （红因：translate_group 链深 >64 → Err(Unsupported)）
#[test]
fn spq_k_iter_600_bind_exec_ok() {
    let mut q = String::from("SELECT * WHERE { BIND(0 AS ?v0) . ");
    for i in 1..600 {
        q.push_str(&format!("BIND(?v{} + 1 AS ?v{i}) . ", i - 1));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("600 BIND 递推链应执行成功（护栏移除后）"));
    assert_eq!(rows.len(), 1, "600 BIND 链应产 1 行，实际 {}", rows.len());
    assert_eq!(rows[0].len(), 600, "行应含 600 个绑定变量");
    assert_int(&rows[0], "v599", "599");
}

/// 2000 FILTER 链：执行成功 + 行数锚（红因：translate 护栏 >64）
/// （出口标准 1 档位对齐：2000 FILTER）
#[test]
fn spq_k_iter_2000_filter_exec_ok() {
    let mut q = String::from("SELECT * WHERE { BIND(1 AS ?x) . ");
    for _ in 0..2000 {
        q.push_str("FILTER(?x > 0) . ");
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("2000 FILTER 链应执行成功"));
    assert_eq!(rows.len(), 1, "2000 FILTER 恒真链应保 1 行");
    assert_int(&rows[0], "x", "1");
}

/// 2000 UNION 左结合链：执行成功 + 并集行数锚（红因：translate 护栏 >64）
#[test]
fn spq_k_iter_2000_union_exec_ok() {
    let mut q = String::from("SELECT * WHERE { { VALUES ?x { 0 } } ");
    for i in 1..2000 {
        q.push_str(&format!("UNION {{ VALUES ?x {{ {i} }} }} "));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("2000 UNION 链应执行成功"));
    assert_eq!(
        rows.len(),
        2000,
        "2000 UNION 支各 1 行应产 2000 行，实际 {}",
        rows.len()
    );
}

/// 2000 OPTIONAL 左深链：空数据集右支无匹配，左行保留锚（红因：translate 护栏 >64）
#[test]
fn spq_k_iter_2000_optional_exec_ok() {
    let mut q = String::from("SELECT * WHERE { VALUES ?x { 1 } ");
    for i in 0..2000 {
        q.push_str(&format!("OPTIONAL {{ ?x <http://e/p> ?y{i} }} "));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("2000 OPTIONAL 链应执行成功"));
    assert_eq!(
        rows.len(),
        1,
        "左行应保留（右支无匹配），实际 {}",
        rows.len()
    );
    assert_int(&rows[0], "x", "1");
    assert!(!rows[0].contains_key("y0"), "右支无匹配 ?y0 不应绑定");
    assert!(!rows[0].contains_key("y1999"), "?y1999 不应绑定");
}

/// 300 MINUS 左深链：逐支排除语义锚——?x=1 不被任何支排除，保 1 行
/// （红因：translate 护栏 >64；parser 左深折叠实证见批次 base parser.rs MINUS
/// take_parts 段——行号随批次漂移，以 base commit f5f0557 为准）
#[test]
fn spq_k_iter_300_minus_exec_ok() {
    let mut q = String::from("SELECT * WHERE { VALUES ?x { 1 } ");
    for i in 2..=301 {
        q.push_str(&format!("MINUS {{ VALUES ?x {{ {i} }} }} "));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("300 MINUS 链应执行成功"));
    assert_eq!(rows.len(), 1, "?x=1 不被排除应保 1 行，实际 {}", rows.len());
    assert_int(&rows[0], "x", "1");
}

/// 1000 三元组平铺 BGP（parser 产单 Bgp(pats.len()=1000) → plan_bgp 折叠 Join 链）：
/// 播种 1000 三元组全匹配，行数锚 1（红因：plan_bgp 元素 >128 → Err(Unsupported)）
#[test]
fn spq_k_iter_1000_bgp_exec_ok() {
    let ds = MemoryDataset::new(1);
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..1000 {
        let (p, o) = (format!("http://e/p{i}"), format!("http://e/o{i}"));
        insert(&ds, "http://e/s", &p, &o);
        q.push_str(&format!("?s <{p}> <{o}> . "));
    }
    q.push('}');
    let rows = rows_of(run(&q, &ds).expect("1000 元素平铺 BGP 应执行成功"));
    assert_eq!(
        rows.len(),
        1,
        "1000 模式全匹配应产 1 行，实际 {}",
        rows.len()
    );
}

/// 5000 BIND 链全程栈安全锁：parse + translate + plan + execute 不崩 + 结果锚
/// （红因：translate 护栏 >64；旧递归实现 debug 92 层即 0xc00000fd——批 J C-1 留档；
/// 断言本身不触发崩溃：迭代化后链为堆上 Vec 帧）
#[test]
fn spq_k_iter_5000_bind_parse_exec_stack_safe() {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..5000 {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push('}');
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("5000 BIND 链应全程不崩且执行成功"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), 5000, "行应含 5000 个绑定变量");
}

/// EXISTS 内 300 BIND 链：substitute 族 + precheck walk_pattern 跨层直达面栈安全
/// （红因：translate_expr → translate_group 链深 >64 → Err；拆护栏后若 substitute_pat /
/// collect_shadows / walk_pattern 未迭代化则旧递归 300 层直达——本锁钉死该面）
#[test]
fn spq_k_iter_exists_inner_chain_stack_safe() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/s", "http://e/p", "http://e/o");
    let mut q =
        String::from("SELECT * WHERE { ?s <http://e/p> ?o . FILTER EXISTS { BIND(0 AS ?a0) . ");
    for i in 1..300 {
        q.push_str(&format!("BIND(?a{} + 1 AS ?a{i}) . ", i - 1));
    }
    q.push_str("FILTER(?a299 > 0) } }");
    let rows = rows_of(run(&q, &ds).expect("EXISTS 内 300 BIND 链应执行成功"));
    assert_eq!(rows.len(), 1, "EXISTS 恒真应保 1 行，实际 {}", rows.len());
}

/// 混合脊柱语义锚：UNION + OPTIONAL + BIND 链 + FILTER + MINUS 组内组合，
/// 防自底向上构造顺序错乱（R1 防法）——x=2 行被 MINUS 排除，x=1 行
/// b0=x+1=2、b{i}=b{i-1}+1 → b99=101，y=10（红因：100 BIND 链 >64 → Err）
#[test]
fn spq_k_iter_mixed_spine_semantics_anchor() {
    let mut q = String::from(
        "SELECT * WHERE { { VALUES ?x { 1 } } UNION { VALUES ?x { 2 } } OPTIONAL { VALUES ?y { 10 } } ",
    );
    q.push_str("BIND(?x + 1 AS ?b0) . ");
    for i in 1..100 {
        q.push_str(&format!("BIND(?b{} + 1 AS ?b{i}) . ", i - 1));
    }
    q.push_str("FILTER(?b99 > 0) MINUS { VALUES ?x { 2 } } }");
    let ds = MemoryDataset::new(1);
    let rows = rows_of(run(&q, &ds).expect("混合脊柱查询应执行成功"));
    assert_eq!(rows.len(), 1, "x=2 行应被 MINUS 排除，实际 {}", rows.len());
    assert_int(&rows[0], "x", "1");
    assert_int(&rows[0], "y", "10");
    assert_int(&rows[0], "b99", "101");
}
