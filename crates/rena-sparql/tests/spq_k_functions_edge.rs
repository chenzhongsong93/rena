//! 批 K T3：Debt #58 函数求值边缘两则实证 + 断言落锁（SPQ-102/103，P1-K T3，ADR-K4）
//! （SPQ 重映射注记：原挂 097/098，T4 发现 094~098 与批 D 占用冲突——重映射
//!  099~103，测试设计 §2.2 留说明）
//!
//! ADR-K4 实证先行：① CEIL/FLOOR（及 ABS/ROUND）对 >2^53 xsd:integer 的
//! **带类型标注形态**（`CEIL("9007199254740993"^^xsd:integer)`）实测复核——
//! 台账 #58 原描述「标注形态 unbound、与裸形态不一致」登记于批 J 终审深审观察，
//! 但批 J T1 B-M-6 已把 Int 家族切到 i64 精确通路（math1_int_identity/ABS
//! int_lexical_of 直出，physical.rs eval_function 数值族段），裸形态经 parser
//! 原样词法 + XSD_INTEGER 标注（parser.rs parse_number 段）与标注形态同 Term
//! 同路径 → 预期两形态**均精确**，台账描述失实待回刷；② >i64 超范围形态
//! （i64 精确通路 parse 失败 → 值类型错误 → Extend 不绑定）裸/标注**一致性**
//! 行为锁（BigInt 残余面留 v2 数值塔，台账注记）；③ ENCODE_FOR_URI 长输入
//! 正确性锁（write!+reserve 微优化前后均须绿）。
//!
//! 红绿证据：①② 为实证验证锁（ADR-K4：先实测、以实测为准落断言）——
//! 红步不适用（非行为变更），实证基线 = 本文件落地后首轮运行结果（见下行回填）；
//! ③ 为行为保持重构的正确性锁（优化前后双绿，微优化证据落 lib 代码注释）。
//!
//! 【实证回填——首轮运行 3/3 绿（base：T2 双审修复 commit 1c0dde9）】
//! - ① 标注形态全精确（CEIL/FLOOR/ROUND/ABS/cast string 2^53+1 → 9007199254740993，
//!   负边界 "-9223372036854775807" 同精确），裸/标注同查询逐列相等 →
//!   台账 #58① 原描述「标注形态 unbound」**证伪**（B-M-6 后已闭合）；
//! - ② >i64（20 位十进制）裸/标注四函数**一致 unbound**（行保留、变量不绑定）——
//!   一致性成立；精确求值属 BigInt 残余面，留 v2 数值塔（台账 #58 描述回刷）；
//! - ③ 长输入（2000 段混合 unreserved/保留字符/多字节 UTF-8）百分号解码
//!   往返恒等 + unreserved 直通锚全绿。
//!
//! 批 M 回刷（2026-08-14，Debt #60 清偿）：spq_k_typed_vs_bare_consistent 按
//! ADR-M4 改写——>i64（20 位）裸/标注四函数由「一致 unbound」转为「一致精确」
//! （i128 通路，SPQ-109~111 全枚举面见 spq_m_numeric_tower.rs）；>i128（39 位
//! 超界段及 40+ 位）形态回退面保持现状（BigInt 无界塔留债）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；批次 base commit：2ca91c2。
//!
//! 覆盖:测试设计§2.2 SPQ-102（Debt #58①：>2^53/>i64 整数形态——前两条）+
//!      SPQ-103（Debt #58②：ENCODE_FOR_URI 长输入——末条）

use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, Bindings};
use rena_sparql::parser::parse_query;
use rena_storage::MemoryDataset;

/// 查询执行辅助：parse + translate + execute_query，失败即 panic（断言上下文）
fn run_query(ds: &MemoryDataset, query: &str) -> rena_sparql::exec::QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

/// SELECT 行断言辅助
fn rows_of(res: &rena_sparql::exec::QueryResult) -> &[Bindings] {
    match res {
        rena_sparql::exec::QueryResult::Select(rows) => rows,
        _ => panic!("expected Select"),
    }
}

// 覆盖:测试设计§2.2 SPQ-102（Debt #58①：>2^53 带类型标注整数形态精确通路验证锁）
// 实证结论：标注形态与裸形态同 Term 同路径（parser 裸整数原样词法 + XSD_INTEGER
// 标注），B-M-6 i64 精确通路对两形态同生效——CEIL/FLOOR/ROUND/ABS/xsd:string
// 对 2^53+1 全精确（台账 #58① 原描述证伪）；负边界 i64::MIN+1（标注形态词法
// 可直接携带负号，绕开 parser 一元负号脱糖 0-n 面）同精确；结果 datatype 锚
// xsd:integer。
#[test]
fn spq_k_ceil_floor_typed_bigint_literal() {
    let ds = MemoryDataset::new(1);
    let big = "9007199254740993"; // 2^53 + 1（f64 不可精确表示，i64 可精确表示）
    let minp1 = "-9223372036854775807"; // i64::MIN + 1
    let res = run_query(
        &ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             SELECT (CEIL(\"{big}\"^^xsd:integer) AS ?ct) (CEIL({big}) AS ?cb) \
             (FLOOR(\"{big}\"^^xsd:integer) AS ?ft) (FLOOR({big}) AS ?fb) \
             (ROUND(\"{big}\"^^xsd:integer) AS ?rt) (ABS(\"{big}\"^^xsd:integer) AS ?at) \
             (xsd:string(\"{big}\"^^xsd:integer) AS ?st) \
             (CEIL(\"{minp1}\"^^xsd:integer) AS ?cmin) (FLOOR(\"{minp1}\"^^xsd:integer) AS ?fmin) \
             WHERE {{}}"
        ),
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "单位解一行: {rows:?}");
    let r = &rows[0];
    // 标注形态全精确（台账 #58① 原描述「unbound」证伪的核心断言）
    for v in ["ct", "ft", "rt", "at", "st"] {
        let t = r
            .get(v)
            .unwrap_or_else(|| panic!("{v} 须绑定（标注形态精确通路）: {r:?}"));
        let lex = match t {
            rena_rdf::term::Term::Literal(l) => l.lexical.as_str(),
            other => panic!("{v} 须为字面量: {other:?}"),
        };
        assert_eq!(lex, big, "{v} 标注形态须精确保值");
    }
    // 整型函数结果 datatype 锚 xsd:integer
    for v in ["ct", "ft", "rt", "at"] {
        assert!(
            matches!(r.get(v), Some(rena_rdf::term::Term::Literal(l))
                if l.datatype.as_ref().map(|d| d.0.as_str())
                    == Some("http://www.w3.org/2001/XMLSchema#integer")),
            "{v} datatype 须为 xsd:integer: {:?}",
            r.get(v)
        );
    }
    // 裸/标注同查询逐列相等（同 Term 同路径一致性锚）
    assert_eq!(r.get("ct"), r.get("cb"), "CEIL 裸/标注一致");
    assert_eq!(r.get("ft"), r.get("fb"), "FLOOR 裸/标注一致");
    // 负边界标注形态精确（i64::MIN+1，词法直接携带负号）
    for v in ["cmin", "fmin"] {
        let lex = match r.get(v) {
            Some(rena_rdf::term::Term::Literal(l)) => l.lexical.as_str(),
            other => panic!("{v} 须绑定为字面量: {other:?}"),
        };
        assert_eq!(lex, minp1, "{v} 负边界标注形态须精确");
    }
}

// 覆盖:测试设计§2.2 SPQ-102（Debt #58① 残余面：>i64 形态裸/标注一致性行为锁）
// 实证结论：>i64（20 位十进制 ≈1e20）超 i64 精确通路（int_lexical_of parse 失败
// → 值类型错误 → Extend 不绑定、行保留）——裸/标注四函数**一致 unbound**；
// 精确求值属 BigInt 残余面，留 v2 数值塔（台账 #58 描述回刷：区分 B-M-6 已闭合
// 的 ≤i64 面 vs >i64 残余面）——批 M（2026-08-14）：>i64 ~ i128 区间经 i128 通路
// 精确（本锁已按 ADR-M4 改写为一致精确），>i128 残余转 Debt #64。边界注（批 M
// 起失效面收窄：负向 >i64 裸形态 19~39 位已转精确，仅 >i128 负向裸形态仍饱和）：
// 负向 >i64 裸形态经一元负号脱糖 `0 - n`
// 走 f64 饱和通路（num_term trunc as i64 饱和 i64::MIN），与标注负形态路径不同，
// 属脱糖面既有已知差异（spq_j_functions.rs spq_j_bigint_precision 头注已留档，
// T3 双审修复 A-M：原引「spq_j_bigint_precision 头注」函数名误作文件名），
// 不在本一致性锁范围。
#[test]
fn spq_k_typed_vs_bare_consistent() {
    let ds = MemoryDataset::new(1);
    let huge = "99999999999999999999"; // 20 位十进制 > i64::MAX（9223372036854775807）
    let res = run_query(
        &ds,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             SELECT (CEIL(\"{huge}\"^^xsd:integer) AS ?ct) (CEIL({huge}) AS ?cb) \
             (FLOOR(\"{huge}\"^^xsd:integer) AS ?ft) (FLOOR({huge}) AS ?fb) \
             (ROUND(\"{huge}\"^^xsd:integer) AS ?rt) (ABS(\"{huge}\"^^xsd:integer) AS ?at) \
             WHERE {{}}"
        ),
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "值类型错误不吞行（单位解保留）: {rows:?}");
    let r = &rows[0];
    // 批 M（Debt #60 清偿，ADR-M4 改写）：>i64 两形态一致**精确**（i128 通路）
    // ——裸/标注逐列相等断言保留，期望值 unbound → 精确词法直出
    for v in ["ct", "cb", "ft", "fb", "rt", "at"] {
        match r.get(v) {
            Some(rena_rdf::term::Term::Literal(l)) => {
                assert_eq!(l.lexical, huge, ">i64 形态 {v} 一致精确（i128 通路）");
                assert_eq!(
                    l.datatype.as_ref().map(|d| d.0.as_str()),
                    Some("http://www.w3.org/2001/XMLSchema#integer"),
                    "{v} datatype"
                );
            }
            other => panic!(">i64 形态 {v} 应精确绑定，实际 {other:?}"),
        }
    }
}

// 覆盖:测试设计§2.2 SPQ-103（Debt #58②：ENCODE_FOR_URI 长输入正确性锁）
// 行为保持重构（逐字节 format! → write!+reserve）前后双绿锚：长输入（2000 段
// 混合 unreserved/保留字符/多字节 UTF-8）百分号解码往返恒等（独立 oracle——
// 测试内解码器与被测编码器无共享代码）+ unreserved 直通小锚 + 输出字符集合法锚。
#[test]
fn spq_k_encode_for_uri_long_input() {
    let ds = MemoryDataset::new(1);
    // 小段锚：unreserved（A-Za-z0-9-_.~）直通不编码、保留字符与空格百分号编码
    let res = run_query(&ds, "SELECT (ENCODE_FOR_URI('aZ09-_.~ /%') AS ?e) WHERE {}");
    let rows = rows_of(&res);
    let small = match rows[0].get("e") {
        Some(rena_rdf::term::Term::Literal(l)) => l.lexical.as_str(),
        other => panic!("e 须绑定为字面量: {other:?}"),
    };
    assert_eq!(
        small, "aZ09-_.~%20%2F%25",
        "unreserved 直通 + 保留字符编码锚"
    );

    // 长输入：模式段避开引号/反斜杠（查询文本嵌入约束），重复 2000 段
    let seg = "aZ09-_.~ /%+&=;:@?,#日本語";
    let input = seg.repeat(2000);
    let res = run_query(
        &ds,
        &format!("SELECT (ENCODE_FOR_URI('{input}') AS ?e) WHERE {{}}"),
    );
    let rows = rows_of(&res);
    let encoded = match rows[0].get("e") {
        Some(rena_rdf::term::Term::Literal(l)) => l.lexical.clone(),
        other => panic!("e 须绑定为字面量: {other:?}"),
    };
    // 输出字符集合法锚：仅 unreserved + '%' + 十六进制位
    assert!(
        encoded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%')),
        "编码输出字符集须合法"
    );
    // 独立 oracle：百分号解码往返恒等
    assert_eq!(
        percent_decode(&encoded),
        input,
        "长输入编码→解码往返须恒等（{}/{} 字节）",
        encoded.len(),
        input.len()
    );
}

/// 测试内独立百分号解码器（与被测编码路径零共享，往返 oracle）
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).expect("hex 两位");
            out.push(u8::from_str_radix(hex, 16).expect("合法 hex"));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("解码结果须为合法 UTF-8")
}
