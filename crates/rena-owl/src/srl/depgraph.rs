//! SPARQL 1.2 RL 依赖图 + 分层（对齐 W3C sparql12-rl WD 2026-11-26）
//!
//! - 依赖边：R1 体三元组模式（正体位 open / NOT 或 GROUP 内 closed；WHERE GROUND 与
//!   NOT GROUND 仅匹配基图 G0 故不产依赖边）匹配 R2 头模板；
//!   R1 含 SET / GROUP 或头含空白节点 → 其全部依赖升格 closed（mergeLabel：closed 覆盖 open）；
//!   若被匹配的 R2 头三元组自身含带变量的 triple term（如 `<<( ?x :p ?y )>>`）→ 该边升格 closed
//!   （防无限嵌套 triple term 递归环——stratification-bad-06/07 锚）。
//! - 匹配：逐位（s/p/o + 注解/reified 三元组）可匹配性——任一侧变量即可匹配；双侧 ground
//!   项等才匹配；模式侧 bnode = 通配（存在量词语义），模板侧 bnode = 每轮 fresh
//!   （仅匹配模式侧变量/通配，永不匹配 ground 项）；TripleTerm 按三位递归结构匹配；
//!   路径谓语 = 成员集合析取。
//! - 分层：stratumMap 松弛（open 边 p→q：s[p] ≥ s[q]；closed 边：s[p] ≥ s[q]+1），
//!   limit = 规则数+1 超界即违例（StratificationError）；层内 run-once（SET/GROUP 赋值体
//!   或 bnode 头）与一般规则二分。

use super::ast::{
    AnnPat, BodyBasicElt, BodyElt, GNode, GroupElt, Path, Pred, ReifierId, SrlRule, SrlRuleSet,
    Verb, RDF_TYPE,
};
use crate::error::ReasonerError;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

/// 分层结果层（once = run-once 规则索引；general = 一般规则索引；索引 = 规则集内序）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stratum {
    pub once: Vec<usize>,
    pub general: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    from: usize,
    to: usize,
    closed: bool,
}

/// 规则集分层（返回层序列升序——低层先求值）
pub fn stratify_ruleset(rs: &SrlRuleSet) -> Result<Vec<Stratum>, ReasonerError> {
    let rules: Vec<&SrlRule> = rs.rules().collect();
    let edges = build_dependency_graph(&rules);
    let n = rules.len();
    let limit = n + 1;
    let mut stratum = vec![0usize; n];
    let mut changed = true;
    while changed {
        changed = false;
        for e in &edges {
            if !e.closed {
                if stratum[e.from] < stratum[e.to] {
                    stratum[e.from] = stratum[e.to];
                    changed = true;
                }
            } else if stratum[e.from] <= stratum[e.to] {
                let next = stratum[e.to] + 1;
                if next > limit {
                    let cycle: Vec<String> = rules
                        .iter()
                        .enumerate()
                        .map(|(i, r)| r.id.clone().unwrap_or_else(|| format!("#{i}")))
                        .collect();
                    return Err(ReasonerError::StratificationError { cycle });
                }
                stratum[e.from] = next;
                changed = true;
            }
        }
    }
    let max_stratum = stratum.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Stratum> = (0..=max_stratum)
        .map(|_| Stratum {
            once: vec![],
            general: vec![],
        })
        .collect();
    for (i, r) in rules.iter().enumerate() {
        if is_run_once(r) {
            layers[stratum[i]].once.push(i);
        } else {
            layers[stratum[i]].general.push(i);
        }
    }
    Ok(layers)
}

/// run-once 判定（规范：体含 SET/GROUP 元素 或 头模板含空白节点）
pub fn is_run_once(rule: &SrlRule) -> bool {
    let has_assign_or_group = rule
        .body
        .iter()
        .any(|e| matches!(e, BodyElt::Assign { .. } | BodyElt::Group { .. }));
    has_assign_or_group || rule.head.iter().any(head_template_has_bnode)
}

fn head_template_has_bnode(t: &super::ast::TmplTriple) -> bool {
    t.s.has_bnode() || t.o.has_bnode() || anns_produce_bnode(&t.anns)
}

/// 注解序列产 bnode 判定（序敏感）：裸 `~` / bnode reifier → fresh；
/// 块**无前置 reifier** → 隐含 fresh reifier；块内容递归。
/// 前置 IRI/变量 reifier 确立后块自身不产 reifier。
fn anns_produce_bnode(anns: &[AnnPat]) -> bool {
    let mut established = false;
    for a in anns {
        match a {
            AnnPat::Reifier(Some(ReifierId::Iri(_))) | AnnPat::Reifier(Some(ReifierId::Var(_))) => {
                established = true;
            }
            AnnPat::Reifier(_) => return true,
            AnnPat::Block(pos) => {
                if !established {
                    return true;
                }
                for po in pos {
                    for (o, anns) in &po.objects {
                        if o.has_bnode() || anns_produce_bnode(anns) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// 依赖图构建（返回边表）
///
/// GROUND 限定模式（`WHERE GROUND` / `NOT GROUND`）仅匹配基图 `G0`，无推导依赖边。
/// `GROUP` 内模式及含 `GROUP`/`SET`/`bnode` 头的规则所有输出依赖升格 `closed`。
/// 匹配到含变量 triple term 的模板三元组时该边亦升格 `closed`（防无限嵌套环）。
fn build_dependency_graph(rules: &[&SrlRule]) -> Vec<Edge> {
    let mut edges: Vec<Edge> = Vec::new();
    for (i, r1) in rules.iter().enumerate() {
        // WHERE GROUND：全体模式仅匹 G0 → 本规则无任何依赖边
        if r1.body_ground_only {
            continue;
        }
        // 体依赖分类：NOT / GROUP 内 closed，正体位 open；SET/GROUP/bnode 头升格 closed
        let r1_run_once = is_run_once(r1);
        let mut body_deps: Vec<(BodyPat, bool)> = Vec::new();
        for elt in &r1.body {
            match elt {
                BodyElt::Not { ground_only, body } => {
                    // NOT GROUND 内层模式仅匹 G0 → 不产依赖边
                    if *ground_only {
                        continue;
                    }
                    for b in body {
                        if let BodyBasicElt::Triples(ts) = b {
                            for t in ts {
                                body_deps.push((BodyPat::from_triple(t), true));
                            }
                        }
                    }
                }
                BodyElt::Group { body, .. } => {
                    for g in body {
                        if let GroupElt::Triples(ts) = g {
                            for t in ts {
                                body_deps.push((BodyPat::from_triple(t), true));
                            }
                        }
                    }
                }
                BodyElt::Triples(ts) => {
                    for t in ts {
                        body_deps.push((BodyPat::from_triple(t), false));
                    }
                }
                BodyElt::Filter(_) | BodyElt::Assign { .. } => {}
            }
        }
        for (pat, in_closed_block) in &body_deps {
            let base_closed = *in_closed_block || r1_run_once;
            for (j, r2) in rules.iter().enumerate() {
                for tmpl in &r2.head {
                    if let Some(matched_var_tt) = pattern_matches_template(pat, tmpl) {
                        push_edge(&mut edges, i, j, base_closed || matched_var_tt);
                    }
                }
            }
        }
    }
    edges
}

fn push_edge(edges: &mut Vec<Edge>, from: usize, to: usize, closed: bool) {
    if let Some(e) = edges.iter_mut().find(|e| e.from == from && e.to == to) {
        e.closed = e.closed || closed; // mergeLabel：closed 覆盖 open
    } else {
        edges.push(Edge { from, to, closed });
    }
}

// ================= 模式/模板可匹配性 =================

/// 体位三元组模式的匹配投影（主三元组 + 注解块/reified 生成的模式三元组）
struct BodyPat {
    triples: Vec<PatTriple>,
}

/// 单三元组模式（s/p/o 三位匹配元 + 模板是否含变量 triple term 标记）
#[derive(Debug, Clone, PartialEq)]
struct PatTriple {
    s: PatTerm,
    p: PatTerm,
    o: PatTerm,
    var_tt: bool,
}

/// 匹配元
#[derive(Debug, Clone, PartialEq)]
enum PatTerm {
    Wild,
    Fresh,
    Ground(String),
    Triple(Box<PatTriple>),
}

impl BodyPat {
    fn from_triple(t: &super::ast::TriplePat) -> Self {
        let s = pat_term(&t.s, Side::Pattern);
        let p = pred_term(&t.pred);
        let o = pat_term(&t.o, Side::Pattern);
        let mut triples = vec![PatTriple {
            s: s.clone(),
            p: p.clone(),
            o: o.clone(),
            var_tt: false,
        }];
        collect_reified_triples(&t.s, Side::Pattern, &mut triples);
        collect_reified_triples(&t.o, Side::Pattern, &mut triples);
        triples.extend(annotation_triples(&t.anns, &s, &p, &o, Side::Pattern));
        Self { triples }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Pattern,
    Template,
}

fn collect_reified_triples(n: &GNode, side: Side, out: &mut Vec<PatTriple>) {
    match n {
        GNode::Collection(ms) => {
            for m in ms {
                collect_reified_triples(m, side, out);
            }
        }
        GNode::BNodePlist(pos) => {
            for po in pos {
                for (o, anns) in &po.objects {
                    collect_reified_triples(o, side, out);
                    let subj = match side {
                        Side::Pattern => PatTerm::Wild,
                        Side::Template => PatTerm::Fresh,
                    };
                    let p = pred_term(&po.pred);
                    let ot = pat_term(o, side);
                    out.extend(annotation_triples(anns, &subj, &p, &ot, side));
                }
            }
        }
        GNode::Reified(r) => {
            collect_reified_triples(&r.s, side, out);
            collect_reified_triples(&r.o, side, out);
            let rid = match &r.reifier {
                None => match side {
                    Side::Pattern => PatTerm::Wild,
                    Side::Template => PatTerm::Fresh,
                },
                Some(ReifierId::Var(_)) => PatTerm::Wild,
                Some(ReifierId::BNode(_)) => match side {
                    Side::Pattern => PatTerm::Wild,
                    Side::Template => PatTerm::Fresh,
                },
                Some(ReifierId::Iri(n)) => PatTerm::Ground(format!("i:{}", n.0)),
            };
            let inner_has_var = {
                let mut vs = Vec::new();
                r.s.collect_vars(&mut vs);
                if let Verb::Var(v) = &r.pred {
                    vs.push(v.clone());
                }
                r.o.collect_vars(&mut vs);
                !vs.is_empty()
            };
            let tt = PatTriple {
                s: pat_term(&r.s, side),
                p: verb_term(&r.pred),
                o: pat_term(&r.o, side),
                var_tt: false,
            };
            out.push(PatTriple {
                s: rid,
                p: PatTerm::Ground(format!("i:{RDF_REIFIES}")),
                o: PatTerm::Triple(Box::new(tt)),
                var_tt: side == Side::Template && inner_has_var,
            });
        }
        _ => {}
    }
}

fn annotation_triples(
    anns: &[AnnPat],
    main_s: &PatTerm,
    main_p: &PatTerm,
    main_o: &PatTerm,
    side: Side,
) -> Vec<PatTriple> {
    let mut out = Vec::new();
    let mut reifier: Option<PatTerm> = None;
    let reifies_pred = PatTerm::Ground(format!("i:{RDF_REIFIES}"));
    let main_has_var = term_has_wild(main_s) || term_has_wild(main_p) || term_has_wild(main_o);
    let main_tt = PatTerm::Triple(Box::new(PatTriple {
        s: main_s.clone(),
        p: main_p.clone(),
        o: main_o.clone(),
        var_tt: false,
    }));
    for a in anns {
        match a {
            AnnPat::Reifier(id) => {
                let r = match id {
                    None => match side {
                        Side::Pattern => PatTerm::Wild,
                        Side::Template => PatTerm::Fresh,
                    },
                    Some(ReifierId::Var(_)) => PatTerm::Wild,
                    Some(ReifierId::BNode(_)) => match side {
                        Side::Pattern => PatTerm::Wild,
                        Side::Template => PatTerm::Fresh,
                    },
                    Some(ReifierId::Iri(n)) => PatTerm::Ground(format!("i:{}", n.0)),
                };
                out.push(PatTriple {
                    s: r.clone(),
                    p: reifies_pred.clone(),
                    o: main_tt.clone(),
                    var_tt: side == Side::Template && main_has_var,
                });
                reifier = Some(r);
            }
            AnnPat::Block(pos) => {
                let subj = match &reifier {
                    Some(r) => r.clone(),
                    None => {
                        let r = match side {
                            Side::Pattern => PatTerm::Wild,
                            Side::Template => PatTerm::Fresh,
                        };
                        out.push(PatTriple {
                            s: r.clone(),
                            p: reifies_pred.clone(),
                            o: main_tt.clone(),
                            var_tt: side == Side::Template && main_has_var,
                        });
                        reifier = Some(r.clone());
                        r
                    }
                };
                for po in pos {
                    let p = pred_term(&po.pred);
                    for (o, sub_anns) in &po.objects {
                        collect_reified_triples(o, side, &mut out);
                        let ot = pat_term(o, side);
                        let sub_var_tt = side == Side::Template && o.has_var_triple_term();
                        out.push(PatTriple {
                            s: subj.clone(),
                            p: p.clone(),
                            o: ot.clone(),
                            var_tt: sub_var_tt,
                        });
                        out.extend(annotation_triples(sub_anns, &subj, &p, &ot, side));
                    }
                }
            }
        }
    }
    out
}

fn term_has_wild(t: &PatTerm) -> bool {
    match t {
        PatTerm::Wild => true,
        PatTerm::Triple(tt) => term_has_wild(&tt.s) || term_has_wild(&tt.p) || term_has_wild(&tt.o),
        PatTerm::Fresh | PatTerm::Ground(_) => false,
    }
}

fn verb_term(v: &Verb) -> PatTerm {
    match v {
        Verb::Var(_) => PatTerm::Wild,
        Verb::Iri(n) => PatTerm::Ground(format!("i:{}", n.0)),
        Verb::A => PatTerm::Ground(format!("i:{RDF_TYPE}")),
    }
}

fn pat_term(n: &GNode, side: Side) -> PatTerm {
    match n {
        GNode::Var(_) => PatTerm::Wild,
        GNode::Iri(x) => PatTerm::Ground(format!("i:{}", x.0)),
        GNode::Literal(l) => PatTerm::Ground(format!(
            "l:{}|{:?}|{:?}|{:?}",
            l.lexical, l.datatype, l.lang, l.dir
        )),
        GNode::BNode(_) => match side {
            Side::Pattern => PatTerm::Wild,
            Side::Template => PatTerm::Fresh,
        },
        GNode::Nil => PatTerm::Ground("nil".into()),
        GNode::TripleTerm(tt) => PatTerm::Triple(Box::new(PatTriple {
            s: pat_term(&tt.s, side),
            p: verb_term(&tt.p),
            o: pat_term(&tt.o, side),
            var_tt: false,
        })),
        GNode::Reified(r) => match &r.reifier {
            None => match side {
                Side::Pattern => PatTerm::Wild,
                Side::Template => PatTerm::Fresh,
            },
            Some(ReifierId::Var(_)) => PatTerm::Wild,
            Some(ReifierId::BNode(_)) => match side {
                Side::Pattern => PatTerm::Wild,
                Side::Template => PatTerm::Fresh,
            },
            Some(ReifierId::Iri(n)) => PatTerm::Ground(format!("i:{}", n.0)),
        },
        // 复合列表/属性列表：含变量/嵌套/bnode即保守可匹配
        GNode::Collection(_) | GNode::BNodePlist(_) => {
            let mut vars = Vec::new();
            n.collect_vars(&mut vars);
            if !vars.is_empty() || n.has_bnode() {
                match side {
                    Side::Pattern => PatTerm::Wild,
                    Side::Template => PatTerm::Fresh,
                }
            } else {
                PatTerm::Ground(format!("c:{n:?}"))
            }
        }
    }
}

fn pred_term(p: &Pred) -> PatTerm {
    match p {
        Pred::Var(_) => PatTerm::Wild,
        Pred::Iri(n) => PatTerm::Ground(format!("i:{}", n.0)),
        Pred::A => PatTerm::Ground(format!("i:{RDF_TYPE}")),
        // 路径 = 成员谓词集合析取——以集合键承载，匹配时按成员展开
        Pred::Path(path) => {
            let mut iris = Vec::new();
            path.collect_iris(&mut iris);
            if matches!(path, Path::A) || path_contains_a(path) {
                iris.push(RDF_TYPE.to_string());
            }
            PatTerm::Ground(format!("path:{iris:?}"))
        }
    }
}

fn path_contains_a(p: &Path) -> bool {
    match p {
        Path::A => true,
        Path::Inverse(inner) => path_contains_a(inner),
        Path::Seq(ps) => ps.iter().any(path_contains_a),
        Path::Iri(_) => false,
    }
}

fn term_matches(pat: &PatTerm, tmpl: &PatTerm) -> bool {
    match (pat, tmpl) {
        (PatTerm::Wild, _) => true,
        (_, PatTerm::Wild) => true,   // 模板侧变量 = 可生成任意项
        (_, PatTerm::Fresh) => false, // 模板 fresh bnode：仅模式侧 Wild 可匹配（首臂已覆）
        (PatTerm::Triple(p), PatTerm::Triple(t)) => {
            term_matches(&p.s, &t.s) && term_matches(&p.p, &t.p) && term_matches(&p.o, &t.o)
        }
        (PatTerm::Triple(_), _) | (_, PatTerm::Triple(_)) => false,
        (PatTerm::Ground(g), PatTerm::Ground(t)) => {
            // 路径键析取：模式侧路径成员含模板谓词即依赖
            if let Some(members) = g.strip_prefix("path:") {
                return members.contains(t.trim_start_matches("i:"));
            }
            g == t
        }
        (PatTerm::Fresh, _) => false, // 模式侧不产生 Fresh
    }
}

/// 若 `pat` 可匹配 `tmpl`，返回 `Some(any_matched_has_var_triple_term)`
fn pattern_matches_template(pat: &BodyPat, tmpl: &super::ast::TmplTriple) -> Option<bool> {
    let ts = pat_term(&tmpl.s, Side::Template);
    let tp = pred_term(&tmpl.pred);
    let to = pat_term(&tmpl.o, Side::Template);
    let mut tmpl_triples = vec![PatTriple {
        s: ts.clone(),
        p: tp.clone(),
        o: to.clone(),
        var_tt: tmpl.s.has_var_triple_term() || tmpl.o.has_var_triple_term(),
    }];
    collect_reified_triples(&tmpl.s, Side::Template, &mut tmpl_triples);
    collect_reified_triples(&tmpl.o, Side::Template, &mut tmpl_triples);
    tmpl_triples.extend(annotation_triples(
        &tmpl.anns,
        &ts,
        &tp,
        &to,
        Side::Template,
    ));
    let mut matched = false;
    let mut closed_var_tt = false;
    for p in &pat.triples {
        for t in &tmpl_triples {
            if term_matches(&p.s, &t.s) && term_matches(&p.p, &t.p) && term_matches(&p.o, &t.o) {
                matched = true;
                if t.var_tt {
                    closed_var_tt = true;
                }
            }
        }
    }
    if matched {
        Some(closed_var_tt)
    } else {
        None
    }
}
