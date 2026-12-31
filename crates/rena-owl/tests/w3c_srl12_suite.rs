//! conf_srl12 套件锁（批 S T2 起，ADR-S1）——W3C SPARQL 1.2 RL（srlt:）runner
//!
//! **计分 367/367**：syntax 212（conf_003）+ wellformed 59（conf_006）+
//! stratification 21（conf_007）+ eval 75（eval 66 + eval2 4 + examples 5，conf_008）。
//! 披露报告：conf_srl12_005（#[ignore]，写 target/conformance-srl12.json）。
//! **停线门禁**（批 S2 T8，ADR-S2-7）：raw ≥ 95.0% + 豁免 == 0——conf_srl12_009
//! （#[ignore]，CI `--ignored` 硬门禁 panic 阻断）+ conf_srl12_010（非 ignore
//! 变异锁钉 compute_gate_srl12 边界；判定单源 = rena_owl::srl::compute_gate_srl12）。
//!
//! 套件 PIN：tests/conformance/w3c-shacl12/VERSION.txt = b59a977a336fd7e99a1312318923fc2ceaca7ba8（conf_002 锚）。

use rena_owl::engine::MaterializeLimits;
use rena_owl::srl::{check_wellformed, compute_gate_srl12, parse_ruleset, stratify_ruleset, Gate};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const SRT: &str = "http://www.w3.org/ns/sparql-rl-tests#";
const PIN: &str = "b59a977a336fd7e99a1312318923fc2ceaca7ba8";

fn suite_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c-shacl12/tests/sparql-rl")
}

// ================= manifest 装载（mf:include 两形态 + mf:entries rdf:List） =================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SrtKind {
    PositiveSyntax,
    NegativeSyntax,
    Eval,
    PositiveStratification,
    NegativeStratification,
    PositiveWellFormedness,
    NegativeWellFormedness,
}

#[derive(Debug)]
struct SrtEntry {
    id: String,
    kind: SrtKind,
    /// 语法/良构/分层面：.srl 文件绝对路径；eval 面：ruleset 文件路径
    action_srl: PathBuf,
    /// eval 面：srt:data 数据文件（批 S2 T5 扩面；非 eval 恒 None）
    data: Option<PathBuf>,
    /// eval 面：mf:result 期望结果文件（批 S2 T5 扩面；非 eval 恒 None）
    result: Option<PathBuf>,
}

fn parse_ttl(path: &Path) -> Vec<Quad> {
    let bytes =
        std::fs::read(path).unwrap_or_else(|e| panic!("读文件失败 {}: {e}", path.display()));
    TurtleStarParser
        .parse(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|e| panic!("Turtle 解析失败 {}: {e}", path.display()))
}

fn nn(iri: &str) -> NamedNode {
    NamedNode(iri.to_string())
}

fn term_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => format!("i:{}", n.0),
        Term::BlankNode(b) => format!("b:{b}"),
        Term::Literal(l) => format!("l:{}^{:?}", l.lexical, l.datatype),
        Term::Triple(_) => "t:triple".to_string(),
    }
}

/// rdf:List 展开（first/rest 链；Nil 终结）
fn expand_list(head: &Term, by_subject: &HashMap<String, Vec<Quad>>) -> Vec<Term> {
    let mut out = Vec::new();
    let mut cur = head.clone();
    loop {
        if let Term::NamedNode(n) = &cur {
            if n.0 == format!("{RDF}nil") {
                return out;
            }
        }
        let qs = by_subject
            .get(&term_key(&cur))
            .unwrap_or_else(|| panic!("rdf:List 节点缺失: {}", term_key(&cur)));
        let first = qs
            .iter()
            .find(|q| q.p.0 == format!("{RDF}first"))
            .unwrap_or_else(|| panic!("rdf:List 缺 first: {}", term_key(&cur)));
        out.push(first.o.clone());
        let rest = qs
            .iter()
            .find(|q| q.p.0 == format!("{RDF}rest"))
            .unwrap_or_else(|| panic!("rdf:List 缺 rest: {}", term_key(&cur)));
        cur = rest.o.clone();
    }
}

fn kind_of(ty_iri: &str) -> Option<SrtKind> {
    match ty_iri {
        t if t == format!("{SRT}RulesPositiveSyntaxTest") => Some(SrtKind::PositiveSyntax),
        t if t == format!("{SRT}RulesNegativeSyntaxTest") => Some(SrtKind::NegativeSyntax),
        t if t == format!("{SRT}RulesEvalTest") => Some(SrtKind::Eval),
        t if t == format!("{SRT}RulesPositiveStratificationTest") => {
            Some(SrtKind::PositiveStratification)
        }
        t if t == format!("{SRT}RulesNegativeStratificationTest") => {
            Some(SrtKind::NegativeStratification)
        }
        t if t == format!("{SRT}RulesPositiveWellFormednessTest") => {
            Some(SrtKind::PositiveWellFormedness)
        }
        t if t == format!("{SRT}RulesNegativeWellFormednessTest") => {
            Some(SrtKind::NegativeWellFormedness)
        }
        _ => None,
    }
}

/// 递归 walk（root manifest-sparql-rl.ttl → mf:include 六面；条目以 mf:entries 列表为准——
/// 带 srlt: 类型但不在 entries 者为僵尸条目不计装载）
fn load_entries(root: &Path) -> (Vec<SrtEntry>, usize) {
    let mut out = Vec::new();
    let mut zombies = 0usize;
    walk(&root.join("manifest-sparql-rl.ttl"), &mut out, &mut zombies);
    (out, zombies)
}

fn walk(manifest: &Path, out: &mut Vec<SrtEntry>, zombies: &mut usize) {
    let quads = parse_ttl(manifest);
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in &quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let doc = term_key(&quads[0].s); // <> 自指节点（首 quad 主语即文档自身）
    let dir = manifest.parent().unwrap().to_path_buf();

    // mf:include（直接 IRI 或 rdf:List 两形态）
    let include_objs: Vec<Term> = quads
        .iter()
        .filter(|q| q.p.0 == format!("{MF}include"))
        .map(|q| q.o.clone())
        .collect();
    for obj in include_objs {
        let items = match &obj {
            Term::NamedNode(n) => vec![Term::NamedNode(n.clone())],
            Term::BlankNode(_) => expand_list(&obj, &by_subject),
            other => panic!("mf:include 宾语形态异常: {}", term_key(other)),
        };
        for it in items {
            let Term::NamedNode(n) = it else {
                panic!("mf:include 成员须为 IRI")
            };
            walk(&dir.join(&n.0), out, zombies);
        }
    }

    // mf:entries（rdf:List；叶 manifest 才有）
    let Some(entries_head) = by_subject
        .get(&doc)
        .and_then(|qs| qs.iter().find(|q| q.p.0 == format!("{MF}entries")))
        .map(|q| q.o.clone())
    else {
        return;
    };
    let mounted: Vec<String> = expand_list(&entries_head, &by_subject)
        .iter()
        .map(term_key)
        .collect();

    // 本 manifest 内全部 srt: 类型条目（含僵尸）
    let ty = nn(&format!("{RDF}type"));
    let mut typed: Vec<(String, &Vec<Quad>)> = by_subject
        .iter()
        .filter(|(k, qs)| qs.iter().any(|q| q.p == ty && kind_of_iri(&q.o).is_some()) && **k != doc)
        .map(|(k, qs)| (k.clone(), qs))
        .collect();
    typed.sort_by(|a, b| a.0.cmp(&b.0));
    for (subj_key, qs) in typed {
        if !mounted.contains(&subj_key) {
            *zombies += 1;
            continue;
        }
        let kind = qs
            .iter()
            .find(|q| q.p == ty)
            .and_then(|q| kind_of_iri(&q.o))
            .unwrap();
        let action = qs
            .iter()
            .find(|q| q.p.0 == format!("{MF}action"))
            .unwrap_or_else(|| panic!("{subj_key} 缺 mf:action"));
        let mut data = None;
        let action_srl = match &action.o {
            Term::NamedNode(n) => dir.join(&n.0),
            Term::BlankNode(_) => {
                // eval 面：action bnode 内 srt:ruleset 指向 .srl（+ srt:data 数据文件）
                let aqs = by_subject
                    .get(&term_key(&action.o))
                    .unwrap_or_else(|| panic!("{subj_key} action bnode 缺失"));
                let ruleset = aqs
                    .iter()
                    .find(|q| q.p.0 == format!("{SRT}ruleset"))
                    .unwrap_or_else(|| panic!("{subj_key} action 缺 srt:ruleset"));
                let Term::NamedNode(n) = &ruleset.o else {
                    panic!("srt:ruleset 须为 IRI")
                };
                if let Some(d) = aqs.iter().find(|q| q.p.0 == format!("{SRT}data")) {
                    let Term::NamedNode(dn) = &d.o else {
                        panic!("{subj_key} srt:data 须为 IRI")
                    };
                    data = Some(dir.join(&dn.0));
                }
                dir.join(&n.0)
            }
            other => panic!("mf:action 形态异常: {}", term_key(other)),
        };
        // eval 面：mf:result 期望结果文件
        let result = qs
            .iter()
            .find(|q| q.p.0 == format!("{MF}result"))
            .map(|r| match &r.o {
                Term::NamedNode(n) => dir.join(&n.0),
                other => panic!("{subj_key} mf:result 形态异常: {}", term_key(other)),
            });
        let Term::NamedNode(subj_n) = quads
            .iter()
            .find(|q| term_key(&q.s) == subj_key)
            .map(|q| q.s.clone())
            .unwrap()
        else {
            panic!()
        };
        out.push(SrtEntry {
            id: format!(
                "{}#{}",
                dir.file_name().unwrap().to_string_lossy(),
                subj_n.0.rsplit('/').next().unwrap_or(&subj_n.0)
            ),
            kind,
            action_srl,
            data,
            result,
        });
    }
}

fn kind_of_iri(t: &Term) -> Option<SrtKind> {
    match t {
        Term::NamedNode(n) => kind_of(&n.0),
        _ => None,
    }
}

// ================= 计分 =================

struct Tally {
    pass: usize,
    fail: Vec<String>,
}

fn run_syntax(entries: &[&SrtEntry]) -> Tally {
    let mut t = Tally {
        pass: 0,
        fail: vec![],
    };
    for e in entries {
        let text = std::fs::read_to_string(&e.action_srl)
            .unwrap_or_else(|er| panic!("读 .srl 失败 {}: {er}", e.action_srl.display()));
        let ok = match e.kind {
            SrtKind::PositiveSyntax => parse_ruleset(&text).is_ok(),
            SrtKind::NegativeSyntax => parse_ruleset(&text).is_err(),
            _ => unreachable!(),
        };
        if ok {
            t.pass += 1;
        } else {
            t.fail.push(format!(
                "{}（{}）",
                e.id,
                match e.kind {
                    SrtKind::PositiveSyntax => "正语法未通过",
                    SrtKind::NegativeSyntax => "负语法未拒绝",
                    _ => unreachable!(),
                }
            ));
        }
    }
    t
}

fn count_kind(entries: &[SrtEntry], kinds: &[SrtKind]) -> usize {
    entries.iter().filter(|e| kinds.contains(&e.kind)).count()
}

/// 计分面聚合（批 S2 T8：conf_005 披露报告与 conf_009 停线门禁**单源**——
/// 防双口径漂移）：返回 (scored, pass, fails)，四面并桶（syntax + wellformed +
/// stratification + eval）
fn scored_tally(entries: &[SrtEntry]) -> (usize, usize, Vec<String>) {
    let syntax: Vec<&SrtEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, SrtKind::PositiveSyntax | SrtKind::NegativeSyntax))
        .collect();
    let tally = run_syntax(&syntax);
    let strat = count_kind(
        entries,
        &[
            SrtKind::PositiveStratification,
            SrtKind::NegativeStratification,
        ],
    );
    let well = count_kind(
        entries,
        &[
            SrtKind::PositiveWellFormedness,
            SrtKind::NegativeWellFormedness,
        ],
    );
    let eval_entries: Vec<&SrtEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, SrtKind::Eval))
        .collect();
    let eval_tally = run_eval(&eval_entries);
    // 批 S2 T5 起计分面 = syntax 144 + wellformed 8 + stratification 10 + eval 43 = 205
    let scored = syntax.len() + well + strat + eval_entries.len();
    let mut fails = tally.fail.clone();
    fails.extend(eval_tally.fail.iter().cloned());
    for e in entries {
        let text = match std::fs::read_to_string(&e.action_srl) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let rs = match parse_ruleset(&text) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let failed = match e.kind {
            SrtKind::PositiveWellFormedness => check_wellformed(&rs).is_err(),
            SrtKind::NegativeWellFormedness => check_wellformed(&rs).is_ok(),
            SrtKind::PositiveStratification => stratify_ruleset(&rs).is_err(),
            SrtKind::NegativeStratification => stratify_ruleset(&rs).is_ok(),
            _ => false,
        };
        if failed {
            fails.push(e.id.clone());
        }
    }
    (scored, scored - fails.len(), fails)
}

// ================= eval 面（批 S2 T5：srt:RulesEvalTest 转计分） =================

/// 测试桥（ADR-S2-2 tests 桥）：eval_srl_fn 单源直达
struct SparqlBridge(rena_storage::memory::MemoryGraph);

impl rena_owl::srl::SrlFnEvaluator for SparqlBridge {
    fn eval_fn(
        &self,
        name: &str,
        args: Vec<Option<Term>>,
    ) -> Result<Option<Term>, rena_owl::error::ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args).map_err(|e| {
            rena_owl::error::ReasonerError::Unsupported(format!("委托层静态错穿透：{e}"))
        })
    }
}

fn graph_of(path: &Path) -> rena_owl::srl::SrlGraph {
    let mut g = rena_owl::srl::SrlGraph::default();
    for q in parse_ttl(path) {
        assert!(q.g.is_none(), "{} 含命名图（SRL 单图语义）", path.display());
        g.insert((q.s, q.p, q.o));
    }
    g
}

/// bnode 同构图比对（W3C RDF 图比较口径：ground 三元组项等 + bnode 双射回溯——
/// eval-bnodes 族结果含 `_:b0` 等标签，与求值产出 `_srl:h{n}` 仅名异）
fn graphs_iso(actual: &rena_owl::srl::SrlGraph, expected: &rena_owl::srl::SrlGraph) -> bool {
    use std::collections::{HashMap, HashSet};
    fn bnodes_of(t: &rena_owl::srl::SrlTriple, out: &mut HashSet<String>) {
        fn walk(t: &Term, out: &mut HashSet<String>) {
            match t {
                Term::BlankNode(b) => {
                    out.insert(b.clone());
                }
                Term::Triple(tt) => {
                    walk(&tt.s, out);
                    walk(&tt.o, out);
                }
                _ => {}
            }
        }
        walk(&t.0, out);
        walk(&t.2, out);
    }
    let a: HashSet<_> = actual.iter().cloned().collect();
    let b: HashSet<_> = expected.iter().cloned().collect();
    if a.len() != b.len() {
        return false;
    }
    if a == b {
        return true;
    }
    let mut ba = HashSet::new();
    let mut bb = HashSet::new();
    a.iter().for_each(|t| bnodes_of(t, &mut ba));
    b.iter().for_each(|t| bnodes_of(t, &mut bb));
    if ba.len() != bb.len() {
        return false;
    }
    // ground 三元组（无 bnode）两侧恰等
    let ground = |g: &HashSet<rena_owl::srl::SrlTriple>| {
        g.iter()
            .filter(|t| {
                let mut s = HashSet::new();
                bnodes_of(t, &mut s);
                s.is_empty()
            })
            .cloned()
            .collect::<HashSet<_>>()
    };
    if ground(&a) != ground(&b) {
        return false;
    }
    // 回溯：bb 序表 → 逐员指派未用 ba 标签，全映射后代入须 = a
    let bbn: Vec<String> = bb.iter().cloned().collect();
    let ban: Vec<String> = ba.iter().cloned().collect();
    fn subst(
        t: &rena_owl::srl::SrlTriple,
        m: &HashMap<String, String>,
    ) -> rena_owl::srl::SrlTriple {
        fn w(t: &Term, m: &HashMap<String, String>) -> Term {
            match t {
                Term::BlankNode(l) => m
                    .get(l)
                    .map(|n| Term::BlankNode(n.clone()))
                    .unwrap_or_else(|| t.clone()),
                Term::Triple(tt) => Term::Triple(std::sync::Arc::new(
                    rena_rdf::triple_term::TripleTerm::new(w(&tt.s, m), tt.p.clone(), w(&tt.o, m)),
                )),
                _ => t.clone(),
            }
        }
        (w(&t.0, m), t.1.clone(), w(&t.2, m))
    }
    fn bt(
        i: usize,
        bbn: &[String],
        ban: &[String],
        m: &mut HashMap<String, String>,
        used: &mut HashSet<String>,
        a: &HashSet<rena_owl::srl::SrlTriple>,
        b: &HashSet<rena_owl::srl::SrlTriple>,
    ) -> bool {
        if i == bbn.len() {
            return b.iter().map(|t| subst(t, m)).collect::<HashSet<_>>() == *a;
        }
        for cand in ban {
            if used.contains(cand) {
                continue;
            }
            m.insert(bbn[i].clone(), cand.clone());
            used.insert(cand.clone());
            // 部分一致性剪枝：b 中仅涉已映射标签的三元组代入后须 ∈ a
            let ok = b.iter().all(|t| {
                let mut s = HashSet::new();
                bnodes_of(t, &mut s);
                if s.iter().all(|l| m.contains_key(l)) {
                    a.contains(&subst(t, m))
                } else {
                    true
                }
            });
            if ok && bt(i + 1, bbn, ban, m, used, a, b) {
                return true;
            }
            m.remove(&bbn[i]);
            used.remove(cand);
        }
        false
    }
    bt(
        0,
        &bbn,
        &ban,
        &mut HashMap::new(),
        &mut HashSet::new(),
        &a,
        &b,
    )
}

/// eval 单条执行：解析 → 良构 → 分层 → 基图装载 → 求值 → GI ≅ mf:result
fn run_one_eval(e: &SrtEntry) -> Result<(), String> {
    use rena_owl::srl::{eval_ruleset, SrlGraph};
    let text = std::fs::read_to_string(&e.action_srl)
        .map_err(|er| format!("读 .srl 失败 {}: {er}", e.action_srl.display()))?;
    let rs = parse_ruleset(&text).map_err(|er| format!("解析失败: {er}"))?;
    check_wellformed(&rs).map_err(|er| format!("良构性拒: {er}"))?;
    let strata = stratify_ruleset(&rs).map_err(|er| format!("分层拒: {er}"))?;
    let base = match &e.data {
        Some(d) => graph_of(d),
        None => SrlGraph::default(),
    };
    let bridge = SparqlBridge(
        MemoryDataset::new(1)
            .default_graph()
            .expect("default_graph"),
    );
    let gi = eval_ruleset(&rs, &strata, &base, &bridge, &MaterializeLimits::default())
        .map_err(|er| format!("求值失败: {er}"))?;
    let result_path = e
        .result
        .as_ref()
        .ok_or_else(|| "缺 mf:result".to_string())?;
    let expected = graph_of(result_path);
    if graphs_iso(&gi, &expected) {
        Ok(())
    } else {
        Err(format!(
            "GI 与期望非同构：\n  实际 {:?}\n  期望 {:?}",
            gi.iter().collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        ))
    }
}

fn run_eval(entries: &[&SrtEntry]) -> Tally {
    let mut t = Tally {
        pass: 0,
        fail: vec![],
    };
    for e in entries {
        match run_one_eval(e) {
            Ok(()) => t.pass += 1,
            Err(m) => t.fail.push(format!("{}（{m}）", e.id)),
        }
    }
    t
}

// ================= 锁 =================

/// 覆盖：conf_srl12_001 挂载计数锁——367 挂载条目（syntax 212 + stratification 21 +
/// wellformed 59 + eval 75 [eval 66 + eval2 4 + examples 5]）+ 僵尸 1 条（eval2 eval-assign-01）
#[test]
fn conf_srl12_001_manifest_counts() {
    let (entries, zombies) = load_entries(&suite_root());
    assert_eq!(entries.len(), 367, "挂载条目总数");
    assert_eq!(zombies, 1, "僵尸条目数（eval2 eval-assign-01 未挂载）");
    assert_eq!(
        count_kind(
            &entries,
            &[SrtKind::PositiveSyntax, SrtKind::NegativeSyntax]
        ),
        212,
        "syntax 面"
    );
    assert_eq!(
        count_kind(
            &entries,
            &[
                SrtKind::PositiveStratification,
                SrtKind::NegativeStratification
            ]
        ),
        21,
        "stratification 面"
    );
    assert_eq!(
        count_kind(
            &entries,
            &[
                SrtKind::PositiveWellFormedness,
                SrtKind::NegativeWellFormedness
            ]
        ),
        59,
        "wellformed 面"
    );
    assert_eq!(count_kind(&entries, &[SrtKind::Eval]), 75, "eval 总面");
    assert_eq!(
        entries.iter().filter(|e| e.id.starts_with("eval#")).count(),
        66,
        "eval 子套件"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.id.starts_with("eval2#"))
            .count(),
        4,
        "eval2 子套件"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.id.starts_with("examples#"))
            .count(),
        5,
        "examples 子套件"
    );
}

/// 覆盖：conf_srl12_002 套件 PIN 锚——VERSION.txt 钉版 commit（防套件漂移静默改义）
#[test]
fn conf_srl12_002_version_pin() {
    let v = std::fs::read_to_string(suite_root().join("../../VERSION.txt")).unwrap();
    assert!(v.contains(PIN), "套件 PIN 漂移：{v}");
}

/// 覆盖：conf_srl12_003 syntax 212 全绿常驻门禁（正 146 解析通过 + 负 66 精确拒绝）
#[test]
fn conf_srl12_003_syntax_all_green() {
    let (entries, _) = load_entries(&suite_root());
    let syntax: Vec<&SrtEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, SrtKind::PositiveSyntax | SrtKind::NegativeSyntax))
        .collect();
    assert_eq!(syntax.len(), 212);
    let tally = run_syntax(&syntax);
    assert!(
        tally.fail.is_empty(),
        "syntax 面失败 {} 条:\n{}",
        tally.fail.len(),
        tally.fail.join("\n")
    );
    assert_eq!(tally.pass, 212);
}

/// 覆盖：conf_srl12_004 eval 75 注册锁（eval 66 + eval2 4 + examples 5）
#[test]
fn conf_srl12_004_defer_flip_register() {
    let (entries, _) = load_entries(&suite_root());
    let eval: Vec<&SrtEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, SrtKind::Eval))
        .collect();
    assert_eq!(
        eval.len(),
        75,
        "eval 面在册 75 = eval 66 + eval2 4 + examples 5"
    );
    for e in &eval {
        assert!(e.data.is_some(), "{} 缺 srlt:data", e.id);
        assert!(e.result.is_some(), "{} 缺 mf:result", e.id);
    }
}

/// 覆盖：conf_srl12_008 eval 75 全绿常驻门禁——全链（解析→良构→分层→求值）+ GI ≅ mf:result
#[test]
fn conf_srl12_008_eval_all_green() {
    let (entries, _) = load_entries(&suite_root());
    let eval: Vec<&SrtEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, SrtKind::Eval))
        .collect();
    assert_eq!(eval.len(), 75, "eval 面 75 条");
    let tally = run_eval(&eval);
    assert!(
        tally.fail.is_empty(),
        "eval 面失败 {} 条:\n{}",
        tally.fail.len(),
        tally.fail.join("\n")
    );
    assert_eq!(tally.pass, 75);
}

/// 覆盖：conf_srl12_006 wellformed 59 全绿常驻门禁（正 26 + 负 33）
#[test]
fn conf_srl12_006_wellformed_all_green() {
    let (entries, _) = load_entries(&suite_root());
    let mut fails = Vec::new();
    let mut n = 0;
    for e in &entries {
        let (expect_ok, is_wf) = match e.kind {
            SrtKind::PositiveWellFormedness => (true, true),
            SrtKind::NegativeWellFormedness => (false, true),
            _ => (false, false),
        };
        if !is_wf {
            continue;
        }
        n += 1;
        let text = std::fs::read_to_string(&e.action_srl).unwrap();
        let rs = parse_ruleset(&text).unwrap_or_else(|er| panic!("{} 语法面须过: {er}", e.id));
        let ok = check_wellformed(&rs).is_ok();
        if ok != expect_ok {
            fails.push(format!(
                "{}（期望 {}）",
                e.id,
                if expect_ok { "良构" } else { "拒" }
            ));
        }
    }
    assert_eq!(n, 59, "wellformed 面 59 条");
    assert!(fails.is_empty(), "wellformed 面失败: {}", fails.join("; "));
}

/// 覆盖：conf_srl12_007 stratification 21 全绿常驻门禁（正 11 + 负 10）
#[test]
fn conf_srl12_007_stratification_all_green() {
    let (entries, _) = load_entries(&suite_root());
    let mut fails = Vec::new();
    let mut n = 0;
    for e in &entries {
        let (expect_ok, is_st) = match e.kind {
            SrtKind::PositiveStratification => (true, true),
            SrtKind::NegativeStratification => (false, true),
            _ => (false, false),
        };
        if !is_st {
            continue;
        }
        n += 1;
        let text = std::fs::read_to_string(&e.action_srl).unwrap();
        let rs = parse_ruleset(&text).unwrap_or_else(|er| panic!("{} 语法面须过: {er}", e.id));
        // 负条目良构前件：失败须特异于分层
        check_wellformed(&rs)
            .unwrap_or_else(|er| panic!("{} 良构前件须过（失败须特异于分层）: {er}", e.id));
        let ok = stratify_ruleset(&rs).is_ok();
        if ok != expect_ok {
            fails.push(format!(
                "{}（期望 {}）",
                e.id,
                if expect_ok { "可分层" } else { "拒" }
            ));
        }
    }
    assert_eq!(n, 21, "stratification 面 21 条");
    assert!(
        fails.is_empty(),
        "stratification 面失败: {}",
        fails.join("; ")
    );
}

fn subsuite_tally(entries: &[SrtEntry], fails: &[String], prefix: &str) -> (usize, usize) {
    let scored = entries.iter().filter(|e| e.id.starts_with(prefix)).count();
    let failed = fails.iter().filter(|id| id.starts_with(prefix)).count();
    (scored, scored.saturating_sub(failed))
}

/// 覆盖：conf_srl12_005 披露报告（#[ignore] 手动跑）——写 target/conformance-srl12.json
#[test]
#[ignore]
fn conf_srl12_005_disclosure_report() {
    let (entries, zombies) = load_entries(&suite_root());
    let (scored, scored_pass, scored_fail) = scored_tally(&entries);
    let (syn_s, syn_p) = subsuite_tally(&entries, &scored_fail, "syntax#");
    let (wf_s, wf_p) = subsuite_tally(&entries, &scored_fail, "wellformed#");
    let (st_s, st_p) = subsuite_tally(&entries, &scored_fail, "stratification#");
    let (ev_s, ev_p) = subsuite_tally(&entries, &scored_fail, "eval#");
    let (ev2_s, ev2_p) = subsuite_tally(&entries, &scored_fail, "eval2#");
    let (ex_s, ex_p) = subsuite_tally(&entries, &scored_fail, "examples#");
    let raw = scored_pass as f64 / scored.max(1) as f64 * 100.0;
    let gate = compute_gate_srl12(raw, 0);
    let verdict = match gate {
        Gate::Pass => "pass",
        Gate::FailRaw => "fail_raw",
        Gate::OverExempt => "over_exempt",
    };
    let json = format!(
        r#"{{
  "suite": "w3c-sparql12-rl-srlt",
  "pin": "{PIN}",
  "mounted": {},
  "zombies": {zombies},
  "scored": {scored},
  "pass": {scored_pass},
  "fail": {},
  "failures": {:?},
  "breakdown": {{
    "syntax": {{ "scored": {syn_s}, "pass": {syn_p} }},
    "wellformed": {{ "scored": {wf_s}, "pass": {wf_p} }},
    "stratification": {{ "scored": {st_s}, "pass": {st_p} }},
    "eval": {{ "scored": {ev_s}, "pass": {ev_p} }},
    "eval2": {{ "scored": {ev2_s}, "pass": {ev2_p} }},
    "examples": {{ "scored": {ex_s}, "pass": {ex_p} }}
  }},
  "deferred": {{}},
  "gate": {{ "raw_pct": {raw:.1}, "threshold_raw_pct": 95.0, "exempted": 0, "verdict": "{verdict}" }}
}}
"#,
        entries.len(),
        scored_fail.len(),
        scored_fail,
    );
    assert!(scored_fail.is_empty(), "计分面失败: {scored_fail:?}");
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/conformance-srl12.json");
    std::fs::write(&out, &json).unwrap_or_else(|e| panic!("写报告失败: {e}"));
    println!("披露报告已写 {}\n{json}", out.display());
}

/// 覆盖：conf_srl12_009 srlt: 停线硬门禁（raw ≥ 95.0% + 豁免 == 0）
#[test]
#[ignore = "CI 硬门禁：CI 跑 --ignored 触发，非 Pass panic 阻断；本地跑避免耗时"]
fn conf_srl12_009_stop_line_gate() {
    let (entries, _) = load_entries(&suite_root());
    let (scored, pass, fails) = scored_tally(&entries);
    let raw = pass as f64 / scored.max(1) as f64 * 100.0;
    let gate = compute_gate_srl12(raw, 0);
    assert!(
        gate.is_pass(),
        "srlt: 停线违例（ADR-S2-7）：raw {raw:.1}%（{pass}/{scored}，阈值 95.0 + 豁免 0）——\
         门禁 {gate:?}，失败: {fails:?}"
    );
}

/// 覆盖：conf_srl12_010 门禁判定变异锁（非 --ignored——常规 CI 必跑）
#[test]
fn conf_srl12_010_gate_compute_mutation_lock() {
    assert_eq!(
        compute_gate_srl12(100.0, 1),
        Gate::OverExempt,
        "豁免 1 条必须 OVER-EXEMPT（零豁免硬线，ADR-S2-7）"
    );
    assert_ne!(
        compute_gate_srl12(100.0, 0),
        Gate::OverExempt,
        "豁免 0 不得 OVER-EXEMPT"
    );
    assert_eq!(
        compute_gate_srl12(94.9, 0),
        Gate::FailRaw,
        "raw 94.9% 必须 FAIL（停线 95.0%）"
    );
    assert_eq!(
        compute_gate_srl12(95.0, 0),
        Gate::Pass,
        "raw 95.0% 恰达阈值须 PASS"
    );
    assert!(compute_gate_srl12(100.0, 0).is_pass());
}
