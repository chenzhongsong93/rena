//! 批 K T1 双审修复：A 审 I-1「Drop 胶/表达式递归无封顶」双深度预算护栏测试
//! （SPQ-099，P1-K T1 双审修复）
//!
//! SPQ 锚注记：子计划测试 ID 映射原挂 096（批 K T2 双审修复 B-M-1 改锚 094
//! 脊柱栈安全段）；T4 重映射 094~098 → 099~103（与批 D 占用冲突，测试设计 §2.2
//! 留说明）→ 本文件锚 SPQ-099 脊柱栈安全段——解析期深度预算面同属栈安全伞
//! （A 审 I-1 修复随 T1 落地）。
//!
//! 红绿证据：
//! - 红步 = spq_k_budget_reject_add_1000 / reject_bind_over_10k /
//!   reject_exists_inner_over_10k 三条在实现前 FAIL（parser 无节点预算：
//!   parse_addsub/parse_and/parse_or 循环折叠不耗 parse depth → 10 万级表达式
//!   左深链 parse 成功；组模式脊柱迭代化后 10k+ BIND 链 parse 成功）；
//!   红步本身安全（循环折叠 + 批 K T1 迭代化使 parse 全程无递归面，断言不崩）。
//! - 绿步 = parser 双深度预算（MAX_PATTERN_DEPTH=10_000 / MAX_EXPR_DEPTH=128，
//!   显式栈 DFS 零递归）落地后三条转 Parse Err（HTTP 400 语义）；
//!   边界放行锚（bind_10k_full_pipeline_ok / add_128_full_pipeline_ok）红步即过
//!   （回归锁，防预算误伤合法深度）。
//!
//! 崩溃面定标（drop_probe 实测后删，debug 2MB 线程等效 tokio worker）：
//! - 组模式脊柱链：12_000 全管线+drop 安全 / 14_000 translate 期栈溢出
//!   （0xc00000fd）→ 阈值 10_000（安全档 20% 边际；语料峰值 106 的 94×）；
//! - 表达式左深链（Add）：300 安全 / 500 translate_expr 栈溢出（帧厚 ≈5KB/级，
//!   批 D 起活体远程崩溃面——批 J 组模式链护栏 64/128 从未覆盖此面）；纯 FILTER
//!   形态复 bisect：裸 2MB 线程 160 安全 / 200 崩，初定 256 档在 libtest 环境
//!   实测崩（libtest 框架帧吃掉余量）→ 阈值 128（与 parser MAX_PARSE_DEPTH=128
//!   同值同体系，经 add_128_full_pipeline_ok 锚在 libtest 环境实证放行）；
//! - AST/algebra/PhysicalOp drop 胶递归为组模式链崩点同族（脊柱深 = 树高），
//!   表达式树高 ≤ 节点数（左深链等号成立）——双深度限直接约束递归深度。
//!
//! 批 K T4 终审深审修复（深审 C-2/C-3/M-1 + 复合面收口；SPQ-099 段内扩展）：
//! - 红步（修复前先红，8ded266）= reject_bgp_over_10k /
//!   reject_sequence_10k_graph / reject_composite_bgp_binds /
//!   reject_subquery_13 四条 FAIL（BGP 元素 / Sequence 折叠 / 复合高度 /
//!   子查询计费四面 parse 全放行）；红步安全（parse 层断言 + mem::forget
//!   防深链 drop 崩进程）。
//! - 红步即过回归锚 = composite_boundary_ok / sequence_boundary_ok /
//!   subquery_boundary_12_ok（防预算误伤合法形态；崩溃面探针实证见下定标）。
//! - 绿步（修复 commit）= parser 有效高度预算（Bgp 叶 (d-1)+元素数 精确帧
//!   口径 + Sequence 折叠 d+K 下推 + Values 叶 d 检）+ 子查询每层加征 8 帧
//!   （SUBQUERY_DEPTH_EXTRA，实层封顶 63→12）落地后四条转 Parse Err；
//!   绿步新增转正锁（红步证据 = 深审探针报告，崩溃面不可作断言红）=
//!   bgp_boundary_ok（10_000/10_001 精确边界对）+ update_bind_chain_ok
//!   （C-1 消克隆三分支 10k 链：深审探针 debug 2MB 2000 链崩 / release
//!   7000 链崩，修复后 10k 链全管线过）。
//! - 绿步定数微调（T1 锚行为保持反推）：10_000 BIND 链 = 10_000 包装节点 +
//!   底空 BGP 叶 = 10_001 节点且 T1 bind_10k 锚锁定放行——叶须按 (d-1)+元素数
//!   精确帧口径计（叶上方包装数 = d-1），BGP 边界对随之由红步 9_999/10_000
//!   定数为 10_000/10_001、复合对由 999/1_000 定数为 1_000/1_001（红步意图
//!   不变：超阈拒 + 边界放行 + off-by-one 变异锁）。
//!
//! 定标（深审探针实测后删，debug 2MB 线程等效 tokio worker）：
//! - 平坦 BGP（plan_bgp 折 Join 脊柱）：10_000 全管线+drop 安全 / 15_000 崩
//!   → 计入统一有效高度预算（阈值沿用 10_000，Extend 脊柱 12k 安全档定标
//!   保守覆盖混合脊柱）；
//! - 带修饰器子查询嵌套 translate 帧放大 4~6+ 帧/级（原 parse 计费仅双帧）：
//!   15 层安全 / 20 层崩 → 计费 10 帧/级封顶 12 层（安全档 20% 边际；W3C
//!   语料嵌套峰值 ≤4 的 3× 余量）；
//! - reorder_bgp O(n²) 重常数（每轮 bound 全集克隆 + 全扫描）：20k 元素
//!   39.7s / 40k 170.5s（release，超线性 4.3×）→ >512 短路保序（512²≈ms
//!   级；重排纯优化非语义，书写序即合法计划）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-099（深度预算护栏：表达式链 + 组模式链 + EXISTS
//! 穿透 + 批 K T4 BGP/Sequence/复合有效高度 + 子查询计费重定标 + update 消克隆）

use rena_rdf::term::NamedNode;
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parse_update;
use rena_sparql::parser::parse_query;
use rena_sparql::update::execute_update;
use rena_storage::{Dataset, Graph, MemoryDataset};

/// n 项 Add 左深链 FILTER 查询（纯 FILTER 挂单位解——无 BGP，恒真产 1 行）
fn build_add_chain(n: usize) -> String {
    let mut q = String::from("SELECT * WHERE { FILTER(");
    for i in 0..n {
        if i > 0 {
            q.push('+');
        }
        q.push('1');
    }
    q.push_str(" > 0) }");
    q
}

/// n 层 BIND 链查询
fn build_bind_chain(n: usize) -> String {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..n {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push('}');
    q
}

/// 超限断言辅助：parse 应 Err 且报错指向深度预算。红步兼容形态——不用
/// expect_err（Ok 变体经 `{:?}` 递归格式化 + 深链 drop 胶均会栈溢出，A 审
/// I-1 实证面本身）；Ok 分支 mem::forget 防 drop 崩后 panic（红步 FAIL 不崩进程）
fn expect_budget_err(q: &str, what: &str) -> String {
    match parse_query(q) {
        Err(e) => {
            let s = e.to_string();
            assert!(
                s.contains("depth") || s.contains("budget"),
                "{what} 报错应指向深度预算，实际：{s}"
            );
            s
        }
        Ok(parsed) => {
            std::mem::forget(parsed);
            panic!("{what} 应被深度预算拒（400 语义）却解析成功")
        }
    }
}

/// 超限：1000 项 Add 表达式左深链 → Parse Err（400 语义）而非 translate 期崩溃
#[test]
fn spq_k_budget_reject_add_1000() {
    expect_budget_err(&build_add_chain(1000), "1000 项 Add 链");
}

/// 超限：10_001 层 BIND 链 → Parse Err（400 语义）而非 translate/drop 期崩溃
#[test]
fn spq_k_budget_reject_bind_over_10k() {
    expect_budget_err(&build_bind_chain(10_001), "10_001 BIND 链");
}

/// 超限：EXISTS 内 10_001 层 BIND 链 → Parse Err（400 语义）。计费口径：穿越点
/// 深度重置——Exists 内层模式从 1 重计（嵌套 EXISTS 叠加深度由 parser
/// MAX_PARSE_DEPTH=128 天然收口，T1 后 EXISTS 内链 substitute/plan/execute
/// 全迭代化，残余面 = 内层模式自身深度 → 组模式预算独立收口）
#[test]
fn spq_k_budget_reject_exists_inner_over_10k() {
    let mut q = String::from("SELECT * WHERE { FILTER(EXISTS { ");
    for i in 0..10_001 {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push_str(" }) }");
    expect_budget_err(&q, "EXISTS 内 10_001 BIND 链");
}

/// 边界放行锚（回归锁，红步即过）：10_000 层 BIND 链全管线（parse+translate+
/// execute+drop）成功且结果正确——实测安全档（drop_probe：12k 档全过）
#[test]
fn spq_k_budget_bind_10k_full_pipeline_ok() {
    let q = build_bind_chain(10_000);
    let parsed = parse_query(&q).expect("10_000 BIND 链应在预算内放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 1, "10k BIND 链应产 1 行");
            assert_eq!(rows[0].len(), 10_000, "行应含 10k 绑定变量");
        }
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
    // res/alg/parsed 深链在本断言尾 drop——2MB 测试线程实证安全档（10k < 崩点 12k+）
}

/// 边界放行锚（回归锁，红步即过）：128 项 Add 链全管线成功（= MAX_EXPR_DEPTH
/// 边界）；结果断言：128>0 恒真 + 单位解 → 1 行。
/// 定标注：裸 2MB 线程崩点 (160,200]；libtest 框架帧吃掉余量使 256 档实测崩——
/// 阈值 128 经本锚在 libtest 环境实证放行（档位选择以本测试绿为准）
#[test]
fn spq_k_budget_add_128_full_pipeline_ok() {
    let q = build_add_chain(128);
    let parsed = parse_query(&q).expect("128 项 Add 链应在预算内放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 1, "FILTER(128>0) 恒真应产 1 行"),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 批 K T4 终审深审修复：C-2 有效高度预算（BGP 元素 + Sequence 折叠 + 复合）
// 与 C-3 子查询计费重定标
// ---------------------------------------------------------------------------

/// n 元素纯 BGP 查询（主语 IRI 互异免去重干扰；空库执行 0 行快路径）
fn build_flat_bgp(n: usize) -> String {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..n {
        q.push_str(&format!("<http://x/s{i}> <http://x/p> <http://x/o> . "));
    }
    q.push('}');
    q
}

/// m 三元组块 + n 层 BIND 复合（三元组在前 → BIND 链以 BGP 为内层 = 深链包
/// 大 BGP 组合面；有效高度 = n Extend 脊柱 + m Join 折叠）
fn build_bgp_then_binds(triples: usize, binds: usize) -> String {
    let mut q = String::from("SELECT * WHERE { ");
    for i in 0..triples {
        q.push_str(&format!("<http://x/s{i}> <http://x/p> <http://x/o> . "));
    }
    for i in 0..binds {
        q.push_str(&format!("BIND(1 AS ?v{i}) . "));
    }
    q.push('}');
    q
}

/// n 个 GRAPH ?g 块平铺（元素间无 BIND/OPTIONAL 消费前缀 → Sequence(parts)
/// 折叠面；有效高度 = (n-1) Join 折叠 + 每部高度）
fn build_graph_sequence(n: usize) -> String {
    let mut q = String::from("SELECT * WHERE { ");
    for _ in 0..n {
        q.push_str("GRAPH ?g { ?a ?b ?c } ");
    }
    q.push('}');
    q
}

/// n 层裸子查询嵌套（每层两 `{` 配两 `}`；外层骨架带一三元组）
fn build_subquery_nest(n: usize) -> String {
    let mut q = String::from("SELECT * WHERE { ?s ?p ?o ");
    for _ in 0..n {
        q.push_str("{ SELECT * WHERE { ");
    }
    q.push_str(&"}".repeat(n * 2));
    q.push('}');
    q
}

/// 超限（C-2）：10_001 元素纯 BGP → Parse Err（400 语义）。计费口径：Bgp 叶
/// 有效高度 = (d-1) + 元素数（plan_bgp 折左深 Join 链高度≈元素数，批 J 时代
/// MAX_BGP_ELEMS=128 移除后的无预算面；深审探针 release 40k / debug 15k
/// 元素 drop 胶崩）。边界：根 d=1 → 0+10_001=10_001 > 10_000 必拒
#[test]
fn spq_k_budget_reject_bgp_over_10k() {
    expect_budget_err(&build_flat_bgp(10_001), "10_001 元素纯 BGP");
}

/// 超限（C-2 同族 Sequence 折叠）：10_000 个 GRAPH ?g 块平铺 → Parse Err。
/// 计费口径：Sequence(parts) 折叠高度 K-1 计入下推（部推 d+K）——部 Graph
/// 节点 1+10_000=10_001 > 10_000 必拒（批 J 护栏从未覆盖的既有面，与 C-2
/// 同根：plan 期左深 Join 折叠 drop 胶）
#[test]
fn spq_k_budget_reject_sequence_10k_graph() {
    expect_budget_err(&build_graph_sequence(10_000), "10_000 部 GRAPH Sequence");
}

/// 超限（复合面）：9_000 BIND 链包 1_001 元素 BGP → Parse Err。计费口径：
/// 有效高度跨形态叠加——Bgp 叶 d=1+9_000=9_001，(9_001-1)+1_001=10_001
/// > 10_000 必拒（单项预算各自不超限但组合高度超阈的绕过形态收口）
#[test]
fn spq_k_budget_reject_composite_bgp_binds() {
    expect_budget_err(
        &build_bgp_then_binds(1_001, 9_000),
        "9_000 BIND + 1_001 三元组复合",
    );
}

/// 超限（C-3）：13 层子查询嵌套 → Parse Err。计费口径：子查询每层 10 帧
/// （parse 双帧 + SUBQUERY_DEPTH_EXTRA 加征 8——translate 修饰器外裹链帧
/// 放大 4~6+ 帧/级原计费失真，深审探针带修饰器嵌套 debug 2MB 15 层过 /
/// 20 层崩）；顶层骨架 2 + 13×10 = 132 > 128 必拒
#[test]
fn spq_k_budget_reject_subquery_13() {
    expect_budget_err(&build_subquery_nest(13), "13 层子查询嵌套");
}

/// 边界放行锚（回归锁，红步即过）：复合精确边界——9_000 BIND 链包 1_000 元素
/// BGP：Bgp 叶 d=9_001，(9_001-1)+1_000=10_000 = 阈值放行（off-by-one 变异锁：
/// 与 reject_composite_bgp_binds 成 10_000/10_001 精确对）。空库 0 行快路径
#[test]
fn spq_k_budget_composite_boundary_ok() {
    let q = build_bgp_then_binds(1_000, 9_000);
    let parsed = parse_query(&q).expect("复合边界（9_000 BIND + 1_000 三元组）应放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 0, "空库 BGP 无匹配应 0 行"),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

/// 边界放行锚（回归锁，红步即过）：9_000 部 GRAPH Sequence 全管线成功（圆数
/// 过/拒对——精确边界由 BGP 形态 9_999/10_000 对与复合 10_000/10_001 对锁，
/// 本锚防 Sequence 下推计费误伤）。空库无命名图 → GRAPH ?g 枚举 0 行
#[test]
fn spq_k_budget_sequence_boundary_ok() {
    let q = build_graph_sequence(9_000);
    let parsed = parse_query(&q).expect("9_000 部 GRAPH Sequence 应放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 0, "空库无命名图应 0 行"),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

/// 边界放行锚（回归锁，红步即过）：12 层子查询嵌套全管线成功（= C-3 重定标
/// 后实层封顶：顶层骨架 2 + 12×10 = 122 ≤ 128）。空库最内层空组产单位行、
/// 外层三元组无匹配 → 0 行
#[test]
fn spq_k_budget_subquery_boundary_12_ok() {
    let q = build_subquery_nest(12);
    let parsed = parse_query(&q).expect("12 层子查询应在预算内放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 0, "空库应 0 行"),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

/// 边界放行锚（C-2 转正锁，红步证据 = 深审探针：10k 元素档全管线+drop 实测
/// 安全 / 15k 崩——崩溃面不可作断言红）：10_000 元素纯 BGP 全管线成功（根
/// d=1 → (1-1)+10_000=10_000 = 阈值边界，与 reject_bgp_over_10k 成
/// 10_000/10_001 精确对——off-by-one 变异锁）。修复后 reorder 超阈值短路
/// （10_000 > 512），执行期零 O(n²) 面；空库 0 行快路径
#[test]
fn spq_k_budget_bgp_boundary_ok() {
    let q = build_flat_bgp(10_000);
    let parsed = parse_query(&q).expect("10_000 元素 BGP 应在预算内放行");
    let alg = algebra::translate(&parsed).expect("translate");
    let ds = MemoryDataset::new(1);
    let res = execute_query(&ds, &alg).expect("execute");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 0, "空库 BGP 无匹配应 0 行"),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
    // res/alg/parsed 深链（10_000 Join 脊柱）在本断言尾 drop——深审探针 10k 档
    // 实证安全（崩点 15k+）
}

/// 转正锁（C-1 消克隆，红步证据 = 深审探针：update 侧 AST derive Clone 递归，
/// debug 2MB 2000 链崩 / release 7000 链崩——崩溃面不可作断言红）：update
/// WHERE 三分支（plain / WITH / USING）10_000 BIND 链全管线成功——修复后
/// eval_where 借用翻译零克隆（translate_update_where），AST 深链不克隆；
/// 结果锚：plain/USING 各落默认图 1 三元组、WITH 落命名图 g 1 三元组
/// （USING 仅重定向 WHERE 读面，BIND 行与数据集无关仍产 1 行；模板目标
/// 不受 USING 影响——ADR-J5/§3.1.3 语义随本锁同验）
#[test]
fn spq_k_budget_update_bind_chain_ok() {
    let ds = MemoryDataset::new(1);
    let forms = [
        // plain：模板目标 = 默认图
        "INSERT { <http://x/s1> <http://x/p> <http://x/o> } WHERE { ",
        // WITH <g>：WHERE 读面 + 模板目标均重定向 g
        "WITH <http://x/g> INSERT { <http://x/s2> <http://x/p> <http://x/o> } WHERE { ",
        // USING <g2>：WHERE 读面重定向 g2，模板目标仍默认图（§3.1.3）
        "INSERT { <http://x/s3> <http://x/p> <http://x/o> } USING <http://x/g2> WHERE { ",
    ];
    for (i, head) in forms.iter().enumerate() {
        let mut u = String::from(*head);
        for j in 0..10_000 {
            u.push_str(&format!("BIND(1 AS ?v{j}) . "));
        }
        u.push('}');
        let parsed =
            parse_update(&u).unwrap_or_else(|e| panic!("分支 {i} 10k BIND 链应在预算内放行：{e}"));
        execute_update(&ds, &parsed)
            .unwrap_or_else(|e| panic!("分支 {i} 10k BIND 链应执行成功：{e}"));
    }
    let default_n = ds
        .default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .count();
    assert_eq!(
        default_n, 2,
        "plain + USING 应各落默认图 1 三元组，实际 {default_n}"
    );
    let named_n = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&NamedNode::new("http://x/g".to_string()), None, None, None)
        .count();
    assert_eq!(named_n, 1, "WITH 分支应落命名图 g 1 三元组，实际 {named_n}");
}
