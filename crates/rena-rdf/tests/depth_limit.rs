//! 深审 C-1：Turtle/TriG 集合 `()` 与 bnode 属性表 `[]` 嵌套深度上限回归。
//!
//! 实证背景：`(`×400 嵌套集合即在 tokio worker 栈溢出打挂进程，GSP /data 与
//! /shacl 未认证端点中招。修复：TurtleDoc 两个输入可控递归加深点
//! （collection / bnode_property_list）对称 inc/dec，上限 128
//! （双侧实测定值：W3C 语料峰值嵌套 6 → 21 倍余量；安全侧同 rena-sparql
//! 口径——debug 构建深递归先溢出后限深则形同虚设，见 turtle.rs MAX_NEST_DEPTH）。
//! TriG 复用 TurtleDoc 状态机，一并受益（本文件实证锁定）。

use rena_rdf::error::RdfError;
use rena_rdf::parser::{trig::TriGParser, turtle::TurtleParser, RdfParser};

/// 收集解析结果：任一 quad  Err 即整体 Err（与 GSP 端点的 fail-fast 同口径）
fn run_turtle(src: &str) -> Result<Vec<rena_rdf::Quad>, RdfError> {
    TurtleParser.parse(src.as_bytes()).collect()
}

fn run_trig(src: &str) -> Result<Vec<rena_rdf::Quad>, RdfError> {
    TriGParser.parse(src.as_bytes()).collect()
}

#[test]
fn c1_turtle_deep_collection_600_parse_err_not_crash() {
    let src = format!(
        "<http://ex/s> <http://ex/p> {}{} .",
        "(".repeat(600),
        ")".repeat(600)
    );
    let r = run_turtle(&src);
    assert!(r.is_err(), "600 层嵌套集合须 Parse Err 非崩，got {r:?}");
}

#[test]
fn c1_turtle_collection_boundary_ok() {
    // 100 层 < 上限 128：合法输入不得误杀
    let src = format!(
        "<http://ex/s> <http://ex/p> {}{} .",
        "(".repeat(100),
        ")".repeat(100)
    );
    assert!(run_turtle(&src).is_ok(), "100 层嵌套集合应正常解析");
}

#[test]
fn c1_turtle_deep_bnode_property_list_600_parse_err() {
    // 嵌套 bnode 属性表：`[ <q> [ <q> ... [] ... ] ]` 600 层
    let src = format!(
        "<http://ex/s> <http://ex/p> {}[]{} .",
        "[ <http://ex/q> ".repeat(600),
        "]".repeat(600)
    );
    let r = run_turtle(&src);
    assert!(
        r.is_err(),
        "600 层嵌套 bnode 属性表须 Parse Err 非崩，got {r:?}"
    );
}

#[test]
fn c1_turtle_unterminated_lparen_600_parse_err() {
    // 未闭合 `(`×600（语法非法输入）同样打在递归上
    let src = format!("<http://ex/s> <http://ex/p> {}", "(".repeat(600));
    let r = run_turtle(&src);
    assert!(r.is_err(), "600 层未闭合 '(' 须 Parse Err 非崩，got {r:?}");
}

#[test]
fn c1_trig_shared_state_machine_protected() {
    // TriG 复用 TurtleDoc：图块内深集合同受上限保护
    let src = format!(
        "<http://ex/g> {{ <http://ex/s> <http://ex/p> {}{} }}",
        "(".repeat(600),
        ")".repeat(600)
    );
    let r = run_trig(&src);
    assert!(
        r.is_err(),
        "TriG 图块内 600 层嵌套集合须 Parse Err 非崩，got {r:?}"
    );
    // 边界内 TriG 正常解析
    let ok = format!(
        "<http://ex/g> {{ <http://ex/s> <http://ex/p> {}{} }}",
        "(".repeat(100),
        ")".repeat(100)
    );
    assert!(run_trig(&ok).is_ok(), "TriG 100 层嵌套集合应正常解析");
}
