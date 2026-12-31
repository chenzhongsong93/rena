//! 深审 C-1：解析递归深度上限回归（未认证远程栈溢出防护）。
//!
//! 实证背景：`SELECT * WHERE {` + 200 层嵌套 `{}`（400 字节）即在 tokio worker
//! 栈溢出打挂进程（Windows 下非 panic 不可捕获），query/update 未认证端点中招；
//! ASK / INSERT...WHERE 同崩。修复：parser 六个输入可控递归加深点对称 inc/dec，
//! 上限 128（实测全量 W3C 语料峰值深度 9，余量约 14 倍，见 parser.rs MAX_PARSE_DEPTH）。
//!
//! 本文件锁定：各加深点 600 层输入 → Parse Err 非进程崩；边界内合法输入正常解析。

use rena_sparql::error::QueryError;
use rena_sparql::parser::{parse_query, parse_update};

/// 构造 N 层嵌套空组的 SELECT 查询（`SELECT * WHERE { { { ... } } }`）
fn nested_groups(n: usize) -> String {
    format!("SELECT * WHERE {}{}", "{ ".repeat(n), "}".repeat(n))
}

#[test]
fn c1_deep_group_nesting_600_parse_err_not_crash() {
    let q = nested_groups(600);
    let r = parse_query(&q);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "600 层嵌套组须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_group_nesting_boundary_ok() {
    // 真边界（实测翻转点 127 Ok / 128 Err）：顶层 query_level+WHERE 组占 2 帧，
    // 127 层嵌套组计费深度恰 128 = 上限最后一格——合法输入不得误杀，
    // 且本用例同时实证「限深前最大递归栈量安全」
    let q = nested_groups(127);
    assert!(
        parse_query(&q).is_ok(),
        "127 层嵌套组（计费深度恰 128）应正常解析"
    );
}

#[test]
fn c1_group_nesting_boundary_err() {
    // 真边界另一侧：128 层嵌套组计费深度 129 > 128，首格超限须 Parse Err 非崩
    let q = nested_groups(128);
    let r = parse_query(&q);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "128 层嵌套组（计费深度 129 超限）须 Parse Err，got {r:?}"
    );
}

#[test]
fn c1_sibling_optional_200_ok() {
    // 兄弟顺序消耗型（质量 I-1 锁变异用例）：顶层并列 200 个 OPTIONAL——
    // 每个 OPTIONAL 体各进/出 parse_group_pattern 一次（深度 1 增 1 减），
    // 若 depth_leave 失效（只增不减）则计数累积至 200 > 128 误杀合法输入。
    // 本用例断言 is_ok 锁死该变异（TDD 实证：删 depth_leave 本用例即红）。
    let q = format!(
        "SELECT * WHERE {{ ?s ?p ?o {} }}",
        "OPTIONAL { ?s ?p ?o } ".repeat(200)
    );
    let r = parse_query(&q);
    assert!(r.is_ok(), "200 个并列 OPTIONAL 应正常解析，got {r:?}");
}

#[test]
fn c1_unterminated_brace_600_parse_err_not_crash() {
    // 深审实证：未闭合 `{`×300（语法非法输入）同崩——崩溃在解析器递归自身
    let q = format!("SELECT * WHERE {}", "{".repeat(600));
    let r = parse_query(&q);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "600 层未闭合 '{{' 须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_ask_and_construct_deep_nesting_parse_err() {
    for q in [
        format!("ASK {}{}", "{ ".repeat(600), "}".repeat(600)),
        format!(
            "CONSTRUCT {{ ?s ?p ?o }} WHERE {}{}",
            "{ ".repeat(600),
            "}".repeat(600)
        ),
    ] {
        let r = parse_query(&q);
        assert!(
            matches!(r, Err(QueryError::Parse(_))),
            "深嵌套 ASK/CONSTRUCT 须 Parse Err 非崩，got {r:?}"
        );
    }
}

#[test]
fn c1_update_insert_where_deep_nesting_parse_err() {
    // 深审实证：/update INSERT{}WHERE 深嵌套同崩
    let u = format!(
        "INSERT {{ ?s ?p ?o }} WHERE {}{}",
        "{ ".repeat(600),
        "}".repeat(600)
    );
    let r = parse_update(&u);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "INSERT...WHERE 600 层嵌套须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_deep_filter_paren_expr_parse_err() {
    // 表达式加深点：FILTER 内 `(`×600（每层经 parse_primary+parse_unary 计 2 层）
    let q = format!(
        "SELECT * WHERE {{ ?s ?p ?o . FILTER({}1{}) }}",
        "(".repeat(600),
        ")".repeat(600)
    );
    let r = parse_query(&q);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "FILTER 600 层括号表达式须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_filter_paren_boundary_ok() {
    // 50 层括号 × 2 计数/层 = 100 < 128：不得误杀
    let q = format!(
        "SELECT * WHERE {{ ?s ?p ?o . FILTER({}1{}) }}",
        "(".repeat(50),
        ")".repeat(50)
    );
    assert!(parse_query(&q).is_ok(), "50 层括号表达式应正常解析");
}

#[test]
fn c1_deep_unary_not_chain_parse_err() {
    // 一元前缀加深点：`!`×600 每级一个递归帧
    let q = format!(
        "SELECT * WHERE {{ ?s ?p ?o . FILTER({}1) }}",
        "!".repeat(600)
    );
    let r = parse_query(&q);
    assert!(
        matches!(r, Err(QueryError::Parse(_))),
        "`!`×600 前缀链须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_deep_path_paren_and_inverse_parse_err() {
    // 属性路径加深点：`(`×600 括号子路径 与 `^`×600 逆向前缀链
    for q in [
        format!(
            "SELECT * WHERE {{ ?s {}:p{} ?o }}",
            "(".repeat(600),
            ")".repeat(600)
        ),
        format!("SELECT * WHERE {{ ?s {}:p ?o }}", "^".repeat(600)),
    ] {
        let r = parse_query(&q);
        assert!(
            matches!(r, Err(QueryError::Parse(_))),
            "深嵌套属性路径须 Parse Err 非崩，got {r:?}"
        );
    }
}

#[test]
fn c1_deep_bnode_and_collection_in_where_parse_err() {
    // 三元组项加深点：`[` 属性表与 `(` 集合各 600 层
    let q_bracket = format!(
        "SELECT * WHERE {{ ?s :p {} }}",
        "[".repeat(600) + &"]".repeat(600)
    );
    let q_paren = format!(
        "SELECT * WHERE {{ ?s :p {} }}",
        "(".repeat(600) + &")".repeat(600)
    );
    for q in [q_bracket, q_paren] {
        let r = parse_query(&q);
        assert!(
            matches!(r, Err(QueryError::Parse(_))),
            "WHERE 内 600 层 `[`/`(` 须 Parse Err 非崩，got {r:?}"
        );
    }
}

#[test]
fn c1_subquery_nesting_counts_toward_limit() {
    // 批 K T4 深审 C-3 重定标：子查询计费由「query_level 帧 + WHERE 组帧」双帧
    // 上调为每层 10 帧（天然双帧 + parse_subquery 加征 SUBQUERY_DEPTH_EXTRA=8）
    // ——translate 阶段子查询臂 + 修饰器外裹链帧放大 4~6+ 帧/级未计入原口径
    // （深审探针：带修饰器嵌套 debug 2MB 15 层过 / 20 层崩，校准不变式违背）。
    // 新口径实层封顶 12：顶层骨架 2 + 12×10 = 122 ≤ 128 → Ok
    // （旧口径锚：50 层 = 2 + 50×2 = 102 → Ok，批 K T4 起行为变更转正）
    let mut q = String::from("SELECT * WHERE { ?s ?p ?o ");
    for _ in 0..12 {
        q.push_str("{ SELECT * WHERE { ");
    }
    // 每层子查询两个 `{`（花括号元素 + 子查询 WHERE 组）需两个 `}` 配平
    q.push_str(&"}".repeat(24));
    q.push('}');
    let r = parse_query(&q);
    assert!(r.is_ok(), "12 层子查询应在预算内放行，got {r:?}");
    // 13 层 = 顶层骨架 2 + 13×10 = 132 > 128 → Parse Err 非崩（封顶翻转锁）
    let mut q13 = String::from("SELECT * WHERE { ?s ?p ?o ");
    for _ in 0..13 {
        q13.push_str("{ SELECT * WHERE { ");
    }
    q13.push_str(&"}".repeat(26));
    q13.push('}');
    let r2 = parse_query(&q13);
    assert!(
        matches!(r2, Err(QueryError::Parse(_))),
        "13 层子查询须 Parse Err 非崩"
    );
    // 叠加语义锁定：12 层链再包 1 层组——最内层 `{SELECT` 经 ahead_subquery
    // 前瞻免帧，但整链作为子查询计入加征：外层骨架 2 + 加征 8 + 链 122
    // = 132 > 128 必超限（加征后组嵌套余量同步收紧的预期行为）
    let deep = format!("SELECT * WHERE {{{q}}}");
    let r3 = parse_query(&deep);
    assert!(
        matches!(r3, Err(QueryError::Parse(_))),
        "12 层子查询叠加 1 层组须 Parse Err 非崩"
    );
}
