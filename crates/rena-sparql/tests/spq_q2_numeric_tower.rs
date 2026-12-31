//! 批 Q2 T2：Debt #64 数值塔（ADR-Q2-2）目标态测试（SPQ-147~158，P1-Q2）
//!
//! ## 红绿证据
//!
//! 红步（2026-08-17，批次 base = 批 Q2 T1 落地后）：本文件全锁在四层塔
//! （Int(i128)/Big(BigInt)/Dec(精确定点)/Float(f64)）落地前 FAIL——
//! 现状 = Int(i128)/Float(f64) 双层：>i128 词法回退 Float 且 family 仍标 Int
//! （算术走 f64→i64 饱和旧通路）、decimal 恒 f64、ill-typed 词法静默数值化
//! （"NaN"^^xsd:integer+5 绑 5、"1e3"^^xsd:integer 绑 1000、"1.9"^^xsd:integer
//! 截断绑 1——台账 Debt #64「毒数据注入 0 值」面）。
//!
//! ## 口径钉死（ADR-Q2-2）
//!
//! - 提升：Int 溢出→Big；Int→Dec(scale 0)；{Int,Big,Dec}×Dbl→Float（f64 语义保持）。
//! - 除法：integer/integer → xsd:decimal（SPARQL 提升表）；可除尽精确（尾随零
//!   修剪，整数值补 ".0" 同 fmt_decimal 形态）；不可除尽扩至 DIV_SCALE=34 位
//!   half-even（XPath impl-defined 自由度）。
//! - 比较：{Int,Big,Dec} 跨族精确（scale 对齐 BigInt）；涉 Float 降 f64（钉档）。
//! - ill-typed：integer=`[+-]?[0-9]+`（ws-collapse 后）/decimal=严格无指数/
//!   double=十进制+指数或 ±INF/NaN；非法 → 类型错误（算术 unbound / 比较错误
//!   传播 / FILTER 弃行）。旧静默行为废止（台账原文授权改写 SPQ-111 回退锚）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-147~158（批 Q2 数值塔面）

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

/// 字面量断言：词法 + datatype 双精确
fn assert_lit(ds: &MemoryDataset, expr: &str, want_lex: &str, want_dt: &str) {
    let t = eval1(ds, expr).unwrap_or_else(|| panic!("{expr} 应绑定（unbound=红步证据）"));
    let rena_rdf::term::Term::Literal(l) = t else {
        panic!("{expr} 应产字面量")
    };
    assert_eq!(l.lexical, want_lex, "{expr} 词法");
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some(want_dt),
        "{expr} datatype"
    );
}

fn assert_unbound(ds: &MemoryDataset, expr: &str) {
    assert_eq!(eval1(ds, expr), None, "{expr} 应 unbound（类型错误）");
}

const INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const DBL: &str = "http://www.w3.org/2001/XMLSchema#double";

/// i128::MAX + 1 = 170141183460469231731687303715884105728（40 位段起点）
const MAX_P1: &str = "170141183460469231731687303715884105728";

// 覆盖:SPQ-147（BigInt 算术精确：>i128 词法参与 + - *，结果精确词法直出）
#[test]
fn spq147_bigint_arithmetic_exact() {
    let ds = MemoryDataset::new(1);
    // MAX+1 + 1 = MAX+2（旧：f64 通道 → i64 饱和 unbound）
    assert_lit(
        &ds,
        &format!("\"{MAX_P1}\"^^xsd:integer + 1"),
        "170141183460469231731687303715884105729",
        INT,
    );
    // MAX+1 - 1 = MAX（回到 i128 域仍精确）
    assert_lit(
        &ds,
        &format!("\"{MAX_P1}\"^^xsd:integer - 1"),
        "170141183460469231731687303715884105727",
        INT,
    );
    // 2^127 * 3 = 5070602400912917605986812821504×3 超 i128
    assert_lit(
        &ds,
        "\"170141183460469231731687303715884105728\"^^xsd:integer * 3",
        "510423550381407695195061911147652317184",
        INT,
    );
    // 负向：-(MAX+1) - 1 精确
    assert_lit(
        &ds,
        "0 - \"170141183460469231731687303715884105728\"^^xsd:integer - 1",
        "-170141183460469231731687303715884105729",
        INT,
    );
}

// 覆盖:SPQ-148（BigInt 比较精确：45 位末位差 1 区分；= 与 < 双态）
#[test]
fn spq148_bigint_comparison_exact() {
    let ds = MemoryDataset::new(1);
    let a = "123456789012345678901234567890123456789012345";
    let b = "123456789012345678901234567890123456789012346";
    assert_lit(
        &ds,
        &format!("\"{a}\"^^xsd:integer < \"{b}\"^^xsd:integer"),
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
    assert_lit(
        &ds,
        &format!("\"{a}\"^^xsd:integer = \"{a}\"^^xsd:integer"),
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
    assert_lit(
        &ds,
        &format!("\"{a}\"^^xsd:integer = \"{b}\"^^xsd:integer"),
        "false",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
    // BigInt × Int 跨层比较（旧：Big 回退 f64 与 i128 域不可比面）
    assert_lit(
        &ds,
        &format!("\"{MAX_P1}\"^^xsd:integer > 5"),
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
}

// 覆盖:SPQ-149（整数除法 decimal 精确 + 不可除尽 34 位定点口径）
#[test]
fn spq149_division_decimal_exact() {
    let ds = MemoryDataset::new(1);
    assert_lit(&ds, "\"10\"^^xsd:integer / \"4\"^^xsd:integer", "2.5", DEC);
    assert_lit(&ds, "\"8\"^^xsd:integer / \"2\"^^xsd:integer", "4.0", DEC);
    // 不可除尽：1/3 → 0.(34 个 3)（DIV_SCALE=34；第 35 位 3 <5 不进位）
    assert_lit(
        &ds,
        "\"1\"^^xsd:integer / \"3\"^^xsd:integer",
        "0.3333333333333333333333333333333333",
        DEC,
    );
    // BigInt 除法：2^130 / 2^128 = 4.0 精确
    assert_lit(
        &ds,
        "\"1361129467683753853853498429727072845824\"^^xsd:integer / \"340282366920938463463374607431768211456\"^^xsd:integer",
        "4.0",
        DEC,
    );
}

// 覆盖:SPQ-150（decimal 精确算术：0.1+0.2=0.3 精确——f64 旧产 0.30000000000000004；
// 高精度乘法 20 位小数面）
#[test]
fn spq150_decimal_arithmetic_exact() {
    let ds = MemoryDataset::new(1);
    assert_lit(
        &ds,
        "\"0.1\"^^xsd:decimal + \"0.2\"^^xsd:decimal",
        "0.3",
        DEC,
    );
    assert_lit(
        &ds,
        "\"1.005\"^^xsd:decimal * \"1000\"^^xsd:integer",
        "1005.0",
        DEC,
    );
    assert_lit(
        &ds,
        "\"123456789.12345678901234567890\"^^xsd:decimal + \"0.00000000000000000001\"^^xsd:decimal",
        "123456789.12345678901234567891",
        DEC,
    );
    // 减法借位精确
    assert_lit(
        &ds,
        "\"1.000\"^^xsd:decimal - \"0.001\"^^xsd:decimal",
        "0.999",
        DEC,
    );
}

// 覆盖:SPQ-151（decimal 比较精确：18 位小数末位差 f64 不可区分面）
#[test]
fn spq151_decimal_comparison_exact() {
    let ds = MemoryDataset::new(1);
    assert_lit(
        &ds,
        "\"1.00000000000000001\"^^xsd:decimal < \"1.00000000000000002\"^^xsd:decimal",
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
    // int × decimal 跨族值等（1 ≡ 1.0）
    assert_lit(
        &ds,
        "\"1\"^^xsd:integer = \"1.0\"^^xsd:decimal",
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
    assert_lit(
        &ds,
        "\"1.1\"^^xsd:decimal > \"1\"^^xsd:integer",
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
}

// 覆盖:SPQ-152（Sum/Avg 精确：BigInt 累加超 i128；Avg decimal 精确）
#[test]
fn spq152_sum_avg_exact() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT (SUM(?x) AS ?s) (AVG(?x) AS ?a) WHERE {{ VALUES ?x {{ \"{MAX_P1}\"^^xsd:integer \"{MAX_P1}\"^^xsd:integer }} }}"
        ),
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 1);
    let rena_rdf::term::Term::Literal(s) = rows[0].get("s").unwrap() else {
        panic!("sum literal")
    };
    assert_eq!(
        s.lexical, "340282366920938463463374607431768211456",
        "BigInt Sum 精确"
    );
    assert_eq!(s.datatype.as_ref().map(|d| d.0.as_str()), Some(INT));
    let rena_rdf::term::Term::Literal(a) = rows[0].get("a").unwrap() else {
        panic!("avg literal")
    };
    // Avg = integer/integer → decimal（SPARQL 提升表）；整数值 canonical decimal
    // 补 ".0"（fmt_decimal 形态，Jena 同口径）
    assert_eq!(
        a.lexical,
        format!("{MAX_P1}.0"),
        "Avg 同值恒等（canonical decimal）"
    );
    assert_eq!(
        a.datatype.as_ref().map(|d| d.0.as_str()),
        Some(DEC),
        "Avg 产 decimal"
    );
    // decimal Avg 精确：1, 2 → 1.5
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT (AVG(?x) AS ?a) WHERE { VALUES ?x { \"1\"^^xsd:integer \"2\"^^xsd:integer } }",
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    let rena_rdf::term::Term::Literal(a) = rows[0].get("a").unwrap() else {
        panic!("avg literal")
    };
    assert_eq!(a.lexical, "1.5");
    assert_eq!(a.datatype.as_ref().map(|d| d.0.as_str()), Some(DEC));
}

// 覆盖:SPQ-153（cast 精确：>i128 integer 直出 / decimal cast 精确 / string 化不丢位）
#[test]
fn spq153_cast_exact() {
    let ds = MemoryDataset::new(1);
    assert_lit(&ds, &format!("xsd:integer(\"{MAX_P1}\")"), MAX_P1, INT);
    assert_lit(
        &ds,
        &format!("xsd:integer(\"{MAX_P1}\"^^xsd:integer)"),
        MAX_P1,
        INT,
    );
    // decimal cast：integer → decimal 精确词法
    assert_lit(
        &ds,
        &format!("xsd:decimal(\"{MAX_P1}\"^^xsd:integer)"),
        MAX_P1,
        DEC,
    );
    // string 化：>i128 integer 词法直出（旧：f64 回退丢位）；
    // cast_string 产 simple literal（RDF 1.1 simple ≡ xsd:string，Term 模型
    // normalize_datatype 归一为 datatype None——既有 str_lit 口径，cast-string.srx
    // 值等锚同形）
    let t = eval1(&ds, &format!("xsd:string(\"{MAX_P1}\"^^xsd:integer)")).unwrap();
    let rena_rdf::term::Term::Literal(l) = t else {
        panic!("literal")
    };
    assert_eq!(l.lexical, MAX_P1, "xsd:string 词法直出不丢位");
    assert_eq!(l.datatype, None, "simple literal（≡ xsd:string）");
    // decimal → integer 截断精确（向零）
    assert_lit(&ds, "xsd:integer(\"2.7\"^^xsd:decimal)", "2", INT);
    assert_lit(&ds, "xsd:integer(\"-2.7\"^^xsd:decimal)", "-2", INT);
}

// 覆盖:SPQ-154（ill-typed 算术收严：台账 Debt #64「毒数据注入 0 值」面废止——
// 旧：绑 5 / 1000 / 1；新：类型错误 unbound）
#[test]
fn spq154_illtyped_arithmetic_rejected() {
    let ds = MemoryDataset::new(1);
    assert_unbound(&ds, "\"NaN\"^^xsd:integer + 5");
    assert_unbound(&ds, "\"1e3\"^^xsd:integer + 0");
    assert_unbound(&ds, "\"1.9\"^^xsd:integer + 0");
    assert_unbound(&ds, "\"abc\"^^xsd:decimal * 2");
    // 合法 ws-collapse 词法保持接受（XSD whiteSpace=collapse）
    assert_lit(&ds, "\" 42 \"^^xsd:integer + 1", "43", INT);
}

// 覆盖:SPQ-155（ill-typed 比较错误传播：FILTER 弃行 / BIND unbound；
// 同词法 ill-typed 项等保持 RDFterm-equal true）
#[test]
fn spq155_illtyped_comparison_error() {
    let ds = MemoryDataset::new(1);
    assert_unbound(&ds, "\"NaN\"^^xsd:integer < 5");
    // FILTER 行弃：error → 解被丢弃（§17.2 三值逻辑）
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?x WHERE { VALUES ?x { 1 2 } FILTER(\"NaN\"^^xsd:integer < ?x) }",
    );
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 0, "ill-typed 比较 error → FILTER 弃行");
    // RDFterm-equal：同词法同 datatype 的 ill-typed 字面量项等仍为 true
    assert_lit(
        &ds,
        "sameTerm(\"NaN\"^^xsd:integer, \"NaN\"^^xsd:integer)",
        "true",
        "http://www.w3.org/2001/XMLSchema#boolean",
    );
}

// 覆盖:SPQ-156（Float 混合通道保持：double 族运算 f64 语义钉档；Big×double → f64）
#[test]
fn spq156_double_channel_preserved() {
    let ds = MemoryDataset::new(1);
    // double 族 f64 通道词法走 fmt_double 科学形态（"2.5E0" 既有钉档口径）
    assert_lit(&ds, "\"1.5\"^^xsd:double + 1", "2.5E0", DBL);
    // BigInt 与 double 混合 → double 通道（近似钉档）
    let t = eval1(&ds, &format!("\"{MAX_P1}\"^^xsd:integer + 1.0e0")).unwrap();
    let rena_rdf::term::Term::Literal(l) = t else {
        panic!("literal")
    };
    assert_eq!(l.datatype.as_ref().map(|d| d.0.as_str()), Some(DBL));
    // NaN 不可比保持（double NaN < 1 → error → unbound）
    assert_unbound(&ds, "\"NaN\"^^xsd:double < 1");
}

// 覆盖:SPQ-157（ABS/CEIL/FLOOR/ROUND 在 Big/Dec 层精确）
#[test]
fn spq157_math_functions_exact() {
    let ds = MemoryDataset::new(1);
    assert_lit(
        &ds,
        &format!("ABS(-\"{MAX_P1}\"^^xsd:integer)"),
        MAX_P1,
        INT,
    );
    assert_lit(&ds, "CEIL(\"2.5\"^^xsd:decimal)", "3", DEC);
    assert_lit(&ds, "FLOOR(\"2.5\"^^xsd:decimal)", "2", DEC);
    // ROUND half-up（XPath round_xpath 既有口径：>=0.5 进位）
    assert_lit(&ds, "ROUND(\"2.5\"^^xsd:decimal)", "3", DEC);
    assert_lit(&ds, "ROUND(\"-2.5\"^^xsd:decimal)", "-2", DEC);
    assert_lit(&ds, "CEIL(\"-2.5\"^^xsd:decimal)", "-2", DEC);
    // decimal 恒等面：整数 decimal CEIL 恒等保持词法族
    assert_lit(&ds, "CEIL(\"7.0\"^^xsd:decimal)", "7", DEC);
}

// 覆盖:SPQ-158（除零语义钉住：integer/decimal/double 全族除零 → 类型错误 unbound，
// 现状行为保持；零的 decimal 判定经精确塔）
#[test]
fn spq158_division_by_zero_anchors() {
    let ds = MemoryDataset::new(1);
    assert_unbound(&ds, "1 / 0");
    assert_unbound(&ds, "\"1.5\"^^xsd:decimal / \"0.0\"^^xsd:decimal");
    assert_unbound(&ds, "\"1.5\"^^xsd:double / 0.0e0");
    assert_unbound(&ds, &format!("\"{MAX_P1}\"^^xsd:integer / 0"));
}

// 覆盖:SPQ-158b（decimal 零值规范词法补锁：批 Q2 T7 门禁回归实证——trimmed()
// 旧零守卫跳修使 xsd:string("0.0"^^xsd:decimal) 漏出 "0.0"（cast-string n04
// 红）；零值尾随零同须修剪至 scale=0 → "0"）
#[test]
fn spq158b_decimal_zero_canonical_lexical() {
    let ds = MemoryDataset::new(1);
    // xsd:string cast 产 plain 字面量（datatype=None = RDF 1.1 简单字面量），
    // 词法精确锚
    for (expr, want) in [
        ("xsd:string(\"0.0\"^^xsd:decimal)", "0"),
        ("xsd:string(\"0.000\"^^xsd:decimal)", "0"),
        ("xsd:string(\"-0.0\"^^xsd:decimal)", "0"),
        // 非零小数修剪面不回摆
        ("xsd:string(\"2.50\"^^xsd:decimal)", "2.5"),
        ("xsd:string(\"10.10\"^^xsd:decimal)", "10.1"),
    ] {
        let t = eval1(&ds, expr).unwrap_or_else(|| panic!("{expr} 应绑定"));
        let rena_rdf::term::Term::Literal(l) = t else {
            panic!("{expr} 应产字面量")
        };
        assert_eq!(l.lexical, want, "{expr} 词法");
    }
}
