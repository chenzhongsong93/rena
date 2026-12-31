//! 钉版本 W3C RDF 1.2 套件 runner（v2 批 P / ADR-P3：Turtle/NT/TriG/N-Quads 1.2 语法面）
//!
//! 基座复用 w3c_runner（manifest dogfooding + isomorphic + 豁免台账），差异：
//! - suite→parser 映射走 1.2 解析器族（TurtleStarParser=1.2 Turtle 等，ADR-P2/P3）；
//! - 全量不采样（评审 I-3：套件 ≤74 条直跑，bnode 回溯规模本族实测 ≤8 远低于上限）；
//! - 硬门禁（立项书 §5：RDF 1.2 语法面正/负条目全绿目标；eval 面同门禁）。
//!
//! 报告产出：`docs/ledger/conformance-rdf-1.2.md`（人读，T6）+ 机读 json（T6）。

#[allow(dead_code)]
mod runner {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/w3c_runner/mod.rs"
    ));
}

use runner::*;
use std::path::PathBuf;

fn rdf12_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c-rdf12")
        .canonicalize()
        .expect("tests/conformance/w3c-rdf12 目录须存在（scripts/vendor 钉版）")
}

fn suite_dir(rel: &str) -> PathBuf {
    rdf12_root().join(rel)
}

/// 1.2 套件全量跑（不采样）：逐 entry 判定，返回 (total, pass, fail, failures)
fn run_full(suite: &str, m: &Manifest, exemptions: &[Exemption]) -> SuiteResult {
    let mut r = SuiteResult {
        full_size: m.entries.len(),
        sampled: m.entries.len(),
        ..Default::default()
    };
    for e in &m.entries {
        r.total += 1;
        let ex_match = exemptions
            .iter()
            .find(|x| x.suite == suite && x.test_id == e.id);
        let outcome = judge12(suite, e);
        let passed = matches!(
            (&e.kind, &outcome),
            (TestKind::PositiveSyntax, Outcome12::ParsedOk)
                | (TestKind::NegativeSyntax, Outcome12::ParseError)
                | (TestKind::NegativeEval, Outcome12::ParseError)
                | (TestKind::Eval, Outcome12::ParsedOkIso(true))
                | (TestKind::PositiveC14n, Outcome12::ParsedOkIso(true))
        );
        if passed {
            r.pass += 1;
        } else if ex_match.is_some() {
            r.exempted += 1;
        } else {
            r.fail += 1;
            r.failures
                .push(format!("{} [{:?}] → {:?}", e.id, e.kind, outcome));
        }
    }
    r
}

#[derive(Debug)]
enum Outcome12 {
    ParsedOk,
    ParsedOkIso(bool),
    ParseError,
}

/// 1.2 判定面：与 1.1 runner 同构，差异 = parser 族 + eval 期望文件亦走 1.2 解析器
fn judge12(suite: &str, e: &Entry) -> Outcome12 {
    let action_bytes = match std::fs::read(&e.action) {
        Ok(b) => b,
        Err(_) => return Outcome12::ParseError,
    };
    let parser: Box<dyn RdfParser> = parser_for(suite);
    let quads = parser
        .parse(&action_bytes)
        .collect::<Result<Vec<Quad>, _>>();
    match (quads, &e.kind) {
        (Ok(_), TestKind::PositiveSyntax) => Outcome12::ParsedOk,
        (Ok(actual), TestKind::PositiveC14n) => match &e.result {
            // 批 U2（ADR-U2-1）：parse → canonical 词法形态生成 → 与 mf:result
            // 文本比对。行尾归一（\r\n→\n）吸收 vendored 文件 Windows CRLF 漂移
            //（text=auto + autocrlf 检出面；canonical 语义行尾 = LF）；
            // 批 T ADR-T5 会话域化标签（`_:b{session}-{local}`）剥前缀复位——
            // 一次解析会话内前缀均匀，剥除是文件内双射（rena-shacl w3c/mod.rs
            // strip_bnode_session 先例同构），c14n 文本比对需裸标签口径
            //（triple-term-02 期望 `_:o1` 原样）。
            Some(result_path) => match std::fs::read_to_string(result_path) {
                Ok(expected) => {
                    let mut actual = actual;
                    strip_c14n_bnode_session(&mut actual);
                    let got = rena_rdf::serializer::canonical::quads_to_canonical_string(&actual)
                        .unwrap();
                    Outcome12::ParsedOkIso(got == expected.replace("\r\n", "\n"))
                }
                Err(_) => Outcome12::ParseError,
            },
            None => {
                // 批 U2（literal_needing_uchar_escaping-02 语义锚）：c14n 套件存在
                // 「result 指向他条目期望文件」形态（02 共享 01 的 -c14n 期望）。
                // 共享 manifest 装载器 group_by_subject 键冲突丢 props 致 result 缺席；
                // c14n 目录命名契约（<action 基名>-c14n.<同扩展>）直接重建——
                // 02 的 result 文件名串与重建结果一致（01-c14n.nt = 01 基名重建），
                // 恰好命中同一文件。文件缺失 → ParseError 红步暴露（fail-closed）。
                let action_path = std::path::Path::new(&e.action);
                let Some(stem) = action_path.file_stem().and_then(|s| s.to_str()) else {
                    return Outcome12::ParseError;
                };
                let ext = action_path
                    .extension()
                    .and_then(|x| x.to_str())
                    .unwrap_or("nt");
                let rebuilt = action_path.with_file_name(format!("{stem}-c14n.{ext}"));
                match std::fs::read_to_string(&rebuilt) {
                    Ok(expected) => {
                        let mut actual = actual;
                        strip_c14n_bnode_session(&mut actual);
                        let got =
                            rena_rdf::serializer::canonical::quads_to_canonical_string(&actual)
                                .unwrap();
                        Outcome12::ParsedOkIso(got == expected.replace("\r\n", "\n"))
                    }
                    Err(_) => Outcome12::ParseError,
                }
            }
        },
        (Ok(actual), TestKind::Eval) => match &e.result {
            Some(result_path) => match load_result_12(result_path) {
                Ok(expected) => {
                    // 批 P：图集合语义——解析流中的重复 quad 先按 canonical 去重再对拍
                    //（turtle12-annotation-07 语义锚：两语句重复断言同三元组）
                    Outcome12::ParsedOkIso(isomorphic(&dedup_quads(actual), &dedup_quads(expected)))
                }
                Err(_) => Outcome12::ParseError,
            },
            None => Outcome12::ParseError,
        },
        (Ok(_), _) => Outcome12::ParsedOk, // 负例解析成功 = 未拒绝（由 run_full 判 false）
        (Err(_), _) => Outcome12::ParseError,
    }
}

/// 图集合语义去重（canonical 串键——与 isomorphic 的归一化口径同源）
fn dedup_quads(qs: Vec<Quad>) -> Vec<Quad> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for q in qs {
        let key = format!("{:?}|{:?}|{:?}|{:?}", q.g, q.s, q.p, q.o);
        if seen.insert(key) {
            out.push(q);
        }
    }
    out
}

/// 批 U2（ADR-U2-1）：c14n 文本比对口径复位——剥批 T ADR-T5 会话前缀
///（rena-shacl src/w3c/mod.rs strip_bnode_session 先例同构，文件内双射）
fn strip_c14n_bnode_session(quads: &mut [Quad]) {
    fn sniff(t: &Term) -> Option<String> {
        match t {
            Term::BlankNode(l) => {
                let rest = l.strip_prefix("_:b")?;
                let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
                if digits > 0 && rest[digits..].starts_with('-') {
                    Some(format!("_:b{}-", &rest[..digits]))
                } else {
                    None
                }
            }
            Term::Triple(tt) => sniff(tt.s()).or_else(|| sniff(tt.o())),
            _ => None,
        }
    }
    fn strip_t(t: &mut Term, prefix: &str) {
        match t {
            Term::BlankNode(l) => {
                if let Some(s) = l.strip_prefix(prefix) {
                    *l = format!("_:{s}");
                }
            }
            Term::Triple(tt) => {
                let mut inner = (**tt).clone();
                strip_t(&mut inner.s, prefix);
                strip_t(&mut inner.o, prefix);
                *tt = std::sync::Arc::new(inner);
            }
            _ => {}
        }
    }
    let mut prefix: Option<String> = None;
    for q in quads.iter() {
        for t in [&q.s, &q.o] {
            if let Some(p) = sniff(t) {
                prefix = Some(p);
                break;
            }
        }
        if prefix.is_some() {
            break;
        }
    }
    let Some(prefix) = prefix else { return };
    for q in quads.iter_mut() {
        strip_t(&mut q.s, &prefix);
        strip_t(&mut q.o, &prefix);
    }
}

/// eval 期望文件（.nt/.nq）按 1.2 解析器装载（`<<( )>>`/dir 标签在期望侧同样需要）
fn load_result_12(path: &str) -> Result<Vec<Quad>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let p: &dyn RdfParser = if path.ends_with(".nq") { &NQ12 } else { &NT12 };
    p.parse(&bytes)
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

// —— 1.2 解析器族（ADR-P2/P3：Turtle-star/NT-star 升级为 RDF 1.2 TR 通路）——

struct Turtle12;
struct Nt12;
struct Trig12;
struct Nq12;
/// 批 T T9（Debt #69）：rdf-xml 1.2 eval 面——RdfXmlParser 已内建 1.2 三族构造
///（annotation/dir/parseType=Triple，ADR-T9），套件直通
struct RdfXml12;
static NT12: Nt12 = Nt12;
static NQ12: Nq12 = Nq12;

fn parser_for(suite: &str) -> Box<dyn RdfParser> {
    match suite {
        "turtle12" => Box::new(Turtle12),
        "ntriples12" => Box::new(Nt12),
        "trig12" => Box::new(Trig12),
        "nquads12" => Box::new(Nq12),
        "rdfxml12" => Box::new(RdfXml12),
        // 批 U2（ADR-U2-1，Debt #67 清偿）：c14n 双树——输入走同一 1.2 解析器族
        "ntriples12-c14n" => Box::new(Nt12),
        "nquads12-c14n" => Box::new(Nq12),
        other => panic!("unknown rdf12 suite: {other}"),
    }
}

// 占位实现（T2~T5 逐面替换为真解析器）——当前全部委托既有 1.1/star 解析器，
// 红步基线实证用；每个 impl 随对应 Task 转正。
impl RdfParser for Turtle12 {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        TurtleStarParser.parse(reader)
    }
    fn format(&self) -> RdfFormat {
        RdfFormat::Turtle
    }
}
impl RdfParser for Nt12 {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        NTriplesStarParser.parse(reader)
    }
    fn format(&self) -> RdfFormat {
        RdfFormat::NTriples
    }
}
impl RdfParser for Trig12 {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        TriGStarParser.parse(reader)
    }
    fn format(&self) -> RdfFormat {
        RdfFormat::TriG
    }
    fn supports_graphs(&self) -> bool {
        true
    }
}
impl RdfParser for Nq12 {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        NQuadsStarParser.parse(reader)
    }
    fn format(&self) -> RdfFormat {
        RdfFormat::NQuads
    }
    fn supports_graphs(&self) -> bool {
        true
    }
}

impl RdfParser for RdfXml12 {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        rena_rdf::parser::rdfxml::RdfXmlParser.parse(reader)
    }
    fn format(&self) -> RdfFormat {
        RdfFormat::RdfXml
    }
}

use rena_rdf::error::RdfError;
use rena_rdf::parser::{
    nquads_star::NQuadsStarParser, ntriples_star::NTriplesStarParser, trig::TriGStarParser,
    turtle_star::TurtleStarParser, RdfFormat, RdfParser,
};
use rena_rdf::term::{Quad, Term};

// —— 套件挂载（T2 起逐面转正；门禁 conf12rdf_gate 在 T6 收口）——

/// 红步基线/转正锁通用入口：跑指定子套件并打印行（fail 明细进 failures）
fn run_and_report(suite: &str, manifest_rel: &str) -> SuiteResult {
    let m = load_manifest(&suite_dir(manifest_rel).join("manifest.ttl")).unwrap();
    run_full(suite, &m, &[])
}

// 覆盖:批 P T2——rdf-turtle 1.2 语法面（w3c/rdf-tests@3cbb83bd：77 条）
#[test]
fn turtle12_syntax_suite() {
    let r = run_and_report("turtle12", "rdf-turtle/syntax");
    assert_eq!(
        (r.total, r.pass),
        (77, 77),
        "turtle12 syntax 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 P T3——rdf-turtle 1.2 eval 面（reifier 展开语义对拍 32 条）
#[test]
fn turtle12_eval_suite() {
    let r = run_and_report("turtle12", "rdf-turtle/eval");
    assert_eq!(
        (r.total, r.pass),
        (32, 32),
        "turtle12 eval 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 P T4——rdf-n-triples 1.2 语法面（w3c/rdf-tests@3cbb83bd：34 条）
#[test]
fn ntriples12_syntax_suite() {
    let r = run_and_report("ntriples12", "rdf-n-triples/syntax");
    assert_eq!(
        (r.total, r.pass),
        (34, 34),
        "ntriples12 syntax 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 P T4——rdf-n-quads 1.2 语法面（w3c/rdf-tests@3cbb83bd：31 条）
#[test]
fn nquads12_syntax_suite() {
    let r = run_and_report("nquads12", "rdf-n-quads/syntax");
    assert_eq!(
        (r.total, r.pass),
        (31, 31),
        "nquads12 syntax 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 P T5——rdf-trig 1.2 语法面（w3c/rdf-tests@3cbb83bd：38 条）+ eval 26
#[test]
fn trig12_syntax_suite() {
    let r = run_and_report("trig12", "rdf-trig/syntax");
    assert_eq!(
        (r.total, r.pass),
        (38, 38),
        "trig12 syntax 须全绿，fail 明细: {:?}",
        r.failures
    );
}

#[test]
fn trig12_eval_suite() {
    let r = run_and_report("trig12", "rdf-trig/eval");
    assert_eq!(
        (r.total, r.pass),
        (26, 26),
        "trig12 eval 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 T T9（Debt #69 接入，ADR-T9）——rdf-xml 1.2 eval 面 31 条
//（dir 6 + tt 8〔含 tt-07/tt-08 负例〕+ an 16 + an-reif-01）
#[test]
fn rdfxml12_eval_suite() {
    let r = run_and_report("rdfxml12", "rdf-xml/eval");
    assert_eq!(
        (r.total, r.pass),
        (31, 31),
        "rdfxml12 eval 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 U2（Debt #67 清偿，ADR-U2-1）——rdf-n-triples 1.2 c14n 面：
// parse → canonical 词法形态生成 → 期望文本比对（41 条活动条目全量不采样——upstream 注释 lantag_with_subtag 一条）
#[test]
fn ntriples12_c14n_suite() {
    let r = run_and_report("ntriples12-c14n", "rdf-n-triples/c14n");
    assert_eq!(
        (r.total, r.pass),
        (41, 41),
        "ntriples12 c14n 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// 覆盖:批 U2（Debt #67 清偿，ADR-U2-1）——rdf-n-quads 1.2 c14n 面（41 条）
#[test]
fn nquads12_c14n_suite() {
    let r = run_and_report("nquads12-c14n", "rdf-n-quads/c14n");
    assert_eq!(
        (r.total, r.pass),
        (41, 41),
        "nquads12 c14n 须全绿，fail 明细: {:?}",
        r.failures
    );
}

// —— 批 P T3/T6：装载阻断解除与数据面就绪探针（转正锁）——

/// 递归收集目录下含指定子串的文件（探针扫描器）
fn scan_files_containing(root: &std::path::Path, ext: &str, needles: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|x| x.to_str()) == Some(ext) {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                if needles.iter().any(|n| text.contains(n)) {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

// 覆盖:批 P T3（v2-A 验收口径②）——SHACL 1.2 装载阻断解除：全部含 `{|` 文件
// 经 1.2 通路解析零错误 + deactivated-003 的 reifies 结构断言（约束级注解展开锚）
#[test]
fn shacl12_annotation_load_probe() {
    let root = rdf12_root()
        .join("../w3c-shacl12")
        .canonicalize()
        .expect("w3c-shacl12 vendored");
    // 口径（批 P 侦察实证 + 批 R T1 复钉回刷 2026-08-18）：套件含 `{|` .ttl = 7
    // （core/misc deactivated-003、message-002、severity-003 + core/property
    // reifierShape-001/002——恰 v2-D 验收面；+ rules/eval2 link-1-data/link-2-data
    // ——批 R 复钉 3a6d832 新增 rules 语料，批次 S 装载依赖）
    let files = scan_files_containing(&root, "ttl", &["{|"]);
    assert_eq!(files.len(), 9, "含 {{| 的 .ttl 文件数漂移: {}", files.len());
    let mut parsed_ok = 0;
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        let quads: Vec<Quad> = TurtleStarParser
            .parse(&bytes)
            .collect::<Result<_, _>>()
            .unwrap_or_else(|e| panic!("{} 装载仍受阻: {e}", f.display()));
        parsed_ok += 1;
        if f.ends_with("deactivated-003.ttl") {
            // reifies 结构锚：存在 _:r rdf:reifies <<(ex:TestShape sh:datatype xsd:boolean)>>
            // 且 _:r sh:deactivated true
            let reifies = quads
                .iter()
                .filter(|q| q.p.0 == format!("{RDF}reifies"))
                .collect::<Vec<_>>();
            assert_eq!(
                reifies.len(),
                2,
                "deactivated-003 须有两条 reifies（datatype + property 注解）"
            );
            let dt_reify = reifies
                .iter()
                .find(|q| matches!(&q.o, Term::Triple(t) if t.p.0.ends_with("shacl#datatype")))
                .expect("datatype 注解的 reifies quad");
            let r = dt_reify.s.clone();
            assert!(
                quads.iter().any(|q| {
                    q.s == r
                        && q.p.0 == "http://www.w3.org/ns/shacl#deactivated"
                        && matches!(&q.o, Term::Literal(l) if l.lexical == "true")
                }),
                "reifier 上须有 sh:deactivated true 注解"
            );
        }
    }
    eprintln!("SHACL 1.2 含 {{| 文件装载全过: {parsed_ok}");
}

// 覆盖:批 P T6（v2-A 验收口径③）——SPARQL 1.2 数据面就绪：套件内含 `{|`/`<<(` 的
// .ttl 数据文件全部可经 1.2 通路解析（查询语法面归批次 Q，不在本探针面）
#[test]
fn sparql12_data_side_readiness_probe() {
    let root = rdf12_root()
        .join("../w3c-sparql12")
        .canonicalize()
        .expect("w3c-sparql12 vendored");
    let files = scan_files_containing(&root, "ttl", &["{|", "<<("]);
    assert!(
        files.len() >= 10,
        "1.2 数据文件数异常（预期 ~11）: {}",
        files.len()
    );
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        let _: Vec<Quad> = TurtleStarParser
            .parse(&bytes)
            .collect::<Result<_, _>>()
            .unwrap_or_else(|e| panic!("{} 数据面解析失败: {e}", f.display()));
    }
    eprintln!("SPARQL 1.2 数据面 .ttl 装载全过: {}", files.len());
}

// —— 批 P T6：硬门禁 + 报告 ——

fn exemptions_path() -> PathBuf {
    rdf12_root()
        .join("../rdf12-exemptions.tsv")
        .canonicalize()
        .expect("tests/conformance/rdf12-exemptions.tsv 须存在")
}

fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

// 覆盖:批 P T6（ADR-P6）——RDF 1.2 豁免台账良构 + 零豁免铁律（fail-closed：
// 非注释行即红；立项书 §5 语法面全绿目标）
#[test]
fn conf12rdf_005_exemptions_zero() {
    let ex = load_exemptions(&exemptions_path()).unwrap();
    assert!(ex.is_empty(), "RDF 1.2 豁免台账须为零豁免，现有: {ex:?}");
    // VERSION 钉版复核（镜像 1.1 conf005：VERSION.txt 含完整 40 位 SHA）
    let v = std::fs::read_to_string(rdf12_root().join("VERSION.txt")).unwrap();
    assert!(v.contains("commit:"), "VERSION.txt 必须记录钉死 commit");
    assert!(
        v.matches(|c: char| c.is_ascii_hexdigit()).count() >= 40,
        "VERSION.txt 须含完整 40 位 SHA"
    );
}

// 覆盖:批 P T6（立项书 §5）——RDF 1.2 六面硬门禁：全量 100%（raw=adj；零豁免）。
// 本地标 #[ignore]（CI conformance job 既有命令 `cargo test --workspace -- --ignored ...`
// 覆盖本门禁，无需改 CI 命令串）；报告产出 docs/ledger/conformance-rdf-1.2.md +
// target/conformance-rdf12.json。
#[test]
#[ignore = "CI 硬门禁：CI 跑 --ignored 触发；本地常规跑由九面子套件测试承担（非 ignored）"]
fn conf12rdf_006_all_suites_gate() {
    // 批 T T9：六面升七面（rdfxml12 eval 入门禁）；
    // 批 U2（ADR-U2-1）：七面升九面（c14n 双树 41+41 入门禁，Debt #67 清偿（upstream 各注释 lantag_with_subtag 一条））
    let suites: [(&str, &str); 9] = [
        ("turtle12", "rdf-turtle/syntax"),
        ("turtle12", "rdf-turtle/eval"),
        ("ntriples12", "rdf-n-triples/syntax"),
        ("nquads12", "rdf-n-quads/syntax"),
        ("trig12", "rdf-trig/syntax"),
        ("trig12", "rdf-trig/eval"),
        ("rdfxml12", "rdf-xml/eval"),
        ("ntriples12-c14n", "rdf-n-triples/c14n"),
        ("nquads12-c14n", "rdf-n-quads/c14n"),
    ];
    let exemptions = load_exemptions(&exemptions_path()).unwrap();
    let mut any_red = false;
    let mut report = String::new();
    report.push_str(
        "# W3C RDF 1.2 conformance 报告（v2 批 P / ADR-P6 硬门禁）

",
    );
    report.push_str(
        "vendored PIN：tests/conformance/w3c-rdf12/VERSION.txt（rdf-tests 3cbb83bd）。
",
    );
    report.push_str(
        "口径：九面全量不采样（评审 I-3）；零豁免铁律（exemptions 非注释行即红）；
",
    );
    report.push_str(
        "语法面 = 正/负条目；eval 面 = Turtle/TriG 1.2 解析 → 与 NT/NQ 1.2 期望图同构对拍；
",
    );
    report.push_str(
        "c14n 面（批 U2）= NT/NQ 1.2 解析 → canonical 词法形态生成 → 期望文本逐字比对（行尾归一）。

",
    );
    report.push_str(
        "| 套件 | total | pass | fail | 豁免 | 门禁 |
|---|---|---|---|---|---|
",
    );
    let mut json = serde_json::json!({});
    for (name, rel) in suites {
        let m = load_manifest(&suite_dir(rel).join("manifest.ttl")).unwrap();
        let r = run_full(name, &m, &exemptions);
        let key = format!("{name}@{}", rel.replace('/', ":"));
        let ok = r.fail == 0 && r.pass == r.total && r.total == r.full_size;
        any_red |= !ok;
        report.push_str(&format!(
            "| {key} | {} | {} | {} | {} | {} |
",
            r.total,
            r.pass,
            r.fail,
            r.exempted,
            if ok { "PASS" } else { "FAIL" }
        ));
        for f in &r.failures {
            report.push_str(&format!(
                "  - FAIL {key}: {f}
"
            ));
        }
        json[key] = serde_json::json!({
            "total": r.total,
            "pass": r.pass,
            "fail": r.fail,
            "exempted": r.exempted,
            "gate": if ok { "PASS" } else { "FAIL" },
            "failures": r.failures,
        });
    }
    // 装载阻断/数据面探针计数登记（T3 探针为转正锁，此处计入报告）
    report.push_str(
        "
## 装载阻断与数据面就绪（探针口径）

",
    );
    report.push_str(
        "- SHACL 1.2 含 `{|` .ttl 9 件解析全过 + deactivated-003 reifies 结构断言（v2-A 验收②）
",
    );
    report.push_str(
        "- SPARQL 1.2 数据面 `{|`/`<<(` .ttl 12 件解析全过（v2-A 验收③；查询面归批次 Q）
",
    );
    report.push_str(
        "- 批次外面（立项书 §1）：c14n 双树 41+41 已挂载入门禁（批 U2 ADR-U2-1，
",
    );
    report.push_str(
        "  Debt #67 清偿）；rdf-xml 1.2 eval 已入门禁（批 T T9）；
",
    );
    report.push_str(
        "  rdf-semantics 29+1 条由 conf12rdf_007 承载（mf:include rdf11-mt 未 vendored 注记）
",
    );

    let ledger_dir = workspace_root().join("docs/ledger");
    let target_dir = workspace_root().join("target");
    std::fs::create_dir_all(&ledger_dir).ok();
    std::fs::create_dir_all(&target_dir).ok();
    std::fs::write(ledger_dir.join("conformance-rdf-1.2.md"), &report).unwrap();
    std::fs::write(
        target_dir.join("conformance-rdf12.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();
    if any_red {
        panic!("RDF 1.2 conformance 门禁有红——见 docs/ledger/conformance-rdf-1.2.md");
    }
    assert!(
        ledger_dir.join("conformance-rdf-1.2.md").exists(),
        "报告须落盘"
    );
}
