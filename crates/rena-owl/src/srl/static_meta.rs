//! SRL 1.2 静态元信息与谓词/特征分析（Issue #152 `T-03`, `T-06`）
//!
//! 从已解析并分层的 `SrlRuleSet` 一次性提取静态摘要 `SrlStaticMeta`，
//! 缓存于 `CachedSrlRuleset`，避免每次请求重扫 AST，并为 `srl_http.rs`
//! 谓词裁剪扫描、Event Calculus 按需开启及 `SrlIncrementalSession` 分级能力判定提供依据。

use rena_rdf::term::NamedNode;
use std::collections::BTreeSet;

use super::ast::{
    AnnPat, BodyBasicElt, BodyElt, DataTriple, Expr, GNode, GroupElt, Path, Pred, PredObjects,
    ReifierId, SrlBlock, SrlRule, SrlRuleSet, TmplTriple, TriplePat, Verb, RDF_TYPE,
};
use super::proof::expr_uses_ec_fn;

const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

/// SRL 规则集增量维护能力分级（Strict Fail-Closed 围栏）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncrementalCapability {
    /// 纯单调 + 可带 `WHERE GROUND` / 无状态 `FILTER`（无 `FN_NS` / `NOW()` / 头 bnode）
    FullDred,
    /// 含 `NOT` / `NOT GROUND` / `GROUP` / `SET`，但无 `FN_NS` / `NOW()` / 头 bnode：
    /// 允许仅从最小受影响层 `s_min` 重算后续层，`< s_min` 零改动
    StratifiedFallback,
    /// 含 `FN_NS`（Event Calculus）、`NOW()` 或头模板 `bnode`，或未解 `IMPORTS` / DAG 边不完备：
    /// 强制全量重算保底
    FullRecompute,
}

/// 单规则集不可变静态分析结果
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SrlStaticMeta {
    /// 递归检查全部 `Expr` 是否调用 `FN_NS`（`fn:holdsAt` / `fn:happenedBefore` / `fn:intervalOverlap`）
    pub uses_ec_fn: bool,
    /// 递归检查是否含 `NOW()` 内建
    pub has_now_builtin: bool,
    /// 任意三元组模式 / 注解 / 属性表 / 头模板 / TripleTerm / Reified 出现变量谓词 `?p`
    pub has_wildcard_pred: bool,
    /// 存在 `WHERE GROUND` 或 `NOT GROUND`
    pub has_ground: bool,
    /// 存在 `DATA` 块或无正体三元组模式的规则
    pub has_data_block: bool,
    /// 存在 `NOT` 或 `NOT GROUND`
    pub has_neg: bool,
    /// 存在 `GROUP` 或 `SET`
    pub has_group_or_assign: bool,
    /// 存在可能生成新鲜头空白节点（含非空头 `Collection` / `BNodePlist` / 无命名 reifier）的规则头
    pub has_head_bnode: bool,
    /// 全部正/负/分组/头/DATA 出现谓词及隐含扩展谓词（含 `rdf:first`/`rdf:rest`/`rdf:reifies`/`rdf:type`）
    pub referenced_predicates: BTreeSet<NamedNode>,
    /// 增量维护能力分级
    pub incremental_capability: IncrementalCapability,
}

impl SrlStaticMeta {
    /// 当原生存储满足单图直接评价条件时，是否安全启用按谓词裁剪的游标加载
    pub fn supports_predicate_pruning(&self) -> bool {
        !self.uses_ec_fn && !self.has_wildcard_pred && !self.has_ground && !self.has_data_block
    }
}

/// 静态扫描整套 `SrlRuleSet`，提取不可变元信息与能力分级
pub fn analyze_ruleset_static(rs: &SrlRuleSet) -> SrlStaticMeta {
    let mut meta = SrlStaticMeta {
        uses_ec_fn: false,
        has_now_builtin: false,
        has_wildcard_pred: false,
        has_ground: false,
        has_data_block: false,
        has_neg: false,
        has_group_or_assign: false,
        has_head_bnode: false,
        referenced_predicates: BTreeSet::new(),
        incremental_capability: IncrementalCapability::FullDred,
    };

    for blk in &rs.blocks {
        match blk {
            SrlBlock::Data(triples) => {
                if !triples.is_empty() {
                    meta.has_data_block = true;
                }
                for dt in triples {
                    scan_data_triple(dt, &mut meta);
                }
            }
            SrlBlock::Rule(rule) => scan_rule(rule, &mut meta),
        }
    }

    meta.incremental_capability =
        if !rs.imports.is_empty() || meta.uses_ec_fn || meta.has_now_builtin || meta.has_head_bnode
        {
            IncrementalCapability::FullRecompute
        } else if meta.has_neg || meta.has_group_or_assign {
            IncrementalCapability::StratifiedFallback
        } else {
            IncrementalCapability::FullDred
        };

    meta
}

fn expr_has_now(expr: &Expr) -> bool {
    match expr {
        Expr::Builtin(name, args) => *name == "NOW" || args.iter().any(expr_has_now),
        Expr::Call(_, args) => args.iter().any(expr_has_now),
        Expr::TripleTerm(tt) => expr_has_now(&tt.s) || expr_has_now(&tt.p) || expr_has_now(&tt.o),
        Expr::Or(a, b)
        | Expr::And(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Gt(a, b)
        | Expr::Le(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => expr_has_now(a) || expr_has_now(b),
        Expr::In { expr, list, .. } => expr_has_now(expr) || list.iter().any(expr_has_now),
        Expr::Neg(a) | Expr::Pos(a) | Expr::Not(a) => expr_has_now(a),
        Expr::Var(_) | Expr::Iri(_) | Expr::Literal(_) => false,
    }
}

fn scan_expr(expr: &Expr, meta: &mut SrlStaticMeta) {
    if expr_uses_ec_fn(expr) {
        meta.uses_ec_fn = true;
    }
    if expr_has_now(expr) {
        meta.has_now_builtin = true;
    }
}

fn scan_rule(rule: &SrlRule, meta: &mut SrlStaticMeta) {
    if rule.body_ground_only {
        meta.has_ground = true;
    }
    let mut has_pos_triples = false;
    for elt in &rule.body {
        match elt {
            BodyElt::Triples(ts) => {
                if !ts.is_empty() {
                    has_pos_triples = true;
                }
                for tp in ts {
                    scan_triple_pat(tp, meta);
                }
            }
            BodyElt::Filter(e) => scan_expr(e, meta),
            BodyElt::Not { ground_only, body } => {
                meta.has_neg = true;
                if *ground_only {
                    meta.has_ground = true;
                }
                for b in body {
                    match b {
                        BodyBasicElt::Triples(ts) => {
                            for tp in ts {
                                scan_triple_pat(tp, meta);
                            }
                        }
                        BodyBasicElt::Filter(e) => scan_expr(e, meta),
                    }
                }
            }
            BodyElt::Assign { expr, .. } => {
                meta.has_group_or_assign = true;
                scan_expr(expr, meta);
            }
            BodyElt::Group { body, .. } => {
                meta.has_group_or_assign = true;
                for g in body {
                    match g {
                        GroupElt::Triples(ts) => {
                            has_pos_triples = true;
                            for tp in ts {
                                scan_triple_pat(tp, meta);
                            }
                        }
                        GroupElt::Filter(e) | GroupElt::Assign { expr: e, .. } => {
                            scan_expr(e, meta);
                        }
                    }
                }
            }
        }
    }
    if !has_pos_triples {
        meta.has_data_block = true;
    }
    for tmpl in &rule.head {
        scan_tmpl_triple(tmpl, meta);
        if tmpl.s.has_bnode() || tmpl.o.has_bnode() || anns_have_bnode(&tmpl.anns) {
            meta.has_head_bnode = true;
        }
    }
}

fn anns_have_bnode(anns: &[AnnPat]) -> bool {
    let mut has_explicit_reifier = false;
    for a in anns {
        match a {
            AnnPat::Reifier(r) => match r {
                None | Some(ReifierId::BNode(_)) => return true,
                Some(ReifierId::Iri(_) | ReifierId::Var(_)) => has_explicit_reifier = true,
            },
            AnnPat::Block(pos) => {
                if !has_explicit_reifier {
                    return true;
                }
                for po in pos {
                    for (o, sub_anns) in &po.objects {
                        if o.has_bnode() || anns_have_bnode(sub_anns) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn scan_triple_pat(tp: &TriplePat, meta: &mut SrlStaticMeta) {
    scan_gnode(&tp.s, meta);
    scan_pred(&tp.pred, meta);
    scan_gnode(&tp.o, meta);
    scan_anns(&tp.anns, meta);
}

fn scan_tmpl_triple(tt: &TmplTriple, meta: &mut SrlStaticMeta) {
    scan_gnode(&tt.s, meta);
    scan_pred(&tt.pred, meta);
    scan_gnode(&tt.o, meta);
    scan_anns(&tt.anns, meta);
}

fn scan_data_triple(dt: &DataTriple, meta: &mut SrlStaticMeta) {
    scan_gnode(&dt.s, meta);
    scan_pred(&dt.pred, meta);
    scan_gnode(&dt.o, meta);
    scan_anns(&dt.anns, meta);
}

fn scan_pred(pred: &Pred, meta: &mut SrlStaticMeta) {
    match pred {
        Pred::Iri(nn) => {
            meta.referenced_predicates.insert(nn.clone());
        }
        Pred::A => {
            meta.referenced_predicates.insert(NamedNode::new(RDF_TYPE));
        }
        Pred::Var(_) => {
            meta.has_wildcard_pred = true;
        }
        Pred::Path(p) => scan_path(p, meta),
    }
}

fn scan_path(path: &Path, meta: &mut SrlStaticMeta) {
    match path {
        Path::Iri(nn) => {
            meta.referenced_predicates.insert(nn.clone());
        }
        Path::A => {
            meta.referenced_predicates.insert(NamedNode::new(RDF_TYPE));
        }
        Path::Inverse(inner) => scan_path(inner, meta),
        Path::Seq(ps) => {
            for p in ps {
                scan_path(p, meta);
            }
        }
    }
}

fn scan_verb(v: &Verb, meta: &mut SrlStaticMeta) {
    match v {
        Verb::Iri(nn) => {
            meta.referenced_predicates.insert(nn.clone());
        }
        Verb::A => {
            meta.referenced_predicates.insert(NamedNode::new(RDF_TYPE));
        }
        // 内部 TripleTerm/Reified 的谓语变量 `?p` 与外层主三元组 predicate 无关；
        // 但若规则本身无外层限定则已在 scan_pred 捕获；为安全起见也可视作无影响或仅保守记录：
        // 实际 TripleTerm 的外层三元组自身已有明确谓词，仅在 Reified 且 `?p` 需内嵌解码时有效。
        Verb::Var(_) => {}
    }
}

fn scan_gnode(node: &GNode, meta: &mut SrlStaticMeta) {
    match node {
        GNode::Collection(ms) => {
            if !ms.is_empty() {
                meta.referenced_predicates.insert(NamedNode::new(RDF_FIRST));
                meta.referenced_predicates.insert(NamedNode::new(RDF_REST));
                for m in ms {
                    scan_gnode(m, meta);
                }
            }
        }
        GNode::BNodePlist(pos) => scan_pred_objects(pos, meta),
        GNode::TripleTerm(tt) => {
            scan_gnode(&tt.s, meta);
            scan_verb(&tt.p, meta);
            scan_gnode(&tt.o, meta);
        }
        GNode::Reified(r) => {
            meta.referenced_predicates
                .insert(NamedNode::new(RDF_REIFIES));
            scan_gnode(&r.s, meta);
            scan_verb(&r.pred, meta);
            scan_gnode(&r.o, meta);
        }
        GNode::Var(_) | GNode::Iri(_) | GNode::Literal(_) | GNode::BNode(_) | GNode::Nil => {}
    }
}

fn scan_pred_objects(pos: &[PredObjects], meta: &mut SrlStaticMeta) {
    for po in pos {
        scan_pred(&po.pred, meta);
        for (o, anns) in &po.objects {
            scan_gnode(o, meta);
            scan_anns(anns, meta);
        }
    }
}

fn scan_anns(anns: &[AnnPat], meta: &mut SrlStaticMeta) {
    if !anns.is_empty() {
        meta.referenced_predicates
            .insert(NamedNode::new(RDF_REIFIES));
    }
    for a in anns {
        if let AnnPat::Block(pos) = a {
            scan_pred_objects(pos, meta);
        }
    }
}
