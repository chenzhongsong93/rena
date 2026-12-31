//! 批 M：Debt #60 数值塔（i128 精确通路）目标态测试（SPQ-109~111，P1-M，ADR-M1~M4）
//!
//! ## 红绿证据
//!
//! 红步（2026-08-14，批次 base 35443b2）：本文件全锁在 i128 通路落地前 FAIL——
//! 现状 = f64 承载 + Int 家族 i64 精确通路（int_lexical_of parse::<i64> 失败 →
//! 值类型错误 → Extend 不绑定/行保留；比较走 f64 精度截断；Sum f64 累加）。
//! （双审 B-M-1 如实化：cast 腿红步 FAIL 首因 = eval1 缺 `PREFIX xsd:` 的
//! UnknownFunction（红→绿间测试线修复，评审发现时未登记此处补登），i64 parse
//! 必败的语义红静态成立；f64 spacing 在 1e19 量级 = 2048（非 1024，结论不影响））：
//! - SPQ-109：>i64 词法四函数/cast/算术全 unbound（批 K T3 一致性锁在案现状）；
//! - SPQ-110：末位相差 1 的两个 20 位数比较 f64 不可区分（< 判 false）；
//!   Sum i64 内两值累加超 i64 → f64 近似词法；
//! - SPQ-111：i128::MAX（39 位词法）现状 unbound；i64::MIN 经 `0 - n` 脱糖
//!   f64 饱和为 -9223372036854775807（差 1）。
//!
//! 位数口径（评审 M-1 回刷）：i128::MAX = 170141183460469231731687303715884105727
//! 为 **39 位**；「>i128」= 39 位中 >MAX 段及 40+ 位。
//! 绿步（批 M T2/T3 实现后）：全锁转绿。
//! 批 Q2 回刷（2026-08-18，ADR-Q2-2 + 台账 Debt #64 原文授权）：BigInt 无界塔
//! 落地——SPQ-111 旧「留债形态锚」口径作废，四面边界锁按新语义改写（MAX+1
//! CEIL / 双 40 位相加 / MIN−1 / 裸负向脱糖 / MAX×2 → BigInt 精确；ill-typed
//! 截断锚 → 类型错误 unbound），批 M 的 f64 回退通道（饱和/截断/unbound）废止。
//!
//! ADR-M2 口径（批 Q2 起由 ADR-Q2-2 取代）：Num 值承载四层塔
//! NumValue::Int(i128)/Big(BigInt)/Dec(Decimal)/Float(f64)——xsd:integer 词法
//! i128 优先、超界透明晋升 BigInt（批 M 的 >i128 回退 f64 通道逐字面废止）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-109（>i64 精确求值面）/ SPQ-110（比较/聚合精确面）/
//!      SPQ-111（i128 边界对 + i64::MIN 查询文本表达）

use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, Bindings, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::MemoryDataset;

/// 查询执行辅助：parse + translate + execute_query
fn run_query(ds: &MemoryDataset, query: &str) -> QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

fn rows_of(res: &QueryResult) -> &[Bindings] {
    match res {
        QueryResult::Select(rows) => rows,
        _ => panic!("expected Select"),
    }
}

/// 单表达式求值辅助：`SELECT (<expr> AS ?v) WHERE {}` → ?v 的 Term（未绑定 → None）
fn eval1(ds: &MemoryDataset, expr: &str) -> Option<rena_rdf::term::Term> {
    let res = run_query(
        ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ({expr} AS ?v) WHERE {{}}"
        ),
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "空组图模式恒单行");
    rows[0].get("v").cloned()
}

/// 精确整数值断言：?v = 指定词法的 xsd:integer 字面量
fn assert_int_exact(ds: &MemoryDataset, expr: &str, want_lex: &str) {
    let t = eval1(ds, expr).unwrap_or_else(|| panic!("{expr} 应绑定（现状 unbound=红步证据）"));
    match t {
        rena_rdf::term::Term::Literal(l) => {
            assert_eq!(l.lexical, want_lex, "{expr} 词法");
            assert_eq!(
                l.datatype.as_ref().map(|d| d.0.as_str()),
                Some("http://www.w3.org/2001/XMLSchema#integer"),
                "{expr} datatype"
            );
        }
        other => panic!("{expr} 应为 Literal，实际 {other:?}"),
    }
}

// ==================== SPQ-109：>i64 精确求值面 ====================

// 覆盖:测试设计§2.2 SPQ-109（四函数恒等直出：三档（20/30/38 位）× 裸/标注两形态）
#[test]
fn spq_m_math4_over_i64_exact() {
    let ds = MemoryDataset::new(1);
    // 20 位（>i64::MAX）/ 30 位 / 38 位（<i128::MAX）三档
    for lex in [
        "10000000000000000001",
        "100000000000000000000000000001",
        "99999999999999999999999999999999999999",
    ] {
        for f in ["CEIL", "FLOOR", "ROUND", "ABS"] {
            assert_int_exact(&ds, &format!("{f}({lex})"), lex);
            assert_int_exact(
                &ds,
                &format!("{f}(\"{lex}\"^^<http://www.w3.org/2001/XMLSchema#integer>)"),
                lex,
            );
        }
    }
    // ABS 负向标注形态（词法携带负号，绕开脱糖面）
    assert_int_exact(
        &ds,
        "ABS(\"-10000000000000000001\"^^<http://www.w3.org/2001/XMLSchema#integer>)",
        "10000000000000000001",
    );
}

// 覆盖:测试设计§2.2 SPQ-109（cast 三面：xsd:integer/string/decimal 精确直出）
#[test]
fn spq_m_cast_over_i64_exact() {
    let ds = MemoryDataset::new(1);
    let lex = "10000000000000000001";
    assert_int_exact(&ds, &format!("xsd:integer(\"{lex}\")"), lex);
    // cast_string：精确词法直出（datatype 无/plain）
    let t = eval1(&ds, &format!("xsd:string(\"{lex}\"^^xsd:integer)")).unwrap();
    match t {
        rena_rdf::term::Term::Literal(l) => assert_eq!(l.lexical, lex, "cast_string 词法"),
        other => panic!("cast_string 应为 Literal，实际 {other:?}"),
    }
    // cast_decimal：integer 输入精确直出（词法整数字符串 + datatype decimal）
    let t = eval1(&ds, &format!("xsd:decimal({lex})")).unwrap();
    match t {
        rena_rdf::term::Term::Literal(l) => {
            assert_eq!(l.lexical, lex, "cast_decimal 词法（i128 直出非 f64 近似）");
            assert_eq!(
                l.datatype.as_ref().map(|d| d.0.as_str()),
                Some("http://www.w3.org/2001/XMLSchema#decimal")
            );
        }
        other => panic!("cast_decimal 应为 Literal，实际 {other:?}"),
    }
}

// 覆盖:测试设计§2.2 SPQ-109（算术 Add/Sub/Mul checked 精确 + 负向脱糖 `0 - n`
// 自动转精确实证——Debt #60 偿还条件②）
#[test]
fn spq_m_arith_over_i64_exact() {
    let ds = MemoryDataset::new(1);
    assert_int_exact(&ds, "10000000000000000001 + 1", "10000000000000000002");
    assert_int_exact(&ds, "10000000000000000001 - 2", "9999999999999999999");
    assert_int_exact(&ds, "10000000000000000001 * 2", "20000000000000000002");
    // 负向脱糖：parser 一元负号 `0 - n`——i128 通路后自动精确（现状 f64 饱和）
    assert_int_exact(&ds, "-10000000000000000001", "-10000000000000000001");
    assert_int_exact(&ds, "ABS(-10000000000000000001)", "10000000000000000001");
    // i64 面回归锚（批 J B-M-6 通路零退化）：2^53+1 四则精确
    assert_int_exact(&ds, "9007199254740993 + 1", "9007199254740994");
}

// 覆盖:测试设计§2.2 SPQ-109（i128 溢出算术 → 批 Q2 起 BigInt 晋升精确，
// ADR-Q2-2；批 M 旧形态 = checked 溢出 unbound，债务原文授权改写）
#[test]
fn spq_m_arith_i128_overflow_unbound() {
    let ds = MemoryDataset::new(1);
    // i128::MAX + 1 → BigInt 晋升精确（旧：值错误 unbound——塔边界产物随无界塔消解）
    assert_int_exact(
        &ds,
        "170141183460469231731687303715884105727 + 1",
        "170141183460469231731687303715884105728",
    );
}

// ==================== SPQ-110：比较/聚合精确面 ====================

// 覆盖:测试设计§2.2 SPQ-110（末位区分比较：两个 20 位数仅末位相差 1——
// f64 在 1e19 量级 spacing=1024 不可区分，i128 精确可区分）
#[test]
fn spq_m_compare_last_digit_distinguishable() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT ?x WHERE { VALUES ?x { 10000000000000000001 10000000000000000002 } FILTER(?x < 10000000000000000002) }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "末位相差 1 的 20 位数 < 比较应可区分");
    // ORDER BY 子锚（评审 I-1 降级标注：ORDER BY 走 Term 派生 Ord 字典序、
    // 不经 cmp_terms——同长数字词法下字典序=数值序巧合，本锚非 i128 鉴别锚，
    // 混合类型排序偏差面 = Debt #6 归口；保留为防意外回归哨兵）
    let res = run_query(
        &ds,
        "SELECT ?x WHERE { VALUES ?x { 10000000000000000003 10000000000000000001 10000000000000000002 } } ORDER BY ?x",
    );
    let rows = rows_of(&res);
    let got: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("x"))
        .filter_map(|t| match t {
            rena_rdf::term::Term::Literal(l) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        got,
        [
            "10000000000000000001",
            "10000000000000000002",
            "10000000000000000003"
        ],
        "ORDER BY i128 精确序"
    );
}

// 覆盖:测试设计§2.2 SPQ-110（Min/Max 经 cmp_terms 精确 + Sum 整数通路 i128 累加）
#[test]
fn spq_m_aggregate_over_i64_exact() {
    let ds = MemoryDataset::new(1);
    // MAX：两 20 位数末位区分；播种序大在前（评审 I-3：f64 比较 Equal →
    // max_by 取末元素 = 小值，红步 FAIL 可证；i128 精确比较恢复鉴别力）
    let res = run_query(
        &ds,
        "SELECT (MAX(?x) AS ?m) WHERE { VALUES ?x { 10000000000000000002 10000000000000000001 } }",
    );
    let rows = rows_of(&res);
    let m = rows[0].get("m").unwrap();
    match m {
        rena_rdf::term::Term::Literal(l) => {
            assert_eq!(l.lexical, "10000000000000000002", "MAX 精确")
        }
        other => panic!("MAX 应为 Literal，实际 {other:?}"),
    }
    // SUM：i64 内两值累加超 i64（9223372036854775807 × 2 = 18446744073709551614
    // < i128::MAX）——现状 f64 累加近似/饱和词法，i128 通路精确
    let res = run_query(
        &ds,
        "SELECT (SUM(?x) AS ?s) WHERE { VALUES ?x { 9223372036854775807 9223372036854775807 } }",
    );
    let rows = rows_of(&res);
    let s = rows[0].get("s").unwrap();
    match s {
        rena_rdf::term::Term::Literal(l) => assert_eq!(
            l.lexical, "18446744073709551614",
            "SUM 整数通路 i128 累加精确（现状 f64 饱和 9223372036854775807 或近似词法）"
        ),
        other => panic!("SUM 应为 Literal，实际 {other:?}"),
    }
}

// ==================== SPQ-111：i128 边界对 + i64::MIN 表达 ====================

// 覆盖:测试设计§2.2 SPQ-111（边界对：i128::MAX 精确 / MAX+1 批 Q2 起 BigInt
// 晋升恒等精确——ADR-Q2-2，台账 Debt #64 原文授权改写；off-by-one 变异锁）
#[test]
fn spq_m_i128_boundary_pair() {
    let ds = MemoryDataset::new(1);
    // i128::MAX（39 位 170141183460469231731687303715884105727）精确恒等
    assert_int_exact(
        &ds,
        "CEIL(170141183460469231731687303715884105727)",
        "170141183460469231731687303715884105727",
    );
    // i128::MAX+1（39 位 ...728）：批 Q2 起 BigInt 层精确恒等（批 M 旧锁 =
    // f64 通道词法 parse 失败 unbound——无界塔落地后回退通道废止，留债面消解）
    assert_int_exact(
        &ds,
        "CEIL(170141183460469231731687303715884105728)",
        "170141183460469231731687303715884105728",
    );
}

// 覆盖:测试设计§2.2 SPQ-111（批 Q2 改写——ADR-Q2-2 + Debt #64 原文授权，
// 函数名保留批 M 旧称维持 SPQ 追溯，语义按新塔翻转：
// ① 双 40 位（>i128）词法相加 → BigInt 层精确 2×(10^40−1) = 19999…998（41 位）
// ——批 M 旧锁 = f64→i64 饱和双加溢出 unbound，回退通道废止；
// ② ill-typed `"1.9"^^xsd:integer` 相加 → 词法空间校验拒收、类型错误 unbound
// ——批 M 旧锁 = 静默截断 1+1=2（评审 I-2 逐字保持锚），毒数据截断面废止）
#[test]
fn spq_m_arith_float_channel_legacy_anchor() {
    let ds = MemoryDataset::new(1);
    // ① 双 >i128 Int 词法相加 → BigInt 精确（旧：i64::MAX 饱和双加溢出 unbound）
    assert_int_exact(
        &ds,
        "9999999999999999999999999999999999999999 + 9999999999999999999999999999999999999999",
        "19999999999999999999999999999999999999998",
    );
    // ② ill-typed 词法（小数点标 integer）→ 类型错误 unbound（旧：截断得 2）
    assert!(
        eval1(&ds, "\"1.9\"^^xsd:integer + \"1.9\"^^xsd:integer").is_none(),
        "ill-typed 词法相加应类型错误 unbound（批 M 静默截断通路废止）"
    );
}

// 覆盖:测试设计§2.2 SPQ-111（评审 M-3 登记面：cast_integer decimal/double 分支
// 随 i128 通路升精确——`xsd:integer("1e20"^^xsd:double)` 旧饱和 i64::MAX 词法 →
// 新精确 100000000000000000000（f64 可精确表示 1e20）；方向向好的行为变化锚）
#[test]
fn spq_m_cast_integer_from_double_large() {
    let ds = MemoryDataset::new(1);
    assert_int_exact(
        &ds,
        "xsd:integer(\"1e20\"^^xsd:double)",
        "100000000000000000000",
    );
}

// 覆盖:测试设计§2.2 SPQ-111（i64::MIN 查询文本精确表达——`0 - 9223372036854775808`
// 脱糖经 i128 通路精确；physical.rs:3926 旧注释「不可经查询文本表达」随绿步回刷）
#[test]
fn spq_m_i64_min_expressible_exact() {
    let ds = MemoryDataset::new(1);
    assert_int_exact(&ds, "-9223372036854775808", "-9223372036854775808");
    assert_int_exact(&ds, "ABS(-9223372036854775808)", "9223372036854775808");
}

// 覆盖:测试设计§2.2 SPQ-111（双审 B-M-2 补锁：Sub/Mul i128 边界 + MIN 聚合。
// 批 Q2 改写——ADR-Q2-2 + Debt #64 原文授权：溢出/下溢透明晋升 BigInt 精确，
// 三处批 M 旧 unbound/饱和锁按新语义翻转；恰界与 MIN 聚合锚保留）
#[test]
fn spq_m_i128_boundary_arith_and_min() {
    let ds = MemoryDataset::new(1);
    // i128::MIN - 1 → BigInt 下溢晋升精确 -2^127-1（标注形态词法携带负号直达
    // 数值层；批 M 旧锁 = checked 下溢 unbound，与 MAX+1 上溢同形态——两面同愈）
    assert_int_exact(
        &ds,
        "\"-170141183460469231731687303715884105728\"^^xsd:integer - 1",
        "-170141183460469231731687303715884105729",
    );
    // 裸形态负向：-(39 位词法) 经 `0 - n` 脱糖——正侧超 i128::MAX 晋升 Big 层，
    // 精确负值直出（批 M 旧锁 = f64 饱和通路绑 -9223372036854775807——
    // i64::MIN 时代同构的「裸负向不可达下溢界」形态随无界塔根治）
    assert_int_exact(
        &ds,
        "-170141183460469231731687303715884105728",
        "-170141183460469231731687303715884105728",
    );
    // (i128::MAX - 1) + 1 = MAX 恰界精确（off-by-one 变异锁，保留）
    assert_int_exact(
        &ds,
        "170141183460469231731687303715884105726 + 1",
        "170141183460469231731687303715884105727",
    );
    // Mul 溢出：i128::MAX * 2 → BigInt 精确 2^128−2（批 M 旧锁 = unbound）
    assert_int_exact(
        &ds,
        "170141183460469231731687303715884105727 * 2",
        "340282366920938463463374607431768211454",
    );
    // MIN 聚合：两 20 位数末位区分（播种序小在前——min_by 全 Equal 取首元素，
    // 红步 FAIL 可证形态同 MAX 反转锚；锚保留）
    let res = run_query(
        &ds,
        "SELECT (MIN(?x) AS ?m) WHERE { VALUES ?x { 10000000000000000001 10000000000000000002 } }",
    );
    let rows = rows_of(&res);
    match rows[0].get("m") {
        Some(rena_rdf::term::Term::Literal(l)) => {
            assert_eq!(l.lexical, "10000000000000000001", "MIN 精确")
        }
        other => panic!("MIN 应为 Literal，实际 {other:?}"),
    }
}

// 覆盖:测试设计§2.2 SPQ-111（双审 A-M-1 登记面：cast_integer decimal/double 分支
// 饱和目标值随塔升迁移——xsd:integer("INF"^^xsd:double) 旧饱和 i64::MAX 词法 →
// 新饱和 i128::MAX 词法；±INF/超 i128 double 同族；F&O FOAR0002 既有偏差形态
// （规范应报错、引擎绑饱和值），W3C 套件零覆盖，行为变化登记锁）
#[test]
fn spq_m_cast_integer_double_saturation_registry() {
    let ds = MemoryDataset::new(1);
    assert_int_exact(
        &ds,
        "xsd:integer(\"INF\"^^xsd:double)",
        "170141183460469231731687303715884105727",
    );
    assert_int_exact(
        &ds,
        "xsd:integer(\"-INF\"^^xsd:double)",
        "-170141183460469231731687303715884105728",
    );
    // NaN 面新旧一致（f64 as i128 = 0）锚
    assert_int_exact(&ds, "xsd:integer(\"NaN\"^^xsd:double)", "0");
}
