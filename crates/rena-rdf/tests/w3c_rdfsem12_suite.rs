//! 批 T T9（Debt #69 接入，ADR-T9）：W3C RDF 1.2 Semantics 套件 runner（rdf-semantics 29 条）
//!
//! 判定器自含（rena-rdf 不可依赖 rena-owl——依赖方向红线）：
//! - simple：结论图 bnode → 前提图项（含 triple term 内层）回溯映射 + 子集判定；
//!   前提 bnode 经批 T ADR-T5 会话域化天然与结论标签空间不相交（等价 skolem 常量化）。
//! - RDF + recognizedDatatypes：xsd:integer 值等比较（"042"≡"42"）+ rdf:JSON 值空间
//!   （数字按 f64 位级〔-0/+0 相异、双 rounding 实例钉版〕、对象键序无关、数组有序）；
//!   前提含 recognized  datatype 的病态字面量 → 前提不一致 →  vacuous 蕴涵成立。
//! - RDFS：迷你闭包（subClassOf/subPropertyOf 传递 + type 上推 + domain/range +
//!   RDF 1.2 公理两件：rdf:reifies rdfs:range rdfs:Proposition、triple term ⇒ type
//!   rdfs:Proposition——reifies-range/triple-terms-propositions 语义锚）。
//! - 字面量 lang 基标签大小写不敏感（opaque-language-string/opaque-dir-language-string 锚）。
//!
//! mf:include 注记：manifest 声明 `../../rdf11/rdf-mt/manifest.ttl` 未 vendored（钉版包
//! 未含 rdf11-mt）——本 runner 仅跑本地 mf:entries；断言 include 目标缺席留漂移探针
//! （若后续 vendored 则本测试转红，强制补挂传递装载）。

#[allow(dead_code)]
mod runner {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/w3c_runner/mod.rs"
    ));
}

use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use runner::RDF;
use std::collections::HashMap;
use std::path::PathBuf;

#[allow(dead_code)]
const RDFS_NS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const RDF_JSON: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON";

fn sem_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c-rdf12/rdf-semantics")
        .canonicalize()
        .expect("rdf-semantics vendored")
}

fn parse_ttl(path: &PathBuf) -> Vec<Quad> {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{} 读取: {e}", path.display()));
    TurtleStarParser
        .parse(&bytes)
        .collect::<Result<_, _>>()
        .unwrap_or_else(|e| panic!("{} 解析: {e}", path.display()))
}

// ==================== manifest 装载（entailment 条目自定义字段） ====================

struct SemEntry {
    id: String,
    positive: bool,
    action: PathBuf,
    result: Option<PathBuf>,
    regime: String,
    recognized: Vec<String>,
}

fn load_sem_manifest() -> (Vec<SemEntry>, Vec<String>) {
    let mpath = sem_root().join("manifest.ttl");
    let quads = parse_ttl(&mpath);
    let by_s: HashMap<String, Vec<&Quad>> = {
        let mut m: HashMap<String, Vec<&Quad>> = HashMap::new();
        for q in &quads {
            m.entry(term_key(&q.s)).or_default().push(q);
        }
        m
    };
    let mf = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
    // mf:include 目标清单（注记面）
    let mut includes = Vec::new();
    for q in &quads {
        if q.p.0 == format!("{mf}include") {
            // 值为 RDF 列表——walk 收集目标 IRI
            includes.extend(walk_iri_list(&by_s, &q.o));
        }
    }
    // mf:entries 列表
    let head = quads
        .iter()
        .find(|q| q.p.0 == format!("{mf}entries"))
        .expect("mf:entries")
        .o
        .clone();
    let mut items = Vec::new();
    {
        let mut cur = head;
        loop {
            let key = term_key(&cur);
            if key == format!("{RDF}nil") {
                break;
            }
            let props = by_s.get(&key).unwrap_or_else(|| panic!("list node {key}"));
            let first = props
                .iter()
                .find(|q| q.p.0 == format!("{RDF}first"))
                .expect("first")
                .o
                .clone();
            items.push(first);
            match props.iter().find(|q| q.p.0 == format!("{RDF}rest")) {
                Some(r) => cur = r.o.clone(),
                None => break,
            }
        }
    }
    let mut entries = Vec::new();
    for it in items {
        let id = term_key(&it);
        let props = by_s.get(&id).unwrap_or_else(|| panic!("entry {id} props"));
        let ty = props
            .iter()
            .find(|q| q.p.0 == format!("{RDF}type"))
            .map(|q| term_key(&q.o))
            .unwrap_or_default();
        let positive = if ty.ends_with("PositiveEntailmentTest") {
            true
        } else if ty.ends_with("NegativeEntailmentTest") {
            false
        } else {
            panic!("非蕴涵类条目: {id} type={ty}");
        };
        let action = props
            .iter()
            .find(|q| q.p.0 == format!("{mf}action"))
            .map(|q| sem_root().join(term_key(&q.o)))
            .unwrap_or_else(|| panic!("entry {id} no action"));
        // mf:result 可为布尔字面量 false（前提不一致型正例，malformed-literal 锚）
        // —— 仅 NamedNode 形态视作结果文件
        let result = props
            .iter()
            .find(|q| q.p.0 == format!("{mf}result"))
            .and_then(|q| match &q.o {
                Term::NamedNode(n) => Some(sem_root().join(n.0.clone())),
                _ => None,
            });
        let regime = props
            .iter()
            .find(|q| q.p.0 == format!("{mf}entailmentRegime"))
            .map(|q| term_key(&q.o))
            .unwrap_or_else(|| "simple".into());
        let recognized = props
            .iter()
            .find(|q| q.p.0 == format!("{mf}recognizedDatatypes"))
            .map(|q| walk_iri_list(&by_s, &q.o))
            .unwrap_or_default();
        entries.push(SemEntry {
            id,
            positive,
            action,
            result,
            regime,
            recognized,
        });
    }
    (entries, includes)
}

fn term_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => b.clone(),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(_) => "<tt>".into(),
    }
}

fn walk_iri_list(by_s: &HashMap<String, Vec<&Quad>>, head: &Term) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = term_key(head);
    while cur != format!("{RDF}nil") {
        let Some(props) = by_s.get(&cur) else { break };
        if let Some(f) = props.iter().find(|q| q.p.0 == format!("{RDF}first")) {
            out.push(term_key(&f.o));
        }
        match props.iter().find(|q| q.p.0 == format!("{RDF}rest")) {
            Some(r) => cur = term_key(&r.o),
            None => break,
        }
    }
    out
}

// ==================== 字面量值空间（recognizedDatatypes 面） ====================

/// xsd:integer 良构词法 → i128（病态 None）
fn parse_int_lit(lex: &str) -> Option<i128> {
    let t = lex.trim();
    if t.is_empty() {
        return None;
    }
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<i128>().ok()
}

/// rdf:JSON 值树（最小解析器：数字 → f64 位级语义锚；fail-closed 病态 None）
#[derive(Debug, Clone, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    /// f64 位级比较（-0/+0 相异 = json-zero 负例锚；溢出 ±inf 位等 = json-infinity 正例锚）
    Num(u64),
    Str(String),
    Arr(Vec<JsonVal>),
    /// 对象键序无关（json-object-unordered 正例锚）——BTreeMap 键序归一
    Obj(std::collections::BTreeMap<String, JsonVal>),
}

fn parse_json(s: &str) -> Option<JsonVal> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let v = json_value(b, &mut i)?;
    while i < b.len() && (b[i] as char).is_whitespace() {
        i += 1;
    }
    if i != b.len() {
        return None;
    }
    Some(v)
}

fn json_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && (b[*i] as char).is_whitespace() {
        *i += 1;
    }
}

fn json_value(b: &[u8], i: &mut usize) -> Option<JsonVal> {
    json_ws(b, i);
    match *b.get(*i)? {
        b'n' => {
            if b[*i..].starts_with(b"null") {
                *i += 4;
                Some(JsonVal::Null)
            } else {
                None
            }
        }
        b't' => {
            if b[*i..].starts_with(b"true") {
                *i += 4;
                Some(JsonVal::Bool(true))
            } else {
                None
            }
        }
        b'f' => {
            if b[*i..].starts_with(b"false") {
                *i += 5;
                Some(JsonVal::Bool(false))
            } else {
                None
            }
        }
        b'"' => json_string(b, i).map(JsonVal::Str),
        b'[' => {
            *i += 1;
            let mut items = Vec::new();
            json_ws(b, i);
            if *b.get(*i)? == b']' {
                *i += 1;
                return Some(JsonVal::Arr(items));
            }
            loop {
                items.push(json_value(b, i)?);
                json_ws(b, i);
                match *b.get(*i)? {
                    b',' => *i += 1,
                    b']' => {
                        *i += 1;
                        return Some(JsonVal::Arr(items));
                    }
                    _ => return None,
                }
            }
        }
        b'{' => {
            *i += 1;
            let mut map = std::collections::BTreeMap::new();
            json_ws(b, i);
            if *b.get(*i)? == b'}' {
                *i += 1;
                return Some(JsonVal::Obj(map));
            }
            loop {
                json_ws(b, i);
                let k = json_string(b, i)?;
                json_ws(b, i);
                if *b.get(*i)? != b':' {
                    return None;
                }
                *i += 1;
                let v = json_value(b, i)?;
                map.insert(k, v);
                json_ws(b, i);
                match *b.get(*i)? {
                    b',' => *i += 1,
                    b'}' => {
                        *i += 1;
                        return Some(JsonVal::Obj(map));
                    }
                    _ => return None,
                }
            }
        }
        _ => {
            let start = *i;
            while *i < b.len() && matches!(b[*i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                *i += 1;
            }
            let lex = std::str::from_utf8(&b[start..*i]).ok()?;
            if lex.is_empty() {
                return None;
            }
            let f: f64 = lex.parse().ok()?;
            Some(JsonVal::Num(f.to_bits()))
        }
    }
}

fn json_string(b: &[u8], i: &mut usize) -> Option<String> {
    if *b.get(*i)? != b'"' {
        return None;
    }
    *i += 1;
    let mut out = String::new();
    loop {
        match *b.get(*i)? {
            b'"' => {
                *i += 1;
                return Some(out);
            }
            b'\\' => {
                *i += 1;
                match *b.get(*i)? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'/' => out.push('/'),
                    b'u' => {
                        let hex = std::str::from_utf8(b.get(*i + 1..*i + 5)?).ok()?;
                        let cp = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(cp)?);
                        *i += 4;
                    }
                    _ => return None,
                }
                *i += 1;
            }
            c if c < 0x80 => {
                out.push(c as char);
                *i += 1;
            }
            _ => {
                // UTF-8 多字节直通
                let rest = std::str::from_utf8(&b[*i..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                *i += ch.len_utf8();
            }
        }
    }
}

/// recognized datatype 字面量良构性（病态 → 前提不一致判定面）
fn lit_well_typed(l: &Literal, recognized: &[String]) -> Option<bool> {
    let dt = l.datatype.as_ref().map(|d| d.0.as_str())?;
    if !recognized.iter().any(|r| r == dt) {
        return None; // 未识别 datatype 不参与
    }
    Some(match dt {
        XSD_INTEGER => parse_int_lit(&l.lexical).is_some(),
        RDF_JSON => parse_json(&l.lexical).is_some(),
        _ => true,
    })
}

/// recognized 字面量值等（双例均良构前提；病态侧回退结构等）
fn lit_value_eq(a: &Literal, b: &Literal, recognized: &[String]) -> bool {
    let Some(dt) = a.datatype.as_ref().map(|d| d.0.as_str()) else {
        return false;
    };
    if b.datatype.as_ref().map(|d| d.0.as_str()) != Some(dt) {
        return false;
    }
    if !recognized.iter().any(|r| r == dt) {
        return false;
    }
    match dt {
        XSD_INTEGER => match (parse_int_lit(&a.lexical), parse_int_lit(&b.lexical)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
        RDF_JSON => match (parse_json(&a.lexical), parse_json(&b.lexical)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
        _ => false,
    }
}

// ==================== 蕴涵判定器 ====================

/// 项收集（递归 triple term 内层；triple term 自身亦入池作映射目标）
#[allow(dead_code)]
fn collect_terms(t: &Term, pool: &mut Vec<Term>) {
    if let Term::Triple(tt) = t {
        collect_terms(tt.s(), pool);
        pool.push(tt.p_cloned_term());
        collect_terms(tt.o(), pool);
    }
    pool.push(t.clone());
}

#[allow(dead_code)]
trait TripleExt {
    fn p_cloned_term(&self) -> Term;
}
impl TripleExt for std::sync::Arc<rena_rdf::triple_term::TripleTerm> {
    fn p_cloned_term(&self) -> Term {
        Term::NamedNode(self.p.clone())
    }
}

fn term_has_ill_typed(t: &Term, recognized: &[String]) -> bool {
    match t {
        Term::Literal(l) => lit_well_typed(l, recognized) == Some(false),
        Term::Triple(tt) => {
            term_has_ill_typed(tt.s(), recognized) || term_has_ill_typed(tt.o(), recognized)
        }
        _ => false,
    }
}

fn bnodes_of(t: &Term, out: &mut Vec<String>) {
    match t {
        Term::BlankNode(b) => {
            if !out.contains(b) {
                out.push(b.clone());
            }
        }
        Term::Triple(tt) => {
            bnodes_of(tt.s(), out);
            bnodes_of(tt.o(), out);
        }
        _ => {}
    }
}

/// 项匹配（conclusion 项在映射 μ 下 ≡ premise 项；recognized 值等臂）
fn term_match(c: &Term, p: &Term, mu: &HashMap<String, Term>, recognized: &[String]) -> bool {
    match (c, p) {
        (Term::BlankNode(cb), _) => match mu.get(cb) {
            Some(bound) => bound == p,
            None => false, // 未绑定变量由调用方扩展
        },
        (Term::Literal(cl), Term::Literal(pl)) => {
            (cl.lexical == pl.lexical
                && cl.datatype == pl.datatype
                && cl.lang.as_deref().map(str::to_lowercase)
                    == pl.lang.as_deref().map(str::to_lowercase)
                && cl.dir == pl.dir)
                || lit_value_eq(cl, pl, recognized)
        }
        (Term::Triple(ct), Term::Triple(pt)) => {
            tt_match(ct.s(), pt.s(), mu, recognized)
                && ct.p == pt.p
                && tt_match(ct.o(), pt.o(), mu, recognized)
        }
        _ => c == p,
    }
}

/// triple term 内层匹配（bnode 未绑定臂上探给调用方收集）
fn tt_match(c: &Term, p: &Term, mu: &HashMap<String, Term>, recognized: &[String]) -> bool {
    match c {
        Term::BlankNode(cb) if !mu.contains_key(cb) => true, // 占位（由 quad 级统一扩展校验）
        _ => term_match(c, p, mu, recognized),
    }
}

/// 对 quad 级候选做 bnode 扩展一致性校验：结论 bnode 在任意位置（含 tt 内层）
/// 的多次出现须映射同一前提项。返回扩展后的 μ（不一致 None）。
fn try_extend(
    cq: &Quad,
    pq: &Quad,
    mu: &HashMap<String, Term>,
    recognized: &[String],
) -> Option<HashMap<String, Term>> {
    if cq.p != pq.p {
        return None;
    }
    let mut mu2 = mu.clone();
    for (ct, pt) in [(cq.s.clone(), pq.s.clone()), (cq.o.clone(), pq.o.clone())] {
        if !extend_term(&ct, &pt, &mut mu2, recognized) {
            return None;
        }
    }
    Some(mu2)
}

fn extend_term(c: &Term, p: &Term, mu: &mut HashMap<String, Term>, recognized: &[String]) -> bool {
    match c {
        Term::BlankNode(cb) => match mu.get(cb) {
            Some(bound) => bound == p,
            None => {
                mu.insert(cb.clone(), p.clone());
                true
            }
        },
        Term::Literal(cl) => match p {
            Term::Literal(pl) => {
                term_match(c, p, mu, recognized) && {
                    let _ = (cl, pl);
                    true
                }
            }
            _ => false,
        },
        Term::Triple(ct) => match p {
            Term::Triple(pt) => {
                ct.p == pt.p
                    && extend_term(ct.s(), pt.s(), mu, recognized)
                    && extend_term(ct.o(), pt.o(), mu, recognized)
            }
            _ => false,
        },
        _ => c == p,
    }
}

fn entails_subset(premise: &[Quad], conclusion: &[Quad], recognized: &[String]) -> bool {
    // 结论 bnode 全集（递归 tt 内层）皆须映射；回溯深度 = 结论 quad 数
    let mut mu: HashMap<String, Term> = HashMap::new();
    let mut order: Vec<&Quad> = conclusion.iter().collect();
    // 含 bnode 多的 quad 优先（剪枝）
    order.sort_by_key(|q| {
        let mut v = Vec::new();
        bnodes_of(&q.s, &mut v);
        bnodes_of(&q.o, &mut v);
        std::cmp::Reverse(v.len())
    });
    backtrack_entails(premise, &order, 0, &mut mu, recognized)
}

fn backtrack_entails(
    premise: &[Quad],
    concl: &[&Quad],
    i: usize,
    mu: &mut HashMap<String, Term>,
    recognized: &[String],
) -> bool {
    if i == concl.len() {
        return true;
    }
    let cq = concl[i];
    for pq in premise {
        if let Some(mut mu2) = try_extend(cq, pq, mu, recognized) {
            if backtrack_entails(premise, concl, i + 1, &mut mu2, recognized) {
                return true;
            }
        }
    }
    false
}

// ==================== 迷你 RDFS 闭包（rena-rdf 自含——不可依赖 rena-owl 红线） ====================

const RDFS_SUBCLASS: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SUBPROP: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const RDFS_PROPOSITION: &str = "http://www.w3.org/2000/01/rdf-schema#Proposition";

fn mini_rdfs_closure(premise: &[Quad]) -> Vec<Quad> {
    let mut g: Vec<Quad> = premise.to_vec();
    let add = |g: &mut Vec<Quad>, s: Term, p: &str, o: Term| {
        let q = Quad {
            g: None,
            s,
            p: NamedNode(p.to_string()),
            o,
        };
        if !g.contains(&q) {
            g.push(q);
            true
        } else {
            false
        }
    };
    // RDF 1.2 公理两件：
    // ① rdf:reifies rdfs:range rdfs:Proposition（reifies-range 锚）
    add(
        &mut g,
        Term::NamedNode(NamedNode::new(RDF_REIFIES)),
        RDFS_RANGE,
        Term::NamedNode(NamedNode::new(RDFS_PROPOSITION)),
    );
    // ② 每个 triple term ⇒ rdf:type rdfs:Proposition（triple-terms-propositions 锚）
    let tts: Vec<Term> = {
        let mut pool = Vec::new();
        for q in &g {
            for t in [&q.s, &q.o] {
                if let Term::Triple(_) = t {
                    if !pool.contains(t) {
                        pool.push(t.clone());
                    }
                }
            }
        }
        pool
    };
    for tt in tts {
        add(
            &mut g,
            tt,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(RDFS_PROPOSITION)),
        );
    }
    // 传递/上推不动点（图极小；迭代上限护栏）
    for _ in 0..64 {
        let mut changed = false;
        let snap = g.clone();
        // subClassOf 传递 + type 上推
        let subs: Vec<(Term, Term)> = snap
            .iter()
            .filter(|q| q.p.0 == RDFS_SUBCLASS)
            .map(|q| (q.s.clone(), q.o.clone()))
            .collect();
        for (a, b) in &subs {
            for (b2, c) in &subs {
                if b == b2 {
                    let mut gg = std::mem::take(&mut g);
                    changed |= add(&mut gg, a.clone(), RDFS_SUBCLASS, c.clone());
                    g = gg;
                }
            }
        }
        let types: Vec<(Term, Term)> = snap
            .iter()
            .filter(|q| q.p.0 == RDF_TYPE)
            .map(|q| (q.s.clone(), q.o.clone()))
            .collect();
        for (x, a) in &types {
            for (a2, b) in &subs {
                if a == a2 {
                    let mut gg = std::mem::take(&mut g);
                    changed |= add(&mut gg, x.clone(), RDF_TYPE, b.clone());
                    g = gg;
                }
            }
        }
        // subPropertyOf 传递 + 实例上推
        let subp: Vec<(Term, Term)> = snap
            .iter()
            .filter(|q| q.p.0 == RDFS_SUBPROP)
            .map(|q| (q.s.clone(), q.o.clone()))
            .collect();
        for (a, b) in &subp {
            for (b2, c) in &subp {
                if b == b2 {
                    let mut gg = std::mem::take(&mut g);
                    changed |= add(&mut gg, a.clone(), RDFS_SUBPROP, c.clone());
                    g = gg;
                }
            }
        }
        // domain / range
        let domains: Vec<(Term, Term)> = snap
            .iter()
            .filter(|q| q.p.0 == RDFS_DOMAIN)
            .map(|q| (q.s.clone(), q.o.clone()))
            .collect();
        let ranges: Vec<(Term, Term)> = snap
            .iter()
            .filter(|q| q.p.0 == RDFS_RANGE)
            .map(|q| (q.s.clone(), q.o.clone()))
            .collect();
        for q in &snap {
            let ps = Term::NamedNode(q.p.clone());
            for (d, c) in &domains {
                if *d == ps {
                    let mut gg = std::mem::take(&mut g);
                    changed |= add(&mut gg, q.s.clone(), RDF_TYPE, c.clone());
                    g = gg;
                }
            }
            for (r, c) in &ranges {
                if *r == ps {
                    let mut gg = std::mem::take(&mut g);
                    changed |= add(&mut gg, q.o.clone(), RDF_TYPE, c.clone());
                    g = gg;
                }
            }
        }
        if !changed {
            break;
        }
    }
    g
}

// ==================== 判定入口 ====================

fn entails(premise: &[Quad], conclusion: &[Quad], e: &SemEntry) -> bool {
    // 前提不一致（recognized datatype 病态字面量，含 tt 内层）→ vacuous 蕴涵
    let inconsistent = premise.iter().any(|q| {
        term_has_ill_typed(&q.s, &e.recognized) || term_has_ill_typed(&q.o, &e.recognized)
    });
    if inconsistent {
        return true;
    }
    let closed = if e.regime == "RDFS" {
        mini_rdfs_closure(premise)
    } else {
        premise.to_vec()
    };
    entails_subset(&closed, conclusion, &e.recognized)
}

// 覆盖:批 T T9（Debt #69 接入，ADR-T9）——rdf-semantics 29 条全绿锁 +
// mf:include rdf11-mt 未 vendored 漂移探针
#[test]
fn conf12rdf_007_rdfsem12_suite() {
    let (entries, includes) = load_sem_manifest();
    assert_eq!(
        entries.len(),
        29,
        "rdf-semantics 条目数漂移: {}",
        entries.len()
    );
    // mf:include 注记：2026-11 w3c/rdf-tests@3cbb83bd 移除 rdf11/rdf-mt mf:include；
    // 若未来 manifest 重建 mf:include 且目标被 vendored，仍通过此探针显形触发传递装载
    for inc in &includes {
        let target = sem_root().join(inc);
        assert!(
            !target.exists(),
            "mf:include 目标 {inc} 已 vendored——须补传递装载（本断言即漂移探针）"
        );
    }
    let mut fails = Vec::new();
    for e in &entries {
        let premise = parse_ttl(&e.action);
        let holds = match &e.result {
            Some(rp) => {
                let conclusion = parse_ttl(rp);
                entails(&premise, &conclusion, e)
            }
            // 无 result（malformed-literal）：判前提不一致（vacuous 蕴涵唯一正例口径）
            None => premise.iter().any(|q| {
                term_has_ill_typed(&q.s, &e.recognized) || term_has_ill_typed(&q.o, &e.recognized)
            }),
        };
        let pass = holds == e.positive;
        if !pass {
            fails.push(format!(
                "{} [{} regime={} rec={:?}] holds={} expect_positive={}",
                e.id,
                e.action.display(),
                e.regime,
                e.recognized,
                holds,
                e.positive
            ));
        }
    }
    assert!(fails.is_empty(), "rdf-semantics 失败明细: {fails:?}");
}
