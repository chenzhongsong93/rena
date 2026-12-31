//! 批 J T1 内置函数库全集 + cast 6 + eval_expr Result 化 测试（P1-J T1，ADR-J1/J2/J3）
//!
//! 红绿证据：红步 = 本文档全部红步用例在实现前 FAIL（函数 catch-all None / cast 子集）；
//! 回归锁 4 条（spq_j_coalesce_error_falls_back / spq_j_filter_error_treated_false /
//! spq_j_bind_error_unbound / spq_j_agg_error_skips_row）实现前即 PASS，锁定既有
//! 值类型错误传播语义防漂移（非红步，不提供红证据）。
//! 批 J T1 评审修复（C-1/A-M-3/B-M-2/B-M-4/B-M-5/B-M-6/B-M-1/B-M-7，双审 11 条闭环）：
//! 新增红步用例见下方各条头注释（修复前 FAIL 形态逐条标注）。
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；批次 base commit：2ca91c2。
//!
//! T6 回刷（原 B-I-1 登记项已清偿）：科学计数法数值字面量（1.5E2 无类型标注形态）
//! 已随批 J T5 修复轮清偿——parser parse_number 指数回溯（M-2 核查），裸 1.5E2 现按
//! DOUBLE 词法解析为 xsd:double（parser_full.rs spq_j_values_numeric_literal_forms 锚 +
//! 探针实测三形态全绿；`1e` 非合法 DOUBLE 仍正确回退拒绝）。不占 T6 债务编号（台账决议注记留档）。
//!
//! 覆盖:测试设计§2.2 L127 SPQ-079~086 函数段 + W3C 套件 expression/functions 子套件
//!      （69 条豁免面：68 条 functions 行 + subquery#subquery12）+ cast 子套件 6 条
//!      + aggregates#agg-err-02 同族（IF/isNumeric/COALESCE/xsd:double）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self};
use rena_sparql::exec::{execute_query, Bindings};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_DTDURATION: &str = "http://www.w3.org/2001/XMLSchema#dayTimeDuration";

/// 字面量项辅助（datatype 为 None 的 plain literal）
fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,

        dir: None,
    })
}

/// 带 datatype 的字面量项
fn lit_dt(s: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,

        dir: None,
    })
}

/// 带 lang 的字面量项
fn lit_lang(s: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: Some(lang.into()),

        dir: None,
    })
}

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn insert(ds: &MemoryDataset, s: &str, p: &str, o: Term) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(nn(s), NamedNode::new(p), o))
        .unwrap();
    tx.commit().unwrap();
}

/// 查询执行辅助：parse + translate + execute_query，失败即 panic（断言上下文）
fn run_query(ds: &MemoryDataset, query: &str) -> rena_sparql::exec::QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

/// SELECT 行断言辅助：取单行单列的词法/标签视图
fn rows_of(res: &rena_sparql::exec::QueryResult) -> &[Bindings] {
    match res {
        rena_sparql::exec::QueryResult::Select(rows) => rows,
        _ => panic!("expected Select"),
    }
}

/// 项字符串视图（NamedNode→IRI、Literal→lexical、BlankNode→标签）
fn tval(t: &Term) -> &str {
    match t {
        Term::NamedNode(n) => &n.0,
        Term::Literal(l) => &l.lexical,
        Term::BlankNode(b) => b,
        Term::Triple(_) => "<<triple>>",
    }
}

fn term_val<'a>(row: &'a Bindings, var: &str) -> &'a Term {
    row.get(var)
        .unwrap_or_else(|| panic!("变量 {var} 未绑定: {row:?}"))
}

// ===========================================================================
// —— 红步（实现前 FAIL，实现后转绿）——
// ===========================================================================

// 覆盖:测试设计§2.2 SPQ-085 未知函数面 + Debt #48 残余面（未知函数静默 error 清偿）
// W3C 锚：无直接用例（未知函数 = 查询级静态性错误，SPARQL §17.4，对齐 Jena/ARQ）
// 投影路径（Extend 算子）内未知函数同样查询级报错——与 FILTER 路径（下一条用例）
// 同源（ADR-J1 静态性错误不分落点一律向上传播；批 J T1 评审修复 B-M-2/A-M-1：
// 变体细化为 QueryError::UnknownFunction——HTTP 层映射 400，与求值错误 500 区分）
#[test]
fn spq_j_eval_unknown_function_errors() {
    let ds = MemoryDataset::new(1);
    let q = parse_query("SELECT (FOO(1) AS ?x) WHERE {}").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let err = execute_query(&ds, &alg).expect_err("SELECT 投影内未知函数应报查询级错误");
    assert!(
        matches!(err, rena_sparql::error::QueryError::UnknownFunction(_)),
        "未知函数应为 QueryError::UnknownFunction，实际 {err:?}"
    );
    assert!(err.to_string().contains("FOO"), "错误信息应含函数名: {err}");
}

// 覆盖:测试设计§2.2 SPQ-085 未知函数面 + Debt #48 残余面（未知函数静默 error 清偿）
// W3C 锚：无直接用例（未知函数 = 查询级静态性错误，SPARQL §17.4，对齐 Jena/ARQ）
#[test]
fn spq_j_unknown_function_query_error() {
    let ds = MemoryDataset::new(1);
    // FILTER 内未知函数 → 查询级错误（QueryError::UnknownFunction），
    // 不得静默按 false 过滤
    let q = parse_query("ASK { FILTER(UNKNOWN_FN(1)) }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let err = execute_query(&ds, &alg).expect_err("未知函数应报查询级错误");
    assert!(
        matches!(err, rena_sparql::error::QueryError::UnknownFunction(_)),
        "未知函数应为 QueryError::UnknownFunction，实际 {err:?}"
    );
    assert!(
        err.to_string().contains("UNKNOWN_FN"),
        "错误信息应含函数名: {err}"
    );
}

// 覆盖:W3C expression/functions#ucase01/lcase01（ucase01-non-bmp 同族）
#[test]
fn spq_j_str_ucase_lcase() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/s1", "http://e/p", lit_lang("abc", "en"));
    insert(&ds, "http://e/s2", "http://e/p", lit("BAZ"));
    let res = run_query(
        &ds,
        "PREFIX : <http://e/> SELECT ?s (UCASE(?o) AS ?u) (LCASE(?o) AS ?l) WHERE { ?s :p ?o }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 2);
    for r in rows {
        let u = term_val(r, "u");
        let l = term_val(r, "l");
        match tval(term_val(r, "s")) {
            "http://e/s1" => {
                assert_eq!(tval(u), "ABC");
                assert_eq!(tval(l), "abc");
                // lang 保留（与 W3C ucase01 期望一致）
                assert!(matches!(u, Term::Literal(l) if l.lang.as_deref() == Some("en")));
            }
            _ => {
                assert_eq!(tval(u), "BAZ");
                assert_eq!(tval(l), "baz");
            }
        }
    }
}

// 覆盖:W3C expression/functions#concat01/concat02/concat-empty/concat-single + subquery#subquery12
#[test]
fn spq_j_str_concat_substr() {
    let ds = MemoryDataset::new(1);
    // CONCAT 变长 + 空参
    let res = run_query(
        &ds,
        "SELECT (CONCAT('a','b','c') AS ?s) (CONCAT() AS ?e) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(tval(term_val(&rows[0], "s")), "abc");
    assert_eq!(tval(term_val(&rows[0], "e")), "");
    // SUBSTR 三形态（1-based 字符位）
    let res = run_query(
        &ds,
        "SELECT (SUBSTR('foobar',2,3) AS ?a) (SUBSTR('foobar',2) AS ?b) (SUBSTR('食べ物',2,1) AS ?c) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(tval(term_val(&rows[0], "a")), "oob");
    assert_eq!(tval(term_val(&rows[0], "b")), "oobar");
    assert_eq!(tval(term_val(&rows[0], "c")), "べ");
}

// 覆盖:W3C expression/functions#length01/length01-non-bmp（字符数语义）
#[test]
fn spq_j_strlen() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT (STRLEN('foo') AS ?a) (STRLEN('👨‍👩‍👧‍👦') AS ?b) WHERE {}",
    );
    let rows = rows_of(&res);
    let a = term_val(&rows[0], "a");
    let b = term_val(&rows[0], "b");
    assert_eq!(tval(a), "3");
    assert_eq!(tval(b), "7", "非 BMP 串按字符（码点）计数");
    assert!(
        matches!(a, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_INTEGER))
    );
}

// 覆盖:W3C expression/functions#contains01/starts01/ends01
#[test]
fn spq_j_str_contains_starts_ends() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT (CONTAINS('foobar','oba') AS ?c) (STRSTARTS('foobar','foo') AS ?st) \
         (STRENDS('foobar','bar') AS ?en) (CONTAINS('foobar','xyz') AS ?c2) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "c")), "true");
    assert_eq!(tval(term_val(r, "st")), "true");
    assert_eq!(tval(term_val(r, "en")), "true");
    assert_eq!(tval(term_val(r, "c2")), "false");
}

// 覆盖:W3C expression/functions#strbefore01a/strbefore02/strafter01a/strafter02
#[test]
fn spq_j_str_before_after() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/s1", "http://e/p", lit_lang("abc", "en"));
    let res = run_query(
        &ds,
        "PREFIX : <http://e/> SELECT ?s (STRBEFORE(?o,'b') AS ?b) (STRAFTER(?o,'b') AS ?a) \
         (STRBEFORE(?o,'x') AS ?miss) WHERE { ?s :p ?o }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    let b = term_val(&rows[0], "b");
    let a = term_val(&rows[0], "a");
    let miss = term_val(&rows[0], "miss");
    assert_eq!(tval(b), "a");
    assert_eq!(tval(a), "c");
    assert_eq!(tval(miss), "", "未命中 → 空字面量");
    // lang 随第一参数保留
    assert!(matches!(b, Term::Literal(l) if l.lang.as_deref() == Some("en")));
}

// 覆盖:W3C expression/functions#encode01/encode01-non-bmp（UTF-8 百分号编码，unreserved 不编码）
#[test]
fn spq_j_str_encode_for_uri() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT (ENCODE_FOR_URI('100% 日本語') AS ?e) (ENCODE_FOR_URI('a-b_c.d~') AS ?k) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(
        tval(term_val(&rows[0], "e")),
        "100%25%20%E6%97%A5%E6%9C%AC%E8%AA%9E"
    );
    assert_eq!(
        tval(term_val(&rows[0], "k")),
        "a-b_c.d~",
        "unreserved 不编码"
    );
}

// 覆盖:W3C expression/functions#replace01/replace02/replace03/replace-case-insensitive（ADR-J2 regex crate）
#[test]
fn spq_j_regex_replace() {
    let ds = MemoryDataset::new(1);
    // REGEX 搜索语义 + flags 子集 'i'
    let res = run_query(
        &ds,
        "SELECT (REGEX('foobar','^foo') AS ?a) (REGEX('abc','^b') AS ?b) \
         (REGEX('aAbB','a','i') AS ?c) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "a")), "true");
    assert_eq!(tval(term_val(r, "b")), "false");
    assert_eq!(tval(term_val(r, "c")), "true");
    // REPLACE：捕获组 $1/$2 + 'i' flag
    let res = run_query(
        &ds,
        "SELECT (REPLACE('banana','ana','*') AS ?a) \
         (REPLACE('aAbBaC','a','~/','i') AS ?b) \
         (REPLACE('abcd','(ab)|(a)','[1=$1][2=$2]') AS ?c) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "a")), "b*na");
    assert_eq!(tval(term_val(r, "b")), "~/~/bB~/C");
    assert_eq!(tval(term_val(r, "c")), "[1=ab][2=]cd");
}

// 覆盖:W3C expression/functions#abs01/ceil01/floor01/round01（结果家族随输入）
#[test]
fn spq_j_num_abs_ceil_floor_round() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT (ABS(-2.5) AS ?a) (CEIL(-1.6) AS ?c) (FLOOR(-1.6) AS ?f) \
         (ROUND(2.5) AS ?r) (ROUND(-1.5) AS ?rn) (ROUND(1) AS ?ri) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    let a = term_val(r, "a");
    let c = term_val(r, "c");
    let f = term_val(r, "f");
    let rr = term_val(r, "r");
    let rn = term_val(r, "rn");
    let ri = term_val(r, "ri");
    assert_eq!(tval(a), "2.5");
    assert!(
        matches!(a, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_DECIMAL))
    );
    assert_eq!(tval(c), "-1");
    assert_eq!(tval(f), "-2");
    assert_eq!(tval(rr), "3", "2.5 半数 → 正无穷侧 3");
    assert_eq!(tval(rn), "-1", "-1.5 半数 → 正无穷侧 -1（XPath fn:round）");
    assert_eq!(tval(ri), "1");
    assert!(
        matches!(ri, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_INTEGER))
    );
}

// 覆盖:W3C expression/functions#year/month/day/now01（datetime.rs，ADR-J3）
#[test]
fn spq_j_now_year_month_day() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (YEAR('2010-06-21T11:28:01Z'^^xsd:dateTime) AS ?y) \
         (MONTH('2010-06-21T11:28:01Z'^^xsd:dateTime) AS ?m) \
         (DAY('2010-06-21T11:28:01Z'^^xsd:dateTime) AS ?d) \
         (DATATYPE(NOW()) AS ?nowdt) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "y")), "2010");
    assert_eq!(tval(term_val(r, "m")), "6");
    assert_eq!(tval(term_val(r, "d")), "21");
    // NOW() → xsd:dateTime（W3C now01 同型断言）
    assert_eq!(tval(term_val(r, "nowdt")), XSD_DATETIME);
}

// 覆盖:W3C expression/functions#hours/minutes/seconds/timezone/tz（时区词法保留）
#[test]
fn spq_j_hours_minutes_seconds_tz() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (HOURS('2010-12-21T15:38:02-08:00'^^xsd:dateTime) AS ?h) \
         (MINUTES('2010-12-21T15:38:02-08:00'^^xsd:dateTime) AS ?mi) \
         (SECONDS('2010-12-21T15:38:02-08:00'^^xsd:dateTime) AS ?s) \
         (TZ('2010-12-21T15:38:02-08:00'^^xsd:dateTime) AS ?tz) \
         (TZ('2011-02-01T01:02:03'^^xsd:dateTime) AS ?notz) \
         (TIMEZONE('2010-06-21T11:28:01Z'^^xsd:dateTime) AS ?tzd) \
         (TIMEZONE('2010-12-21T15:38:02-08:00'^^xsd:dateTime) AS ?tzd2) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "h")), "15", "分量按词法本地值（不转 UTC）");
    assert_eq!(tval(term_val(r, "mi")), "38");
    assert_eq!(tval(term_val(r, "s")), "2");
    assert_eq!(tval(term_val(r, "tz")), "-08:00");
    assert_eq!(tval(term_val(r, "notz")), "", "无时区 → 空串");
    assert_eq!(tval(term_val(r, "tzd")), "PT0S");
    let tzd2 = term_val(r, "tzd2");
    assert_eq!(tval(tzd2), "-PT8H");
    assert!(
        matches!(tzd2, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_DTDURATION))
    );
}

// 覆盖:W3C expression/functions#md5-01/sha1-01/sha256-01/sha384-01/sha512-01（哈希族，自实现）
#[test]
fn spq_j_hash_md5_sha1_sha256() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "SELECT (MD5('foo') AS ?m) (SHA1('foo') AS ?s1) (SHA256('foo') AS ?s2) \
         (SHA384('foo') AS ?s3) (SHA512('foo') AS ?s5) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "m")), "acbd18db4cc2f85cedef654fccc4a4d8");
    assert_eq!(
        tval(term_val(r, "s1")),
        "0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33"
    );
    assert_eq!(
        tval(term_val(r, "s2")),
        "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae"
    );
    assert_eq!(
        tval(term_val(r, "s3")),
        "98c11ffdfdd540676b1a137cb1a22b2a70350c9a44171d6b1180c6be5cbb2ee3f79d532c8a1dd9ef2e8e08e752a3babb"
    );
    assert_eq!(
        tval(term_val(r, "s5")),
        "f7fbba6e0636f890e56fbbf3283e524c6fa3204ae298382d624741d0dc6638326e282c41be5e4254d8820772c5518a2c5a8c0c7f7eda19594a7eb539453e1ed7"
    );
}

// 覆盖:W3C expression/functions#isnumeric01 + 判定族（isURI=isIRI 别名；#48 用户验收轮症状）
#[test]
fn spq_j_isiri_isblank_isliteral_isnumeric() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (isIRI(<http://e/a>) AS ?i) (isURI(<http://e/a>) AS ?iu) \
         (isBlank(BNODE()) AS ?b) (isLiteral('x') AS ?l) \
         (isNumeric(42) AS ?n) (isNumeric('42') AS ?ns) (isNumeric(1.5) AS ?nf) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "i")), "true");
    assert_eq!(tval(term_val(r, "iu")), "true", "isURI 为 isIRI 别名");
    assert_eq!(tval(term_val(r, "b")), "true");
    assert_eq!(tval(term_val(r, "l")), "true");
    assert_eq!(tval(term_val(r, "n")), "true");
    assert_eq!(tval(term_val(r, "ns")), "false", "plain string 非数值");
    assert_eq!(tval(term_val(r, "nf")), "true");
}

// 覆盖:W3C expression/functions#strdt01/02/03-rdf11/strlang01/02/03-rdf11
#[test]
fn spq_j_lang_langmatches_strdt_strlang() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (LANG('foo'@en) AS ?l) (LANGMATCHES('en-US','en') AS ?m1) \
         (LANGMATCHES('en','fr') AS ?m2) (LANGMATCHES('en','*') AS ?m3) \
         (STRDT('42', xsd:integer) AS ?d) (STRLANG('foo','en-US') AS ?sl) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "l")), "en");
    assert_eq!(tval(term_val(r, "m1")), "true");
    assert_eq!(tval(term_val(r, "m2")), "false");
    assert_eq!(tval(term_val(r, "m3")), "true");
    let d = term_val(r, "d");
    assert_eq!(tval(d), "42");
    assert!(
        matches!(d, Term::Literal(l) if l.datatype.as_ref().map(|x| x.0.as_str()) == Some(XSD_INTEGER))
    );
    let sl = term_val(r, "sl");
    assert_eq!(tval(sl), "foo");
    assert!(matches!(sl, Term::Literal(l) if l.lang.as_deref() == Some("en-US")));
}

// 覆盖:W3C expression/functions#iri01/iri02 + SAMETERM（IRI 常量字符串解析期按 BASE 折叠）
#[test]
fn spq_j_sameterm_iri_uri() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (sameTerm(1, 1) AS ?a) (sameTerm(1, '1') AS ?b) \
         (IRI('http://e/x') AS ?i) (URI(<http://e/y>) AS ?u) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "a")), "true");
    assert_eq!(tval(term_val(r, "b")), "false", "sameTerm 值/类型敏感");
    assert_eq!(tval(term_val(r, "i")), "http://e/x");
    assert_eq!(tval(term_val(r, "u")), "http://e/y");
}

// 覆盖:W3C expression/functions#if01/if02 + aggregates#agg-err-02 同族（IF 惰性分支）
#[test]
fn spq_j_if() {
    let ds = MemoryDataset::new(1);
    // 惰性：未选分支不求值（1/0 在未选分支不报错）
    let res = run_query(
        &ds,
        "SELECT (IF(true, 1, 1/0) AS ?a) (IF(false, 1/0, 2) AS ?b) (IF(true, 'x', 'y') AS ?c) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "a")), "1");
    assert_eq!(tval(term_val(r, "b")), "2");
    assert_eq!(tval(term_val(r, "c")), "x");
    // 条件自身错误 → IF 整体错误 → 变量不绑定（if02 期望形态）
    let res = run_query(&ds, "SELECT (IF(1/0, false, true) AS ?e) WHERE {}");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].contains_key("e"),
        "IF 条件错误 → 不绑定: {:?}",
        rows[0]
    );
}

// 覆盖:W3C expression/functions#uuid01/uuid02/struuid01/rand01/now01/bnode01（ADR-J6：实现 + 豁免保留）
#[test]
fn spq_j_rand_uuid_struuid_bnode_implemented() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (UUID() AS ?u) (STRUUID() AS ?su) (RAND() AS ?r) (NOW() AS ?n) \
         (BNODE() AS ?b) (BNODE('k') AS ?b1) (BNODE('k') AS ?b2) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    // UUID()：urn:uuid: IRI，8-4-4-4-12 形态（uuid01 同型断言）
    let u = tval(term_val(r, "u"));
    assert_eq!(u.len(), 45, "urn:uuid: + 36 hex");
    assert!(u.starts_with("urn:uuid:"));
    assert!(
        u[9..].chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
        "UUID 形态 8-4-4-4-12: {u}"
    );
    // STRUUID()：plain literal 36 字符（struuid01 同型断言）
    let su = term_val(r, "su");
    assert!(matches!(su, Term::Literal(_)));
    let su_lex = tval(su);
    assert_eq!(su_lex.len(), 36);
    assert!(
        su_lex.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
        "STRUUID 形态 8-4-4-4-12: {su_lex}"
    );
    // RAND()：xsd:double ∈ [0,1)
    let rr = term_val(r, "r");
    assert!(
        matches!(rr, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_DOUBLE))
    );
    let rv: f64 = tval(rr).parse().unwrap();
    assert!((0.0..1.0).contains(&rv));
    // BNODE('k') 同串同标签（deterministic）
    assert_eq!(tval(term_val(r, "b1")), tval(term_val(r, "b2")));
    // BNODE() 无参为 BlankNode
    assert!(matches!(term_val(r, "b"), Term::BlankNode(_)));
}

// 覆盖:W3C cast#cast-string/cast-int/cast-decimal/cast-double（M-1：cast 6 不含 dateTime）
#[test]
fn spq_j_cast_string_integer_decimal_double() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (xsd:string(42) AS ?s) (xsd:string(<http://e/i>) AS ?si) \
         (xsd:integer(2.5) AS ?i1) (xsd:integer(-2.5) AS ?i2) (xsd:integer(true) AS ?i3) \
         (xsd:decimal('1.5') AS ?d) (xsd:double('1.5E2') AS ?db) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "s")), "42");
    assert_eq!(tval(term_val(r, "si")), "http://e/i");
    assert_eq!(
        tval(term_val(r, "i1")),
        "2",
        "2.5 → 截断 2（cast-int 期望）"
    );
    assert_eq!(
        tval(term_val(r, "i2")),
        "-2",
        "-2.5 → 截断 -2（向零截断非 round）"
    );
    assert_eq!(tval(term_val(r, "i3")), "1", "boolean true → 1");
    assert_eq!(tval(term_val(r, "d")), "1.5");
    let db = term_val(r, "db");
    assert_eq!(tval(db), "150");
    assert!(
        matches!(db, Term::Literal(l) if l.datatype.as_ref().map(|x| x.0.as_str()) == Some(XSD_DOUBLE))
    );
}

// 覆盖:W3C cast#cast-bool（true/false/1/0 + 数值 EBV）
#[test]
fn spq_j_cast_boolean() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (xsd:boolean('true') AS ?a) (xsd:boolean('0') AS ?b) \
         (xsd:boolean(0) AS ?c) (xsd:boolean(1.5) AS ?d) (xsd:boolean(false) AS ?e) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "a")), "true");
    assert_eq!(tval(term_val(r, "b")), "false");
    assert_eq!(tval(term_val(r, "c")), "false");
    assert_eq!(tval(term_val(r, "d")), "true");
    assert_eq!(tval(term_val(r, "e")), "false");
}

// 覆盖:W3C cast#cast-float（cast 6 面第六型；xsd:dateTime 不占 cast 名额，词法走 datetime.rs）
#[test]
fn spq_j_cast_float() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (xsd:float('1.5') AS ?f) (xsd:float(2) AS ?fi) (xsd:float(true) AS ?fb) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    for v in ["f", "fi", "fb"] {
        let t = term_val(r, v);
        assert!(
            matches!(t, Term::Literal(l) if l.datatype.as_ref().map(|x| x.0.as_str()) == Some(XSD_FLOAT)),
            "{v} 应为 xsd:float: {t:?}"
        );
    }
    assert_eq!(tval(term_val(r, "f")), "1.5");
    assert_eq!(tval(term_val(r, "fi")), "2");
    assert_eq!(tval(term_val(r, "fb")), "1");
}

// ===========================================================================
// —— 批 J T1 评审修复（双审 11 条闭环；各条头注释标注红步形态）——
// ===========================================================================

// 覆盖:评审 C-1（SUBSTR 单参越界索引 → panic）
// 红绿证据：红步 = 修复前 `SUBSTR('abc')` 经 args[1] 越界索引直接 panic（进程
// abort）；修复后 args.get(1) 缺参 → 值类型错误 → 投影不绑定（不变量 8）
#[test]
fn spq_j_substr_single_arg_error() {
    let ds = MemoryDataset::new(1);
    let res = run_query(&ds, "SELECT (SUBSTR('abc') AS ?x) WHERE {}");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].contains_key("x"),
        "单参 SUBSTR 应值类型错误 → 不绑定: {:?}",
        rows[0]
    );
}

// 覆盖:评审 A-M-3（SUBSTR 长度 i64 溢出 → panic）
// 红绿证据：红步 = 修复前 `start + round(len)` 溢出 i64（debug 模式 panic）；
// 修复后 saturating 加法 + 越界按 F&O 裁剪（超出串长 → 空串）
#[test]
fn spq_j_substr_huge_len() {
    let ds = MemoryDataset::new(1);
    // i64::MAX 长度：start(1) + len(i64::MAX) 溢出 → 修复前 panic
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (SUBSTR('abc', 1, 9223372036854775807) AS ?x) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        tval(term_val(&rows[0], "x")),
        "abc",
        "超长 len 按越界裁剪 → 整串"
    );
    // 起点超长：start_r > slen → 空串（既有裁剪语义回归）
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (SUBSTR('abc', 9223372036854775807, 1) AS ?x) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(tval(term_val(&rows[0], "x")), "", "起点超长 → 空串");
}

// 覆盖:评审 B-M-7（SUBSTR NaN 起点/长度 → F&O 空串；-inf → 钳位 0 起点）
// 红绿证据：红步 = 修复前 round(NaN)=NaN 参与 i64/索引运算行为未定义
// （NaN as i64 = 0 偶合产出全串，违反 F&O）；修复后 NaN → 空串、-inf → 整串
#[test]
fn spq_j_substr_nan_start() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (SUBSTR('abc', 'NaN'^^xsd:double, 2) AS ?x) \
         (SUBSTR('abc', 1, 'NaN'^^xsd:double) AS ?y) \
         (SUBSTR('abc', '-INF'^^xsd:double) AS ?z) WHERE {}",
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    assert_eq!(tval(term_val(r, "x")), "", "NaN 起点 → F&O 空串");
    assert_eq!(tval(term_val(r, "y")), "", "NaN 长度 → F&O 空串");
    assert_eq!(
        tval(term_val(r, "z")),
        "abc",
        "-inf 起点 → round(-inf)=-inf → 钳位 0 → 整串"
    );
}

// 覆盖:评审 B-M-2（NOW §17.4.5.1：同一查询执行内所有调用同值）
// 红绿证据：红步 = 修复前每次求值调 now_utc()（词法级概念违规）；修复后
// ExecCtx 构造期缓存。注：now_utc 秒级精度下 FILTER 形态偶合难红，本用例以
// 双路断言（FILTER 无行 + 投影两列相等）作回归锁
#[test]
fn spq_j_now_same_value_within_query() {
    let ds = MemoryDataset::new(1);
    // ① 同查询两处 NOW 不等 → FILTER 过滤全部行（同值则无行）
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT ?a ?b WHERE { BIND(NOW() AS ?a) BIND(NOW() AS ?b) FILTER(?a != ?b) }",
    );
    assert!(
        rows_of(&res).is_empty(),
        "同一查询执行内 NOW() 必须同值（?a != ?b 应无行）"
    );
    // ② SELECT 两列相等断言（同值可观测）
    let res = run_query(&ds, "SELECT (NOW() AS ?a) (NOW() AS ?b) WHERE {}");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        tval(term_val(&rows[0], "a")),
        tval(term_val(&rows[0], "b")),
        "同一查询内两处 NOW() 词法相等"
    );
    // ③ NOW 词法可回解析为 xsd:dateTime（输出形态契约）
    let lex = tval(term_val(&rows[0], "a"));
    assert!(
        rena_rdf::datetime::DateTime::parse(lex).is_some(),
        "NOW 词法可回解析: {lex}"
    );
}

// 覆盖:评审 B-M-2（未知函数静态预检——AND 短路 / IF 惰性 / COALESCE 回落不吞）
// 红绿证据：红步 = 三形态修复前静默通过（短路/惰性不触发 eval_function
// catch-all，ADR-J1「四路一律传播」宣称不成立）；修复后一律
// QueryError::UnknownFunction（对齐 Jena 编译期报错）
#[test]
fn spq_j_unknown_function_short_circuit() {
    let ds = MemoryDataset::new(1);
    let cases: &[(&str, &str)] = &[
        (
            "SELECT ?s WHERE { BIND(1 AS ?s) FILTER(false && UNKNOWN(?x)) }",
            "FILTER(false && UNKNOWN(?x))",
        ),
        (
            "SELECT (IF(false, UNKNOWN(1), 2) AS ?x) WHERE {}",
            "IF(false, UNKNOWN(1), 2)",
        ),
        (
            "SELECT (COALESCE(1, UNKNOWN()) AS ?x) WHERE {}",
            "COALESCE(1, UNKNOWN())",
        ),
    ];
    for (q, name) in cases {
        let parsed = parse_query(q).unwrap();
        let alg = algebra::translate(&parsed).unwrap();
        let err = execute_query(&ds, &alg).expect_err(&format!("{name} 短路/惰性不得吞掉未知函数"));
        assert!(
            matches!(err, rena_sparql::error::QueryError::UnknownFunction(_)),
            "{name} 应为 UnknownFunction: {err:?}"
        );
    }
}

// 覆盖:评审 B-M-4（EBV §17.2.2 全规则——FILTER 与 IF 双路径表驱动）
// 红绿证据：红步 = 旧口径「lexical != "false" 即真」下 IF(0,1,2)=1（应 2）、
// IF('0'^^xsd:boolean,1,2)=1（应 2）；修复后按 §17.2.2：boolean 按值、
// 数值按非零非 NaN、字符串按非空、其余类型 → 错误
#[test]
fn spq_j_ebv_full_rules() {
    let ds = MemoryDataset::new(1);
    // IF 路径表驱动：(条件字面量, 期望分支值)——true → 取 1 分支，false → 取 2 分支
    let cases: &[(&str, &str)] = &[
        ("true", "1"),                 // xsd:boolean true → 真
        ("false", "2"),                // xsd:boolean false → 假
        ("0", "2"),                    // 数值零 → 假（旧口径红：产出 1）
        ("1", "1"),                    // 数值非零 → 真
        ("0.0", "2"),                  // decimal 零 → 假
        ("-0.0", "2"),                 // double 负零 → 假
        ("'NaN'^^xsd:double", "2"),    // NaN → 假
        ("''", "2"),                   // 空串 → 假
        ("'abc'", "1"),                // 非空串 → 真
        ("'0'^^xsd:boolean", "2"),     // boolean 词法 '0' → 假（旧口径红：产出 1）
        ("'true'^^xsd:boolean", "1"),  // boolean 词法 'true' → 真
        ("'false'^^xsd:boolean", "2"), // boolean 词法 'false' → 假
        ("'1'^^xsd:integer", "1"),     // typed 整数 1 → 真
    ];
    for (cond, expect) in cases {
        // 表驱动查询统一带 xsd: 前缀（typed 用例依赖完整 datatype IRI——
        // 无前缀时 xsd:double 解析为相对 IRI，EBV 按「其余类型」报错 ≠ 测例意图）
        let res = run_query(
            &ds,
            &format!(
                "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
                 SELECT (IF({cond}, 1, 2) AS ?x) WHERE {{}}"
            ),
        );
        let rows = rows_of(&res);
        assert_eq!(rows.len(), 1, "{cond} 应产出一行");
        assert_eq!(
            tval(term_val(&rows[0], "x")),
            *expect,
            "IF({cond}, 1, 2) 应取 {expect} 分支"
        );
    }
    // FILTER 路径：IRI → EBV 类型错误 → FILTER false → 无行
    let res = run_query(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { BIND(1 AS ?s) FILTER(<http://e/iri>) }",
    );
    assert!(
        rows_of(&res).is_empty(),
        "IRI 作 FILTER 条件 → EBV 类型错误 → false → 无行"
    );
    // IF 条件 EBV 类型错误（IRI）→ IF 整体错误 → 不绑定
    let res = run_query(&ds, "SELECT (IF(<http://e/iri>, 1, 2) AS ?x) WHERE {}");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].contains_key("x"),
        "IF 条件 EBV 类型错误 → 不绑定: {:?}",
        rows[0]
    );
}

// 覆盖:评审 B-M-5（STRLANG 第二参须 simple literal——typed/lang 标签 → 错误）
// 红绿证据：红步 = 修复前第二参 typed/lang 被原样当作标签串（STRLANG('foo',
// '42'^^xsd:integer) 产出 lang "42"）；修复后值类型错误 → 不绑定
#[test]
fn spq_j_strlang_invalid_second_arg() {
    let ds = MemoryDataset::new(1);
    for q in [
        "SELECT (STRLANG('foo','42'^^xsd:integer) AS ?x) WHERE {}",
        "SELECT (STRLANG('foo','en'@fr) AS ?x) WHERE {}",
        "SELECT (STRLANG('foo',<http://e/tag>) AS ?x) WHERE {}",
    ] {
        let res = run_query(&ds, q);
        let rows = rows_of(&res);
        assert_eq!(rows.len(), 1, "{q} 应产出一行");
        assert!(
            !rows[0].contains_key("x"),
            "非法第二参 → 不绑定: {q} → {:?}",
            rows[0]
        );
    }
    // 合法第二参回归（strlang01/02 锚语义不受影响）
    let res = run_query(&ds, "SELECT (STRLANG('foo','en-US') AS ?x) WHERE {}");
    let rows = rows_of(&res);
    assert!(
        matches!(term_val(&rows[0], "x"), Term::Literal(l) if l.lang.as_deref() == Some("en-US"))
    );
}

// 覆盖:评审 B-M-6（>2^53 整数 i64 精确通路——ABS/CEIL/FLOOR/ROUND + cast
// string/decimal 对 xsd:integer 输入不再经 f64 丢精度）
// 红绿证据：红步 = 修复前 ABS(9007199254740993) → 9007199254740992（f64 舍入）；
// 修复后全路径精确。边界注：i64::MIN（-9223372036854775808）不可经查询文本
// 表达——parser 一元负号脱糖为 `0 - n`，正数侧 2^63 超 i64 上限经 f64 饱和
// 为 i64::MAX，故文本可表的最负整数为 i64::MIN+1；ABS(i64::MIN) 溢出分支
// 由 physical.rs 模块单测 spq_j_abs_i64_min_overflow 直构 Term 覆盖
#[test]
fn spq_j_bigint_precision() {
    let ds = MemoryDataset::new(1);
    let big = "9007199254740993"; // 2^53 + 1（f64 不可精确表示）
    let minp1 = "-9223372036854775807"; // i64::MIN + 1（查询文本可表的最负整数）
    let res = run_query(
        &ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             SELECT (ABS({big}) AS ?a) (CEIL({big}) AS ?c) (FLOOR({big}) AS ?f) \
             (ROUND({big}) AS ?r) (xsd:string({big}) AS ?s) (xsd:decimal({big}) AS ?d) \
             (ROUND({minp1}) AS ?rmin) (xsd:string({minp1}) AS ?smin) \
             (xsd:decimal({minp1}) AS ?dmin) (ABS({minp1}) AS ?amin) WHERE {{}}"
        ),
    );
    let rows = rows_of(&res);
    let r = &rows[0];
    // 2^53+1：整型函数与 cast 面全精确
    for v in ["a", "c", "f", "r", "s"] {
        assert_eq!(tval(term_val(r, v)), big, "{v}({big}) 须精确保值");
    }
    let d = term_val(r, "d");
    assert_eq!(tval(d), big, "xsd:decimal cast 须精确");
    assert!(
        matches!(d, Term::Literal(l) if l.datatype.as_ref().map(|x| x.0.as_str()) == Some(XSD_DECIMAL))
    );
    // i64::MIN+1 边界：ROUND/string/decimal 恒等精确；ABS 精确（不溢出）
    assert_eq!(tval(term_val(r, "rmin")), minp1);
    assert_eq!(tval(term_val(r, "smin")), minp1);
    assert_eq!(tval(term_val(r, "dmin")), minp1);
    assert_eq!(
        tval(term_val(r, "amin")),
        "9223372036854775807",
        "ABS 边界精确"
    );
}

// 覆盖:评审 B-M-1（日历合法性查询侧可观测：YEAR 对非法日历 → 不绑定）
// 红绿证据：红步 = datetime.rs 修复前 2011-02-29 被接受（day ≤ 31 即收），
// YEAR 产出 2011；修复后 parse 拒绝 → 值类型错误 → 不绑定
#[test]
fn spq_j_year_invalid_calendar_unbound() {
    let ds = MemoryDataset::new(1);
    let res = run_query(
        &ds,
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         SELECT (YEAR('2011-02-29T00:00:00Z'^^xsd:dateTime) AS ?y) WHERE {}",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].contains_key("y"),
        "非法日历 dateTime → YEAR 不绑定: {:?}",
        rows[0]
    );
}

// 覆盖:评审 B-I-2（EXISTS 吞错回归锁——防变异存活）
// EXISTS 内未知函数在 ?x 未绑定 + 空数据集下：运行时求值先遇 unbound 变量
// （值类型错误 → false），未知函数错误被吞——唯有静态预检能报出；
// 若预检被摘除且执行期短路，本用例转红报警
#[test]
fn spq_j_exists_unknown_function_regression() {
    let ds = MemoryDataset::new(1);
    let q = parse_query("ASK { FILTER(EXISTS { FILTER(UNKNOWN_FN(?x)) }) }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let err = execute_query(&ds, &alg).expect_err("EXISTS 内未知函数应报查询级错误");
    assert!(
        matches!(err, rena_sparql::error::QueryError::UnknownFunction(_)),
        "应为 UnknownFunction: {err:?}"
    );
}

// ===========================================================================
// —— 回归锁（实现前即 PASS，非红步；锁定既有值类型错误传播语义防漂移）——
// ===========================================================================

// 覆盖:ADR-J1 分层（值类型错误在 COALESCE 回落下一候选，现行为锁）
#[test]
fn spq_j_coalesce_error_falls_back() {
    let ds = MemoryDataset::new(1);
    let res = run_query(&ds, "SELECT (COALESCE(1/0, 'x', 1/0) AS ?c) WHERE {}");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(tval(term_val(&rows[0], "c")), "x");
}

// 覆盖:ADR-J1 分层（FILTER 值类型错误 → false，行被过滤，现行为锁）
#[test]
fn spq_j_filter_error_treated_false() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/s1", "http://e/p", lit("x"));
    let res = run_query(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER(1/0) }",
    );
    assert!(rows_of(&res).is_empty(), "FILTER 值类型错误 → false → 无行");
}

// 覆盖:ADR-J1 分层（BIND 值类型错误 → 不绑定，行保留，现行为锁）
#[test]
fn spq_j_bind_error_unbound() {
    let ds = MemoryDataset::new(1);
    let res = run_query(&ds, "SELECT ?s WHERE { BIND(1/0 AS ?x) BIND(1 AS ?s) }");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(tval(term_val(&rows[0], "s")), "1");
    assert!(
        !rows[0].contains_key("x"),
        "BIND 错误 → 不绑定: {:?}",
        rows[0]
    );
}

// 覆盖:ADR-J1 分层（聚合中表达式错误 → 该行跳过，现行为锁；eval_agg 7 聚合零改动）
#[test]
fn spq_j_agg_error_skips_row() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/a", "http://e/v", lit_dt("1", XSD_INTEGER));
    insert(&ds, "http://e/b", "http://e/v", lit_dt("2", XSD_INTEGER));
    insert(&ds, "http://e/c", "http://e/w", lit("9")); // 无 :v → ?v 未绑定（错误行跳过）
    let res = run_query(
        &ds,
        "PREFIX : <http://e/> SELECT (SUM(?v) AS ?s) (COUNT(?v) AS ?c) WHERE { ?x :v ?v }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1);
    assert_eq!(tval(term_val(&rows[0], "s")), "3", "错误行不参与聚合");
    assert_eq!(tval(term_val(&rows[0], "c")), "2");
}
