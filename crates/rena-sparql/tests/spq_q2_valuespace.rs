//! 批 Q2 T3：Debt #6 值空间比较与三值逻辑（ADR-Q2-3）目标态测试（SPQ-159~166，P1-Q2）
//!
//! ## 红绿证据
//!
//! 红步（2026-08-18，批次 base = 批 Q2 T2 落地后）：本文件含错误操作数/值序锁
//! 在三值真值表 + dateTime 瞬时值序落地前 FAIL——
//! 现状 = And/Or 经 eval_filter 短路且**值错误被吞为 false**（`true && error`
//! 绑 false、`error && true` 绑 false、`error || false` 绑 false——§17.2 应
//! 产 error 的三态全塌缩为 false）；dateTime 比较/等值走 Term 派生**词法序**
//! （跨时区同瞬时 `"15:38:02-08:00"` ≠ `"23:38:02Z"` 判不等；`"12:00+05:30"`
//! vs `"11:28:01Z"` 词法序与瞬时序相反——Debt #6 侦察钉档面）。
//! 绿步（T3 实现后）：真值表九形态按 §17.2 查表（error 参与不吞没）；
//! 双 dateTime 走 to_epoch_micros 瞬时值序/值等。
//!
//! ## 口径钉死（ADR-Q2-3）
//!
//! - 三值逻辑：双操作数求值后查表——`error&&false=false`、`false&&error=false`、
//!   `error||true=true`、`true||error=true`、`true&&error=error`、`error&&true=error`、
//!   `error&&error=error`、`false||error=error`、`error||false=error`、`error||error=error`；
//!   静态错误（UnknownFunction/ResourceLimit）不受真值表约束，照旧传播。
//! - dateTime：双 xsd:dateTime 比较/等值 → 瞬时值（epoch 微秒）；**无 tz 按 UTC**
//!   （钉档披露）；任一侧词法不可解析（ill-typed dateTime）→ 比较类型错误
//!   （unbound/FILTER 弃行）；`=` 通道为 bool 无三态——ill-typed 保持派生项等
//!   回落（RDFterm-equal 现状钉档）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-159~166（批 Q2 值空间比较与三值逻辑面）

use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::MemoryDataset;

fn run_query(ds: &MemoryDataset, query: &str) -> QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

/// 单表达式求值：`SELECT (<expr> AS ?v) WHERE {}` → ?v（未绑定 → None）
fn eval1(ds: &MemoryDataset, expr: &str) -> Option<rena_rdf::term::Term> {
    let res = run_query(
        ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ({expr} AS ?v) WHERE {{}}"
        ),
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 1, "空组图模式恒单行");
    rows[0].get("v").cloned()
}

/// 布尔断言：?v = 指定 xsd:boolean
fn assert_bool(ds: &MemoryDataset, expr: &str, want: bool) {
    let t = eval1(ds, expr).unwrap_or_else(|| panic!("{expr} 应绑定（unbound=红步证据）"));
    let rena_rdf::term::Term::Literal(l) = t else {
        panic!("{expr} 应产字面量")
    };
    assert_eq!(
        l.lexical,
        if want { "true" } else { "false" },
        "{expr} 词法"
    );
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some("http://www.w3.org/2001/XMLSchema#boolean"),
        "{expr} datatype"
    );
}

fn assert_unbound(ds: &MemoryDataset, expr: &str) {
    assert_eq!(eval1(ds, expr), None, "{expr} 应 unbound（类型错误）");
}

/// FILTER 行数断言
fn filter_row_count(ds: &MemoryDataset, filter: &str, want: usize) {
    let res = run_query(
        ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?x WHERE {{ VALUES ?x {{ 1 2 }} FILTER({filter}) }}"
        ),
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), want, "FILTER({filter}) 行数");
}

// ==================== SPQ-159/160：AND 三值真值表 ====================

// 覆盖:测试设计§2.2 SPQ-159（AND 真值表确定性六形态——§17.2：false 吸收 error。
// E&&F / F&&E 两形态旧短路/吞错巧合同值（红步即过），四布尔形态同；锁住防回归）
#[test]
fn spq159_and_truth_table_deterministic() {
    let ds = MemoryDataset::new(1);
    assert_bool(&ds, "true && true", true);
    assert_bool(&ds, "true && false", false);
    assert_bool(&ds, "false && true", false);
    assert_bool(&ds, "false && false", false);
    // error && false = false / false && error = false（false 吸收——
    // 错误操作数 = 1/0 除零值错误）
    assert_bool(&ds, "(1/0 > 0) && false", false);
    assert_bool(&ds, "false && (1/0 > 0)", false);
}

// 覆盖:测试设计§2.2 SPQ-160（AND 错误传播三形态——§17.2：error 与 true/error
// 组合 = error。旧行为：eval_filter 吞错为 false → 绑 false 错值（红步证据）；
// 新：类型错误 unbound / FILTER 弃行）
#[test]
fn spq160_and_error_propagation() {
    let ds = MemoryDataset::new(1);
    // true && error = error（旧绑 false——塌缩面）
    assert_unbound(&ds, "true && (1/0 > 0)");
    // error && true = error（旧短路吞错绑 false）
    assert_unbound(&ds, "(1/0 > 0) && true");
    // error && error = error（错误操作数换 ill-typed 算术面双证）
    assert_unbound(&ds, "(1/0 > 0) && (\"NaN\"^^xsd:integer + 1 > 0)");
    // FILTER 语境：true && error → error → 弃行（三值逻辑 §17.2 末步）
    filter_row_count(&ds, "?x > 1 && (1/0 > 0)", 0);
}

// ==================== SPQ-161/162：OR 三值真值表 ====================

// 覆盖:测试设计§2.2 SPQ-161（OR 真值表确定性六形态——§17.2：true 吸收 error。
// E||T / T||E 两形态旧吞错巧合同值（红步即过），布尔四形态同；锁住防回归）
#[test]
fn spq161_or_truth_table_deterministic() {
    let ds = MemoryDataset::new(1);
    assert_bool(&ds, "true || true", true);
    assert_bool(&ds, "true || false", true);
    assert_bool(&ds, "false || true", true);
    assert_bool(&ds, "false || false", false);
    // error || true = true / true || error = true（true 吸收）
    assert_bool(&ds, "(1/0 > 0) || true", true);
    assert_bool(&ds, "true || (1/0 > 0)", true);
}

// 覆盖:测试设计§2.2 SPQ-162（OR 错误传播三形态 + 嵌套传播——§17.2：
// error 与 false/error 组合 = error。旧行为：吞错绑 false（红步证据））
#[test]
fn spq162_or_error_propagation() {
    let ds = MemoryDataset::new(1);
    // false || error = error（旧绑 false）
    assert_unbound(&ds, "false || (1/0 > 0)");
    // error || false = error（旧吞错后评估右侧绑 false）
    assert_unbound(&ds, "(1/0 > 0) || false");
    // error || error = error
    assert_unbound(&ds, "(1/0 > 0) || (1/0 > 0)");
    // 嵌套传播：(error && true) || false → error || false → error
    assert_unbound(&ds, "((1/0 > 0) && true) || false");
    // FILTER 语境：false || error → error → 弃行；true || error → true → 保留
    filter_row_count(&ds, "?x > 1 || (1/0 > 0)", 1);
}

// ==================== SPQ-163~166：dateTime 值序/值等 ====================

// 覆盖:测试设计§2.2 SPQ-163（dateTime 跨时区值序——op:dateTime-less-than 修复：
// `"12:00+05:30"`(=06:30Z) < `"11:28:01Z"` 瞬时为 true；旧词法序 `"T12" > "T11"`
// 判 false（红步证据）。反向 > 双证 + 微秒精度锚）
#[test]
fn spq163_datetime_value_order_cross_tz() {
    let ds = MemoryDataset::new(1);
    assert_bool(
        &ds,
        "\"2010-06-21T12:00:00+05:30\"^^xsd:dateTime < \"2010-06-21T11:28:01Z\"^^xsd:dateTime",
        true,
    );
    assert_bool(
        &ds,
        "\"2010-06-21T11:28:01Z\"^^xsd:dateTime > \"2010-06-21T12:00:00+05:30\"^^xsd:dateTime",
        true,
    );
    // <= / >= 同臂
    assert_bool(
        &ds,
        "\"2010-06-21T12:00:00+05:30\"^^xsd:dateTime <= \"2010-06-21T06:30:00Z\"^^xsd:dateTime",
        true,
    );
    // 微秒精度锚：小数秒 1μs 差可区分（to_epoch_micros 口径）
    assert_bool(
        &ds,
        "\"2010-06-21T00:00:00.000001Z\"^^xsd:dateTime > \"2010-06-21T00:00:00Z\"^^xsd:dateTime",
        true,
    );
}

// 覆盖:测试设计§2.2 SPQ-164（dateTime 跨时区值等——op:dateTime-equal 修复：
// 同瞬时异词法 = true；旧派生项等按词法判 false（红步证据）。小数秒等价词法
// .500≡.5 同瞬时锚）
#[test]
fn spq164_datetime_value_equal_cross_tz() {
    let ds = MemoryDataset::new(1);
    // 15:38:02-08:00 = 23:38:02Z（同瞬时异词法）
    assert_bool(
        &ds,
        "\"2010-12-21T15:38:02-08:00\"^^xsd:dateTime = \"2010-12-21T23:38:02Z\"^^xsd:dateTime",
        true,
    );
    assert_bool(
        &ds,
        "\"2010-12-21T15:38:02-08:00\"^^xsd:dateTime != \"2010-12-21T23:38:02Z\"^^xsd:dateTime",
        false,
    );
    // 小数秒等价词法同瞬时
    assert_bool(
        &ds,
        "\"2010-06-21T00:00:00.500Z\"^^xsd:dateTime = \"2010-06-21T00:00:00.5Z\"^^xsd:dateTime",
        true,
    );
    // 异瞬时 = false
    assert_bool(
        &ds,
        "\"2010-12-21T15:38:02-08:00\"^^xsd:dateTime = \"2010-12-21T23:38:03Z\"^^xsd:dateTime",
        false,
    );
}

// 覆盖:测试设计§2.2 SPQ-165（无 tz 口径钉档：无 tz 按 UTC 参与瞬时值序/值等；
// ORDER BY 走瞬时值序——三值混合时区列表瞬时序 [a(06:30Z) b(07:00Z) c(11:28Z)]，
// 旧词法序 [b c a]（红步证据））
#[test]
fn spq165_datetime_no_tz_utc_and_order_by() {
    let ds = MemoryDataset::new(1);
    // 无 tz = UTC（钉档披露口径）
    assert_bool(
        &ds,
        "\"2010-06-21T11:28:01\"^^xsd:dateTime = \"2010-06-21T11:28:01Z\"^^xsd:dateTime",
        true,
    );
    assert_bool(
        &ds,
        "\"2010-06-21T11:28:02\"^^xsd:dateTime > \"2010-06-21T11:28:01Z\"^^xsd:dateTime",
        true,
    );
    // ORDER BY 瞬时值序（sparql_order_cmp → cmp_terms 同臂）
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?d WHERE { VALUES ?d { \"2010-06-21T11:28:01Z\"^^xsd:dateTime \"2010-06-21T12:00:00+05:30\"^^xsd:dateTime \"2010-06-21T07:00:00Z\"^^xsd:dateTime } } ORDER BY ?d",
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    let got: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("d"))
        .filter_map(|t| match t {
            rena_rdf::term::Term::Literal(l) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        got,
        [
            "2010-06-21T12:00:00+05:30", // 06:30Z
            "2010-06-21T07:00:00Z",
            "2010-06-21T11:28:01Z",
        ],
        "ORDER BY dateTime 瞬时值序"
    );
}

// 覆盖:测试设计§2.2 SPQ-166（ill-typed dateTime：词法不可解析 → 比较类型错误
// unbound / FILTER 弃行（旧派生词法序绑布尔错值——红步证据）；`=` bool 通道
// 保持派生项等回落钉档：异词法 ill-typed = false、同词法 = true（RDFterm-equal
// 同一性），新旧同值防回归）
#[test]
fn spq166_datetime_illtyped_error() {
    let ds = MemoryDataset::new(1);
    // 月 13 非法词法参与比较 → 类型错误 unbound（旧词法序绑布尔）
    assert_unbound(
        &ds,
        "\"2010-13-01T00:00:00Z\"^^xsd:dateTime < \"2010-06-21T00:00:00Z\"^^xsd:dateTime",
    );
    // FILTER 弃行
    filter_row_count(
        &ds,
        "\"2010-13-01T00:00:00Z\"^^xsd:dateTime < \"2100-01-01T00:00:00Z\"^^xsd:dateTime",
        0,
    );
    // `=` bool 通道钉档：异词法 ill-typed → false（新旧同值）
    assert_bool(
        &ds,
        "\"2010-13-01T00:00:00Z\"^^xsd:dateTime = \"2010-06-21T00:00:00Z\"^^xsd:dateTime",
        false,
    );
    // 同词法 ill-typed → 项同一性 true（RDFterm-equal 现状，新旧同值）
    assert_bool(
        &ds,
        "\"2010-13-01T00:00:00Z\"^^xsd:dateTime = \"2010-13-01T00:00:00Z\"^^xsd:dateTime",
        true,
    );
}
