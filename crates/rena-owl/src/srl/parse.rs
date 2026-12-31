//! SRL 解析器（批 S T2，ADR-S2）——手写递归下降，钉版文法直译（LL(1)）
//!
//! 文法单源：W3C data-shapes `shacl12-rules/shapes-rule-language.bnf`
//! （PIN 3a6d8328081f733ab6ef4e3d9069caaa5e93573a，121 产生式）。三面上下文分派（Ctx）：
//! - `Data`：禁变量（syntax-data-bad-04/05/06）/禁路径/禁变量 reifier（-bad-08）；
//! - `Body`：全形态（路径仅序列+逆——[88-91]）；
//! - `Template`：禁路径（syntax-template-bad-05/06）。
//!
//! 共有硬规则：'a' 禁主语/宾语位（pattern-bad-03/template-bad-03/data-bad-01/02）；
//! 空注解块 `{| |}` 拒（data-bad-07/pattern-bad-04/template-bad-04）；未声明前缀拒
//! （rule-bad-04）；字面量谓语拒（data-bad-03）；NOT 内禁 NOT/SET（rule-bad-06）；
//! lang dir 经 rena-rdf split_lang_dir 归一 + BCP47 ≤8（terms-bad-01/pattern-bad-01 锚）。

use super::ast::*;
use super::lex::{LexError, Lexer, Tok};
use crate::error::ReasonerError;
use rena_rdf::term::{normalize_datatype, Literal, NamedNode};
use std::collections::HashMap;

/// 表达式/节点嵌套深度预算（对齐 rena-sparql MAX_EXPR_DEPTH 先例）
const MAX_DEPTH: usize = 128;

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// 解析上下文（三面结构差异硬约束位）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    /// DATA 块：ground 面（禁 Var/禁路径/禁变量 reifier）
    Data,
    /// WHERE 体：模式面（全形态）
    Body,
    /// 头模板：禁路径面
    Template,
}

/// 解析期中间三元组（三面共用骨架，出口按 Ctx 收口为目标类型）
#[derive(Debug, Clone)]
struct RawTriple {
    s: GNode,
    pred: Pred,
    o: GNode,
    anns: Vec<AnnPat>,
}

/// 公开入口：SRL 文本 → 规则集 AST（`RulesetSpec::SrlText` 消费点）
pub fn parse_ruleset(text: &str) -> Result<SrlRuleSet, ReasonerError> {
    Parser::new(text)?.run()
}

pub struct Parser<'a> {
    lx: Lexer<'a>,
    cur: Tok,
    prefixes: HashMap<String, String>,
    base: Option<String>,
    anon_ctr: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Result<Self, ReasonerError> {
        let mut lx = Lexer::new(text);
        let cur = lx.next_tok().map_err(lex_err)?;
        Ok(Self {
            lx,
            cur,
            prefixes: HashMap::new(),
            base: None,
            anon_ctr: 0,
            depth: 0,
        })
    }

    fn bump(&mut self) -> Result<(), ReasonerError> {
        self.cur = self.lx.next_tok().map_err(lex_err)?;
        Ok(())
    }

    fn err(&self, msg: impl Into<String>) -> ReasonerError {
        ReasonerError::SrlParse(format!("line {}: {}", self.lx.line, msg.into()))
    }

    fn fresh_anon(&mut self) -> String {
        self.anon_ctr += 1;
        format!("_anon:{}", self.anon_ctr)
    }

    fn enter(&mut self) -> Result<(), ReasonerError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.err(format!("嵌套深度超预算 {MAX_DEPTH}")));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    // ================= 顶层（[1][2] RuleSet / RuleOrDataBlock） =================

    fn run(mut self) -> Result<SrlRuleSet, ReasonerError> {
        let mut rs = SrlRuleSet::default();
        while self.prologue1(&mut rs)? {}
        loop {
            match &self.cur {
                Tok::Eof => break,
                Tok::RuleKw => {
                    let r = self.parse_rule1()?;
                    rs.blocks.push(SrlBlock::Rule(r));
                }
                Tok::IfKw => {
                    let r = self.parse_rule2()?;
                    rs.blocks.push(SrlBlock::Rule(r));
                }
                // 顶层 DATA 块（与 WHERE DATA 区分：块位在规则外）
                Tok::DataKw => {
                    let data = self.parse_data_block()?;
                    rs.blocks.push(SrlBlock::Data(data));
                }
                _ => {
                    if !self.prologue1(&mut rs)? {
                        return Err(self.err(format!(
                            "expected RULE/IF/DATA/prologue, got {:?}",
                            self.cur
                        )));
                    }
                }
            }
        }
        rs.base = self.base.clone();
        rs.prefixes = {
            let mut v: Vec<(String, String)> = self
                .prefixes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            v.sort();
            v
        };
        Ok(rs)
    }

    /// Prologue1（[5]：BaseDecl | PrefixDecl | VersionDecl | ImportsDecl）
    fn prologue1(&mut self, rs: &mut SrlRuleSet) -> Result<bool, ReasonerError> {
        match &self.cur {
            Tok::BaseKw => {
                self.bump()?;
                let iri = self.take_iri_ref()?;
                self.base = Some(self.resolve_iri(&iri));
                Ok(true)
            }
            Tok::PrefixKw => {
                self.bump()?;
                let prefix = match &self.cur {
                    Tok::PNameNs(p) => p.clone(),
                    t => {
                        return Err(self.err(format!("PREFIX 后须为前缀名（含空 `:`），got {t:?}")))
                    }
                };
                self.bump()?;
                let iri = self.take_iri_ref()?;
                self.prefixes.insert(prefix, self.resolve_iri(&iri));
                Ok(true)
            }
            Tok::VersionKw => {
                self.bump()?;
                match &self.cur {
                    // [9] VersionSpecifier：仅短串（批 P VERSION 口径镜像）
                    Tok::Str {
                        lex,
                        long: false,
                        lang: None,
                        dt: None,
                    } => {
                        rs.version = Some(lex.clone());
                        self.bump()?;
                        Ok(true)
                    }
                    t => Err(self.err(format!("VERSION 后须为短串字面量，got {t:?}"))),
                }
            }
            Tok::ImportsKw => {
                self.bump()?;
                let iri = self.parse_iri()?;
                rs.imports.push(iri.0);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    // ================= 规则两形（[11][12][13]） =================

    /// Rule1：`'RULE' iri? HeadTemplate 'WHERE' 'GROUND'? BodyPattern`
    fn parse_rule1(&mut self) -> Result<SrlRule, ReasonerError> {
        self.bump()?; // RULE
        let id = self.opt_rule_id()?;
        let head = self.parse_head_template()?;
        self.expect_kw(Tok::WhereKw, "WHERE")?;
        let body_ground_only = self.opt_ground_kw()?;
        let body = self.parse_body_pattern()?;
        Ok(SrlRule {
            id,
            body_ground_only,
            head,
            body,
        })
    }

    /// Rule2：`'IF' iri? 'GROUND'? BodyPattern 'THEN' HeadTemplate`
    fn parse_rule2(&mut self) -> Result<SrlRule, ReasonerError> {
        self.bump()?; // IF
        let id = self.opt_rule_id()?;
        let body_ground_only = self.opt_ground_kw()?;
        let body = self.parse_body_pattern()?;
        self.expect_kw(Tok::ThenKw, "THEN")?;
        let head = self.parse_head_template()?;
        Ok(SrlRule {
            id,
            body_ground_only,
            head,
            body,
        })
    }

    fn opt_rule_id(&mut self) -> Result<Option<String>, ReasonerError> {
        match &self.cur {
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => Ok(Some(self.parse_iri()?.0)),
            _ => Ok(None),
        }
    }

    fn opt_ground_kw(&mut self) -> Result<bool, ReasonerError> {
        if self.cur == Tok::GroundKw {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// [14] 顶层 DATA 块：'DATA' '{' DataTriplesBlock? '}'
    fn parse_data_block(&mut self) -> Result<Vec<DataTriple>, ReasonerError> {
        self.bump()?; // DATA
        self.expect(Tok::LBrace)?;
        let mut raws = Vec::new();
        if self.cur != Tok::RBrace {
            self.parse_triples_block(Ctx::Data, &mut raws)?;
        }
        self.expect(Tok::RBrace)?;
        Ok(raws
            .into_iter()
            .map(|r| DataTriple {
                s: r.s,
                pred: r.pred,
                o: r.o,
                anns: r.anns,
            })
            .collect())
    }

    // ================= 体（[17][19][24][25][27]） =================

    /// [17] BodyPattern：'{' BodyTriplesBlock? ( BodyNotTriples '.'? BodyTriplesBlock? )* '}'
    fn parse_body_pattern(&mut self) -> Result<Vec<BodyElt>, ReasonerError> {
        self.expect(Tok::LBrace)?;
        let mut elts = Vec::new();
        if self.starts_statement(Ctx::Body) {
            let mut raws = Vec::new();
            self.parse_triples_block(Ctx::Body, &mut raws)?;
            elts.push(BodyElt::Triples(raws.into_iter().map(raw_to_pat).collect()));
        }
        loop {
            match self.cur {
                Tok::FilterKw => {
                    self.bump()?;
                    let e = self.parse_constraint()?;
                    elts.push(BodyElt::Filter(e));
                }
                Tok::NotKw => {
                    self.bump()?;
                    let ground_only = self.opt_ground_kw()?;
                    elts.push(self.parse_negation_body(ground_only)?);
                }
                Tok::SetKw => {
                    self.bump()?;
                    self.expect(Tok::LParen)?;
                    let var = self.take_var()?;
                    self.expect(Tok::Assign)?;
                    let expr = self.parse_expr()?;
                    self.expect(Tok::RParen)?;
                    elts.push(BodyElt::Assign { var, expr });
                }
                Tok::GroupKw => {
                    elts.push(self.parse_group_clause()?);
                }
                _ => break,
            }
            if self.cur == Tok::Dot {
                self.bump()?;
            }
            if self.starts_statement(Ctx::Body) {
                let mut raws = Vec::new();
                self.parse_triples_block(Ctx::Body, &mut raws)?;
                elts.push(BodyElt::Triples(raws.into_iter().map(raw_to_pat).collect()));
            }
        }
        self.expect(Tok::RBrace)?;
        Ok(elts)
    }

    /// Negation：'NOT' 'GROUND'? '{' BodyBasic '}'——体内仅三元组块 + FILTER
    fn parse_negation_body(&mut self, ground_only: bool) -> Result<BodyElt, ReasonerError> {
        self.expect(Tok::LBrace)?;
        let mut body: Vec<BodyBasicElt> = Vec::new();
        if self.starts_statement(Ctx::Body) {
            let mut raws = Vec::new();
            self.parse_triples_block(Ctx::Body, &mut raws)?;
            body.push(BodyBasicElt::Triples(
                raws.into_iter().map(raw_to_pat).collect(),
            ));
        }
        while self.cur == Tok::FilterKw {
            self.bump()?;
            let e = self.parse_constraint()?;
            body.push(BodyBasicElt::Filter(e));
            if self.cur == Tok::Dot {
                self.bump()?;
            }
            if self.starts_statement(Ctx::Body) {
                let mut raws = Vec::new();
                self.parse_triples_block(Ctx::Body, &mut raws)?;
                body.push(BodyBasicElt::Triples(
                    raws.into_iter().map(raw_to_pat).collect(),
                ));
            }
        }
        self.expect(Tok::RBrace)?;
        Ok(BodyElt::Not { ground_only, body })
    }

    /// GroupClause：'GROUP' ('BY' Var+)? '{' GroupPattern '}' '[' AggAssignList? ']'
    fn parse_group_clause(&mut self) -> Result<BodyElt, ReasonerError> {
        self.bump()?; // GROUP
        let mut keys = Vec::new();
        if self.cur == Tok::ByKw {
            self.bump()?;
            keys.push(self.take_var()?);
            while matches!(self.cur, Tok::Var(_)) {
                keys.push(self.take_var()?);
            }
        }
        let body = self.parse_group_pattern()?;
        self.expect(Tok::LBracket)?;
        let mut aggs = Vec::new();
        if self.cur != Tok::RBracket {
            aggs.push(self.parse_agg_assign()?);
            while self.cur == Tok::Comma {
                self.bump()?;
                aggs.push(self.parse_agg_assign()?);
            }
        }
        self.expect(Tok::RBracket)?;
        Ok(BodyElt::Group { keys, body, aggs })
    }

    /// GroupPattern：'{' Triples / FILTER / SET '}'（禁 NOT / 嵌套 GROUP）
    fn parse_group_pattern(&mut self) -> Result<Vec<GroupElt>, ReasonerError> {
        self.expect(Tok::LBrace)?;
        let mut elts = Vec::new();
        if self.starts_statement(Ctx::Body) {
            let mut raws = Vec::new();
            self.parse_triples_block(Ctx::Body, &mut raws)?;
            elts.push(GroupElt::Triples(
                raws.into_iter().map(raw_to_pat).collect(),
            ));
        }
        loop {
            match self.cur {
                Tok::FilterKw => {
                    self.bump()?;
                    let e = self.parse_constraint()?;
                    elts.push(GroupElt::Filter(e));
                }
                Tok::SetKw => {
                    self.bump()?;
                    self.expect(Tok::LParen)?;
                    let var = self.take_var()?;
                    self.expect(Tok::Assign)?;
                    let expr = self.parse_expr()?;
                    self.expect(Tok::RParen)?;
                    elts.push(GroupElt::Assign { var, expr });
                }
                _ => break,
            }
            if self.cur == Tok::Dot {
                self.bump()?;
            }
            if self.starts_statement(Ctx::Body) {
                let mut raws = Vec::new();
                self.parse_triples_block(Ctx::Body, &mut raws)?;
                elts.push(GroupElt::Triples(
                    raws.into_iter().map(raw_to_pat).collect(),
                ));
            }
        }
        self.expect(Tok::RBrace)?;
        Ok(elts)
    }

    /// AggAssign ::= Var ':=' AggExpr
    fn parse_agg_assign(&mut self) -> Result<AggAssign, ReasonerError> {
        let var = self.take_var()?;
        self.expect(Tok::Assign)?;
        let agg = self.parse_agg_expr()?;
        Ok(AggAssign { var, agg })
    }

    /// AggExpr ::= COUNT '(' DISTINCT? ( '*' | Var ) ')' | (MIN|MAX|SUM) '(' Var ')'
    fn parse_agg_expr(&mut self) -> Result<AggExpr, ReasonerError> {
        match self.cur {
            Tok::CountKw => {
                self.bump()?;
                self.expect(Tok::LParen)?;
                let distinct = if self.cur == Tok::DistinctKw {
                    self.bump()?;
                    true
                } else {
                    false
                };
                let arg = if self.cur == Tok::Star {
                    self.bump()?;
                    None
                } else {
                    Some(self.take_var()?)
                };
                self.expect(Tok::RParen)?;
                Ok(AggExpr::Count { distinct, arg })
            }
            Tok::SumKw => {
                self.bump()?;
                self.expect(Tok::LParen)?;
                let var = self.take_var()?;
                self.expect(Tok::RParen)?;
                Ok(AggExpr::Sum { var })
            }
            Tok::MinKw => {
                self.bump()?;
                self.expect(Tok::LParen)?;
                let var = self.take_var()?;
                self.expect(Tok::RParen)?;
                Ok(AggExpr::Min { var })
            }
            Tok::MaxKw => {
                self.bump()?;
                self.expect(Tok::LParen)?;
                let var = self.take_var()?;
                self.expect(Tok::RParen)?;
                Ok(AggExpr::Max { var })
            }
            ref t => Err(self.err(format!(
                "expected aggregate function (COUNT/SUM/MIN/MAX), got {t:?}"
            ))),
        }
    }

    /// 语句起始判定（'a' 不在其列——主语位拒 'a' 负语法锚；Data 面禁 Var）
    fn starts_statement(&self, ctx: Ctx) -> bool {
        match &self.cur {
            Tok::Var(_) => ctx != Ctx::Data,
            Tok::IriRef(_)
            | Tok::PNameNs(_)
            | Tok::PNameLn(_, _)
            | Tok::Str { .. }
            | Tok::Int(_)
            | Tok::Dec(_)
            | Tok::Dbl(_)
            | Tok::Bool(_)
            | Tok::BNode(_)
            | Tok::LBracket
            | Tok::LParen
            | Tok::LtLt
            | Tok::LtLtParen => true,
            _ => false,
        }
    }

    // ================= 三元组块（[28][50][64] 三面骨架共用） =================

    /// TriplesBlockX ::= TriplesSameSubjectX ( '.' TriplesBlockX? )?
    fn parse_triples_block(
        &mut self,
        ctx: Ctx,
        out: &mut Vec<RawTriple>,
    ) -> Result<(), ReasonerError> {
        self.enter()?;
        let r = (|| {
            self.parse_statement(ctx, out)?;
            while self.cur == Tok::Dot {
                self.bump()?;
                if self.starts_statement(ctx) {
                    self.parse_statement(ctx, out)?;
                } else {
                    break;
                }
            }
            Ok(())
        })();
        self.leave();
        r
    }

    /// TriplesSameSubjectX：主语形态分派 + 属性表（空/非空按主语形态与文法臂）
    fn parse_statement(&mut self, ctx: Ctx, out: &mut Vec<RawTriple>) -> Result<(), ReasonerError> {
        self.enter()?;
        let r = (|| {
            match &self.cur {
                // ReifiedTripleBlockX ::= ReifiedTriple PropertyListX（属性表描述 reifier）
                Tok::LtLt => {
                    let (triple_raw, reifier_node) = self.parse_reified_block(ctx)?;
                    out.push(triple_raw);
                    if self.starts_verb(ctx) {
                        self.parse_property_list(ctx, reifier_node, false, out)?;
                    }
                    Ok(())
                }
                // TriplesNodeX 主语（集合/属性列表）+ 可空属性表
                Tok::LParen | Tok::LBracket => {
                    let subject = self.parse_node(ctx)?;
                    if self.starts_verb(ctx) {
                        self.parse_property_list(ctx, subject, false, out)?;
                    }
                    Ok(())
                }
                // 原子主语 + 非空属性表
                Tok::Var(_)
                | Tok::IriRef(_)
                | Tok::PNameNs(_)
                | Tok::PNameLn(_, _)
                | Tok::Str { .. }
                | Tok::Int(_)
                | Tok::Dec(_)
                | Tok::Dbl(_)
                | Tok::Bool(_)
                | Tok::BNode(_)
                | Tok::LtLtParen => {
                    let subject = self.parse_node(ctx)?;
                    if !self.starts_verb(ctx) {
                        return Err(self.err(format!(
                            "原子主语后须为谓语（属性表非空臂），got {:?}",
                            self.cur
                        )));
                    }
                    self.parse_property_list(ctx, subject, false, out)
                }
                Tok::A => {
                    Err(self.err("'a' 仅可动词位（主语/宾语位拒——文法 [29][52][67] 无 'a' 臂）"))
                }
                t => Err(self.err(format!("bad statement start: {t:?}"))),
            }
        })();
        self.leave();
        r
    }

    /// 动词起始判定（plist 可空臂用；Data 面仅 iri/'a'）
    fn starts_verb(&self, ctx: Ctx) -> bool {
        match &self.cur {
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) | Tok::A => true,
            Tok::Var(_) => ctx != Ctx::Data,
            // 路径组/逆路径仅体位动词
            Tok::LParen | Tok::Caret => ctx == Ctx::Body,
            _ => false,
        }
    }

    /// PropertyListNotEmptyX（[31][54][69]）：(动词 宾语表) (';' (动词 宾语表)?)*
    fn parse_property_list(
        &mut self,
        ctx: Ctx,
        subject: GNode,
        in_annotation: bool,
        out: &mut Vec<RawTriple>,
    ) -> Result<(), ReasonerError> {
        self.enter()?;
        let r = (|| {
            loop {
                let pred = self.parse_verb(ctx)?;
                // ObjectListX ::= ObjectX ( ',' ObjectX )*
                loop {
                    let (node, anns) = self.parse_object(ctx)?;
                    out.push(RawTriple {
                        s: subject.clone(),
                        pred: pred.clone(),
                        o: node,
                        anns,
                    });
                    if self.cur == Tok::Comma {
                        self.bump()?;
                        continue;
                    }
                    break;
                }
                if self.cur == Tok::Semicolon {
                    self.bump()?;
                    if self.starts_verb(ctx) {
                        continue;
                    }
                    break; // [31] ';' 后允许空臂
                }
                break;
            }
            let _ = in_annotation;
            Ok(())
        })();
        self.leave();
        r
    }

    /// 宾语（[34][55][71]）：GraphNodeX AnnotationX
    fn parse_object(&mut self, ctx: Ctx) -> Result<(GNode, Vec<AnnPat>), ReasonerError> {
        let node = self.parse_node(ctx)?;
        let anns = self.parse_ann_seq(ctx)?;
        Ok((node, anns))
    }

    /// 图节点（GraphNodeX + 主语位 VarOrRDFTerm/RDFTermData 共用——Ctx 约束 Var 臂）
    fn parse_node(&mut self, ctx: Ctx) -> Result<GNode, ReasonerError> {
        self.enter()?;
        let r = (|| {
            match &self.cur {
                Tok::Var(v) => {
                    if ctx == Ctx::Data {
                        return Err(self.err("DATA 块禁变量（文法 Notes 明文）"));
                    }
                    let v = v.clone();
                    self.bump()?;
                    Ok(GNode::Var(v))
                }
                Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                    Ok(GNode::Iri(self.parse_iri()?))
                }
                Tok::Str { .. } | Tok::Int(_) | Tok::Dec(_) | Tok::Dbl(_) | Tok::Bool(_) => {
                    Ok(GNode::Literal(self.parse_literal()?))
                }
                Tok::BNode(label) => {
                    let label = label.clone();
                    self.bump()?;
                    Ok(GNode::BNode(label))
                }
                Tok::LBracket => {
                    self.bump()?;
                    if self.cur == Tok::RBracket {
                        self.bump()?;
                        return Ok(GNode::BNode(self.fresh_anon())); // ANON [146]
                    }
                    // 空白节点属性列表 [37][59][73]：非空属性表
                    let pairs = self.parse_pred_objects(ctx)?;
                    self.expect(Tok::RBracket)?;
                    Ok(GNode::BNodePlist(pairs))
                }
                Tok::LParen => {
                    self.bump()?;
                    if self.cur == Tok::RParen {
                        self.bump()?;
                        return Ok(GNode::Nil); // NIL [144] 空集合
                    }
                    // 集合 [38][60][74]：GraphNodeX+（成员无注解序列）
                    let mut members = Vec::new();
                    loop {
                        members.push(self.parse_node(ctx)?);
                        if self.cur == Tok::RParen {
                            self.bump()?;
                            break;
                        }
                        if !self.node_continues() {
                            return Err(self.err(format!("集合成员须为图节点，got {:?}", self.cur)));
                        }
                    }
                    Ok(GNode::Collection(members))
                }
                // 三元组项 [47][83][93]：'<<(' s p o ')>>'
                Tok::LtLtParen => {
                    let tt = self.parse_triple_term(ctx)?;
                    Ok(GNode::TripleTerm(Box::new(tt)))
                }
                // reified triple 宾语位 [35][57][77]
                Tok::LtLt => {
                    let r = self.parse_reified(ctx)?;
                    Ok(GNode::Reified(Box::new(r)))
                }
                Tok::A => {
                    Err(self.err("'a' 仅可动词位（宾语位拒——ObjectData/GraphNode 臂无 'a'）"))
                }
                t => Err(self.err(format!("bad graph node: {t:?}"))),
            }
        })();
        self.leave();
        r
    }

    /// 集合成员续接判定（GraphNodeX 首符集；Data 面禁 Var）
    fn node_continues(&self) -> bool {
        matches!(
            self.cur,
            Tok::Var(_)
                | Tok::IriRef(_)
                | Tok::PNameNs(_)
                | Tok::PNameLn(_, _)
                | Tok::Str { .. }
                | Tok::Int(_)
                | Tok::Dec(_)
                | Tok::Dbl(_)
                | Tok::Bool(_)
                | Tok::BNode(_)
                | Tok::LBracket
                | Tok::LParen
                | Tok::LtLt
                | Tok::LtLtParen
        )
    }

    /// 动词分派（体位 VerbPath|Var [69] / 模板位 Verb [86] / 数据位 VerbData [32]）
    fn parse_verb(&mut self, ctx: Ctx) -> Result<Pred, ReasonerError> {
        match &self.cur {
            Tok::A => {
                self.bump()?;
                Ok(Pred::A)
            }
            Tok::Var(v) => {
                if ctx == Ctx::Data {
                    return Err(self.err("DATA 块动词位禁变量（[32] VerbData 无 Var 臂）"));
                }
                let v = v.clone();
                self.bump()?;
                Ok(Pred::Var(v))
            }
            Tok::Caret | Tok::LParen if ctx == Ctx::Body => {
                // 路径（逆元素/组起首）
                Ok(Pred::Path(self.parse_path()?))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                let iri = self.parse_iri()?;
                if ctx == Ctx::Body && self.cur == Tok::Slash {
                    // 序列路径续接
                    let mut elts = vec![Path::Iri(iri)];
                    while self.cur == Tok::Slash {
                        self.bump()?;
                        elts.push(self.parse_path_elt_or_inverse()?);
                    }
                    return Ok(Pred::Path(Path::Seq(elts)));
                }
                if ctx != Ctx::Body && self.cur == Tok::Slash {
                    return Err(self.err("模板/数据面禁路径（syntax-template-bad-05 锚）"));
                }
                Ok(Pred::Iri(iri))
            }
            t => Err(self.err(format!("bad verb: {t:?}"))),
        }
    }

    /// [88] Path ::= PathSequence
    fn parse_path(&mut self) -> Result<Path, ReasonerError> {
        self.enter()?;
        let r = (|| {
            let first = self.parse_path_elt_or_inverse()?;
            let mut elts = vec![first];
            while self.cur == Tok::Slash {
                self.bump()?;
                elts.push(self.parse_path_elt_or_inverse()?);
            }
            Ok(if elts.len() == 1 {
                elts.pop().unwrap()
            } else {
                Path::Seq(elts)
            })
        })();
        self.leave();
        r
    }

    /// [90][91] PathEltOrInverse ::= '^' PathElt | PathElt；PathElt ::= iri | 'a' | '(' Path ')'
    fn parse_path_elt_or_inverse(&mut self) -> Result<Path, ReasonerError> {
        let inverse = if self.cur == Tok::Caret {
            self.bump()?;
            true
        } else {
            false
        };
        let elt = match &self.cur {
            Tok::A => {
                self.bump()?;
                Path::A
            }
            Tok::LParen => {
                self.bump()?;
                let inner = self.parse_path()?;
                self.expect(Tok::RParen)?;
                inner
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => Path::Iri(self.parse_iri()?),
            t => return Err(self.err(format!("bad path element: {t:?}"))),
        };
        Ok(if inverse {
            Path::Inverse(Box::new(elt))
        } else {
            elt
        })
    }

    /// 三元组项（[47][83]：'<<(' 成员 动词 成员 ')>>'——成员位受限节点集）
    fn parse_triple_term(&mut self, ctx: Ctx) -> Result<TripleTermPat, ReasonerError> {
        self.enter()?;
        let r = (|| {
            self.expect(Tok::LtLtParen)?;
            let s = self.parse_tt_member(ctx, false)?;
            let p = self.parse_tt_verb(ctx)?;
            let o = self.parse_tt_member(ctx, true)?;
            self.expect(Tok::RParenGtGt)?;
            Ok(TripleTermPat { s, p, o })
        })();
        self.leave();
        r
    }

    /// tt 成员位（[48][49][84][85]：Var（非 Data）| iri | 字面量 | bnode | 嵌套 tt——
    /// 禁集合/属性列表/NIL/reified）
    fn parse_tt_member(&mut self, ctx: Ctx, allow_nest: bool) -> Result<GNode, ReasonerError> {
        self.enter()?;
        let r = (|| match &self.cur {
            Tok::Var(v) => {
                if ctx == Ctx::Data {
                    return Err(self.err("DATA 三元组项成员禁变量（[48][49] 无 Var 臂）"));
                }
                let v = v.clone();
                self.bump()?;
                Ok(GNode::Var(v))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(GNode::Iri(self.parse_iri()?))
            }
            Tok::Str { .. } | Tok::Int(_) | Tok::Dec(_) | Tok::Dbl(_) | Tok::Bool(_) => {
                Ok(GNode::Literal(self.parse_literal()?))
            }
            Tok::BNode(label) => {
                let label = label.clone();
                self.bump()?;
                Ok(GNode::BNode(label))
            }
            Tok::LtLtParen if allow_nest => {
                let tt = self.parse_triple_term(ctx)?;
                Ok(GNode::TripleTerm(Box::new(tt)))
            }
            t => Err(self.err(format!("bad triple term member: {t:?}"))),
        })();
        self.leave();
        r
    }

    /// tt/reified 内部动词（[86] Verb：iri | 'a' | Var（非 Data）——禁路径）
    fn parse_tt_verb(&mut self, ctx: Ctx) -> Result<Verb, ReasonerError> {
        match &self.cur {
            Tok::A => {
                self.bump()?;
                Ok(Verb::A)
            }
            Tok::Var(v) => {
                if ctx == Ctx::Data {
                    return Err(self.err("DATA reified/tt 动词位禁变量"));
                }
                let v = v.clone();
                self.bump()?;
                Ok(Verb::Var(v))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Verb::Iri(self.parse_iri()?))
            }
            t => Err(self.err(format!("bad triple term verb: {t:?}"))),
        }
    }

    /// reified triple（[44][80]：'<<' s p o Reifier? '>>'）
    fn parse_reified(&mut self, ctx: Ctx) -> Result<ReifiedNode, ReasonerError> {
        self.enter()?;
        let r = (|| {
            self.expect(Tok::LtLt)?;
            let s = self.parse_reified_member(ctx, false)?;
            let pred = self.parse_tt_verb(ctx)?;
            let o = self.parse_reified_member(ctx, true)?;
            let reifier = if self.cur == Tok::Tilde {
                self.bump()?;
                Some(self.parse_reifier_id(ctx)?)
            } else {
                None
            };
            self.expect(Tok::GtGt)?;
            Ok(ReifiedNode {
                s,
                pred,
                o,
                reifier,
            })
        })();
        self.leave();
        r
    }

    /// reified 成员位（[45][46][81][82]：tt 成员集 + 嵌套 reified（宾语位））
    fn parse_reified_member(&mut self, ctx: Ctx, allow_nest: bool) -> Result<GNode, ReasonerError> {
        if self.cur == Tok::LtLt {
            if !allow_nest {
                return Err(self.err("reified 主语位禁嵌套 reified（[81] 无臂）"));
            }
            let r = self.parse_reified(ctx)?;
            return Ok(GNode::Reified(Box::new(r)));
        }
        self.parse_tt_member(ctx, allow_nest)
    }

    /// reified 语句块（ReifiedTripleBlockX ::= ReifiedTriple PropertyListX）——
    /// 语句级：产出 (s,p,o,anns=[reifier]) 三元组 + 返回 reifier 节点供后继属性表
    /// （缺省 reifier → fresh bnode 主语，语义期 fresh 口径归 S2）
    fn parse_reified_block(&mut self, ctx: Ctx) -> Result<(RawTriple, GNode), ReasonerError> {
        let r = self.parse_reified(ctx)?;
        let reifier_node = match &r.reifier {
            Some(ReifierId::Var(v)) => GNode::Var(v.clone()),
            Some(ReifierId::Iri(n)) => GNode::Iri(n.clone()),
            Some(ReifierId::BNode(b)) => GNode::BNode(b.clone()),
            None => GNode::BNode(self.fresh_anon()),
        };
        let pred = match r.pred.clone() {
            Verb::Iri(n) => Pred::Iri(n),
            Verb::A => Pred::A,
            Verb::Var(v) => Pred::Var(v),
        };
        let raw = RawTriple {
            s: r.s.clone(),
            pred,
            o: r.o.clone(),
            anns: vec![AnnPat::Reifier(r.reifier.clone())],
        };
        Ok((raw, reifier_node))
    }

    /// reifier 标识（[41][42][78][79]：'~' 后 iri | BlankNode | Var（非 Data——
    /// data-bad-08 锚））
    fn parse_reifier_id(&mut self, ctx: Ctx) -> Result<ReifierId, ReasonerError> {
        match &self.cur {
            Tok::Var(v) => {
                if ctx == Ctx::Data {
                    return Err(self.err("DATA 块 reifier 禁变量（[42] ReifierIdData 无 Var 臂）"));
                }
                let v = v.clone();
                self.bump()?;
                Ok(ReifierId::Var(v))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(ReifierId::Iri(self.parse_iri()?))
            }
            Tok::BNode(label) => {
                let label = label.clone();
                self.bump()?;
                Ok(ReifierId::BNode(label))
            }
            t => Err(self.err(format!("bad reifier id: {t:?}"))),
        }
    }

    /// 注解序列（[39][61][75]：( Reifier | AnnotationBlock )*）
    fn parse_ann_seq(&mut self, ctx: Ctx) -> Result<Vec<AnnPat>, ReasonerError> {
        let mut anns = Vec::new();
        loop {
            match &self.cur {
                Tok::Tilde => {
                    self.bump()?;
                    // '~' 后 id 可缺省（[41] Reifier ::= '~' ReifierId?）
                    let id = match &self.cur {
                        Tok::Var(_)
                        | Tok::IriRef(_)
                        | Tok::PNameNs(_)
                        | Tok::PNameLn(_, _)
                        | Tok::BNode(_) => Some(self.parse_reifier_id(ctx)?),
                        _ => None,
                    };
                    anns.push(AnnPat::Reifier(id));
                }
                Tok::AnnStart => {
                    self.bump()?;
                    if self.cur == Tok::AnnEnd {
                        return Err(self.err("空注解块 `{| |}` 拒（AnnotationBlock 属性表非空臂）"));
                    }
                    let pairs = self.parse_pred_objects(ctx)?;
                    self.expect(Tok::AnnEnd)?;
                    anns.push(AnnPat::Block(pairs));
                }
                _ => break,
            }
        }
        Ok(anns)
    }

    /// 注解块/属性列表内容（PropertyListNotEmptyX）：(动词 宾语表) (';' ...)?——
    /// 产出 (Pred, [(GNode, anns)]) 对序列
    fn parse_pred_objects(&mut self, ctx: Ctx) -> Result<Vec<PredObjects>, ReasonerError> {
        self.enter()?;
        let r = (|| {
            let mut pairs = Vec::new();
            loop {
                let pred = self.parse_verb(ctx)?;
                let mut objects = Vec::new();
                loop {
                    let (node, anns) = self.parse_object(ctx)?;
                    objects.push((node, anns));
                    if self.cur == Tok::Comma {
                        self.bump()?;
                        continue;
                    }
                    break;
                }
                pairs.push(PredObjects { pred, objects });
                if self.cur == Tok::Semicolon {
                    self.bump()?;
                    if self.starts_verb(ctx) {
                        continue;
                    }
                    break;
                }
                break;
            }
            Ok(pairs)
        })();
        self.leave();
        r
    }

    // ================= 头模板（[15][50-63]） =================

    /// HeadTemplate ::= '{' HeadTemplateBlock? '}'
    fn parse_head_template(&mut self) -> Result<Vec<TmplTriple>, ReasonerError> {
        self.expect(Tok::LBrace)?;
        let mut raws = Vec::new();
        if self.cur != Tok::RBrace {
            self.parse_triples_block(Ctx::Template, &mut raws)?;
        }
        self.expect(Tok::RBrace)?;
        Ok(raws
            .into_iter()
            .map(|r| TmplTriple {
                s: r.s,
                pred: r.pred,
                o: r.o,
                anns: r.anns,
            })
            .collect())
    }

    // ================= 字面量与 IRI =================

    /// RDFLiteral [96] + 数值/布尔 [97-101]：lang 经 split_lang_dir 归一 +
    /// BCP47 子标签 ≤8（批 P 1.2 臂同口径——pattern-bad-01「--LTR」精确拒）
    fn parse_literal(&mut self) -> Result<Literal, ReasonerError> {
        let t = self.cur.clone();
        let mk = |lex: String, dt: &str| Literal {
            lexical: lex,
            datatype: Some(NamedNode::new(format!("{XSD}{dt}"))),
            lang: None,
            dir: None,
        };
        let lit = match t {
            Tok::Int(v) => mk(v, "integer"),
            Tok::Dec(v) => mk(v, "decimal"),
            Tok::Dbl(v) => mk(v, "double"),
            Tok::Bool(b) => mk(b.to_string(), "boolean"),
            Tok::Str { lex, lang, dt, .. } => {
                let datatype = match dt {
                    Some(boxed) => Some(self.iri_of(*boxed)?),
                    None => None,
                };
                let (lang, dir) = match lang {
                    Some(tag) => {
                        let (base, dir) =
                            rena_rdf::term::split_lang_dir(&tag).map_err(|e| self.err(e))?;
                        if base.is_empty()
                            || base.split('-').any(|seg| {
                                seg.is_empty()
                                    || seg.len() > 8
                                    || !seg.chars().all(|c| c.is_ascii_alphanumeric())
                            })
                        {
                            return Err(
                                self.err(format!("bad lang tag (BCP47 well-formedness): @{tag}"))
                            );
                        }
                        (Some(base), dir)
                    }
                    None => (None, None),
                };
                Literal {
                    lexical: lex,
                    datatype: if lang.is_some() {
                        None
                    } else {
                        normalize_datatype(datatype)
                    },
                    lang,
                    dir,
                }
            }
            t => return Err(self.err(format!("bad literal: {t:?}"))),
        };
        self.bump()?;
        Ok(lit)
    }

    /// iri [103]：IRIREF | PrefixedName（前缀未声明即拒——rule-bad-04 锚）
    fn parse_iri(&mut self) -> Result<NamedNode, ReasonerError> {
        let t = self.cur.clone();
        let n = self.iri_of(t)?;
        self.bump()?;
        Ok(n)
    }

    fn iri_of(&self, t: Tok) -> Result<NamedNode, ReasonerError> {
        match t {
            Tok::IriRef(raw) => Ok(NamedNode::new(self.resolve_iri(&raw))),
            Tok::PNameNs(p) => {
                let iri = self
                    .prefixes
                    .get(&p)
                    .ok_or_else(|| self.err(format!("未声明前缀 `{p}:`")))?;
                Ok(NamedNode::new(iri.clone()))
            }
            Tok::PNameLn(p, local) => {
                let iri = self
                    .prefixes
                    .get(&p)
                    .ok_or_else(|| self.err(format!("未声明前缀 `{p}:`")))?;
                Ok(NamedNode::new(format!("{iri}{local}")))
            }
            t => Err(self.err(format!("expected iri, got {t:?}"))),
        }
    }

    /// IRI 归一：绝对 IRI（含 scheme）原样；相对 IRI 经 BASE 简易拼接
    /// （RFC 3986 子集——`<>`=base 自身、`#`/`?` 直拼、`/` 换 authority 后段、
    /// 其余替换 base 末段；语料实测全绝对形态，简易面留注记）
    fn resolve_iri(&self, raw: &str) -> String {
        if has_scheme(raw) {
            return raw.to_string();
        }
        let Some(base) = &self.base else {
            return raw.to_string(); // 无 base 原样保留（RdfParser 默认口径同）
        };
        if raw.is_empty() {
            return base.clone();
        }
        if raw.starts_with('#') || raw.starts_with('?') {
            return format!("{base}{raw}");
        }
        if let Some(rest) = raw.strip_prefix('/') {
            if let Some(idx) = base.find("://") {
                let auth_end = base[idx + 3..]
                    .find('/')
                    .map(|i| idx + 3 + i)
                    .unwrap_or(base.len());
                return format!("{}/{rest}", &base[..auth_end]);
            }
        }
        match base.rfind('/') {
            Some(idx) => format!("{}/{raw}", &base[..idx]),
            None => format!("{base}/{raw}"),
        }
    }

    // ================= 表达式（[106-121]） =================

    /// [20] Constraint ::= BrackettedExpression | BuiltInCall | FunctionCall
    fn parse_constraint(&mut self) -> Result<Expr, ReasonerError> {
        match &self.cur {
            Tok::LParen => {
                self.bump()?;
                let e = self.parse_expr()?;
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            Tok::IfKw => self.parse_builtin_call("IF"),
            Tok::Word(w) => {
                let name =
                    canonical_builtin(w).ok_or_else(|| self.err(format!("未知内建函数 `{w}`")))?;
                self.parse_builtin_call(name)
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                // FunctionCall ::= iri ArgList
                let iri = self.parse_iri()?;
                let args = self.parse_arg_list()?;
                Ok(Expr::Call(iri, args))
            }
            t => Err(self.err(format!(
                "FILTER 内容须为括号表达式/内建调用/函数调用，got {t:?}"
            ))),
        }
    }

    /// [106] Expression ::= ConditionalOrExpression
    fn parse_expr(&mut self) -> Result<Expr, ReasonerError> {
        self.enter()?;
        let r = self.parse_or();
        self.leave();
        r
    }

    fn parse_or(&mut self) -> Result<Expr, ReasonerError> {
        let mut lhs = self.parse_and()?;
        while self.cur == Tok::Or2 {
            self.bump()?;
            let rhs = self.parse_and()?;
            lhs = Expr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, ReasonerError> {
        let mut lhs = self.parse_relational()?;
        while self.cur == Tok::And2 {
            self.bump()?;
            let rhs = self.parse_relational()?;
            lhs = Expr::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    /// [110] RelationalExpression
    fn parse_relational(&mut self) -> Result<Expr, ReasonerError> {
        let lhs = self.parse_additive()?;
        let r = match &self.cur {
            Tok::Eq => {
                self.bump()?;
                Expr::Eq(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::Ne => {
                self.bump()?;
                Expr::Ne(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::Lt => {
                self.bump()?;
                Expr::Lt(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::Gt => {
                self.bump()?;
                Expr::Gt(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::Le => {
                self.bump()?;
                Expr::Le(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::Ge => {
                self.bump()?;
                Expr::Ge(Box::new(lhs), Box::new(self.parse_additive()?))
            }
            Tok::InKw => {
                self.bump()?;
                let list = self.parse_expr_list()?;
                Expr::In {
                    negated: false,
                    expr: Box::new(lhs),
                    list,
                }
            }
            Tok::NotKw => {
                // 'NOT' 'IN' 组合臂
                self.bump()?;
                self.expect_kw(Tok::InKw, "IN（NOT 后仅 IN 合法于表达式位）")?;
                let list = self.parse_expr_list()?;
                Expr::In {
                    negated: true,
                    expr: Box::new(lhs),
                    list,
                }
            }
            _ => return Ok(lhs),
        };
        Ok(r)
    }

    /// [112] AdditiveExpression（含第三臂：带符号数字直接续接——`?x -1` 形态）
    fn parse_additive(&mut self) -> Result<Expr, ReasonerError> {
        let mut lhs = self.parse_multiplicative()?;
        loop {
            match &self.cur {
                Tok::Plus => {
                    self.bump()?;
                    let rhs = self.parse_multiplicative()?;
                    lhs = Expr::Add(Box::new(lhs), Box::new(rhs));
                }
                Tok::Minus => {
                    self.bump()?;
                    let rhs = self.parse_multiplicative()?;
                    lhs = Expr::Sub(Box::new(lhs), Box::new(rhs));
                }
                // ( NumericLiteralPositive | NumericLiteralNegative ) (('*'|'/') Unary)*
                Tok::Int(v) | Tok::Dec(v) | Tok::Dbl(v)
                    if v.starts_with('+') || v.starts_with('-') =>
                {
                    let neg = v.starts_with('-');
                    let lit = self.parse_literal()?; // 消费带符号数字 token
                    let mut term = Expr::Literal(lit);
                    while self.cur == Tok::Star || self.cur == Tok::Slash {
                        let is_mul = self.cur == Tok::Star;
                        self.bump()?;
                        let rhs = self.parse_unary()?;
                        term = if is_mul {
                            Expr::Mul(Box::new(term), Box::new(rhs))
                        } else {
                            Expr::Div(Box::new(term), Box::new(rhs))
                        };
                    }
                    // 符号已并入字面量词法——Add 单臂承接（-1 即 +(-1)）
                    let _ = neg;
                    lhs = Expr::Add(Box::new(lhs), Box::new(term));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, ReasonerError> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.cur {
                Tok::Star => {
                    self.bump()?;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Mul(Box::new(lhs), Box::new(rhs));
                }
                Tok::Slash => {
                    self.bump()?;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Div(Box::new(lhs), Box::new(rhs));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    /// [114] UnaryExpression
    fn parse_unary(&mut self) -> Result<Expr, ReasonerError> {
        match self.cur {
            Tok::Bang => {
                self.bump()?;
                Ok(Expr::Not(Box::new(self.parse_primary()?)))
            }
            Tok::Plus => {
                self.bump()?;
                Ok(Expr::Pos(Box::new(self.parse_primary()?)))
            }
            Tok::Minus => {
                self.bump()?;
                Ok(Expr::Neg(Box::new(self.parse_primary()?)))
            }
            _ => self.parse_primary(),
        }
    }

    /// [115] PrimaryExpression
    fn parse_primary(&mut self) -> Result<Expr, ReasonerError> {
        self.enter()?;
        let r = (|| {
            match &self.cur {
                Tok::LParen => {
                    self.bump()?;
                    let e = self.parse_expr()?;
                    self.expect(Tok::RParen)?;
                    Ok(e)
                }
                Tok::IfKw => self.parse_builtin_call("IF"),
                Tok::Word(w) => {
                    let name = canonical_builtin(w)
                        .ok_or_else(|| self.err(format!("未知内建函数 `{w}`")))?;
                    self.parse_builtin_call(name)
                }
                Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                    // [116] iriOrFunction ::= iri ArgList?
                    let iri = self.parse_iri()?;
                    if self.cur == Tok::LParen {
                        let args = self.parse_arg_list()?;
                        Ok(Expr::Call(iri, args))
                    } else {
                        Ok(Expr::Iri(iri))
                    }
                }
                Tok::Str { .. } | Tok::Int(_) | Tok::Dec(_) | Tok::Dbl(_) | Tok::Bool(_) => {
                    Ok(Expr::Literal(self.parse_literal()?))
                }
                Tok::Var(v) => {
                    let v = v.clone();
                    self.bump()?;
                    Ok(Expr::Var(v))
                }
                // [117] ExprTripleTerm ::= '<<(' s p o ')>>'
                Tok::LtLtParen => {
                    self.bump()?;
                    let s = self.parse_expr_tt_member(false)?;
                    let p = self.parse_expr_tt_verb()?;
                    let o = self.parse_expr_tt_member(true)?;
                    self.expect(Tok::RParenGtGt)?;
                    Ok(Expr::TripleTerm(Box::new(ExprTripleTerm { s, p, o })))
                }
                t => Err(self.err(format!("bad primary expression: {t:?}"))),
            }
        })();
        self.leave();
        r
    }

    /// 表达式位 tt 成员（[118][119]：iri | 字面量 | Var | （宾语位）嵌套 tt）
    fn parse_expr_tt_member(&mut self, allow_nest: bool) -> Result<Expr, ReasonerError> {
        match &self.cur {
            Tok::Var(v) => {
                let v = v.clone();
                self.bump()?;
                Ok(Expr::Var(v))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Expr::Iri(self.parse_iri()?))
            }
            Tok::Str { .. } | Tok::Int(_) | Tok::Dec(_) | Tok::Dbl(_) | Tok::Bool(_) => {
                Ok(Expr::Literal(self.parse_literal()?))
            }
            Tok::LtLtParen if allow_nest => {
                self.bump()?;
                let s = self.parse_expr_tt_member(false)?;
                let p = self.parse_expr_tt_verb()?;
                let o = self.parse_expr_tt_member(true)?;
                self.expect(Tok::RParenGtGt)?;
                Ok(Expr::TripleTerm(Box::new(ExprTripleTerm { s, p, o })))
            }
            t => Err(self.err(format!("bad expr triple term member: {t:?}"))),
        }
    }

    /// 表达式位 tt 动词（Verb = VarOrIri | 'a' → Expr 映射）
    fn parse_expr_tt_verb(&mut self) -> Result<Expr, ReasonerError> {
        match &self.cur {
            Tok::A => {
                self.bump()?;
                Ok(Expr::Iri(NamedNode::new(RDF_TYPE)))
            }
            Tok::Var(v) => {
                let v = v.clone();
                self.bump()?;
                Ok(Expr::Var(v))
            }
            Tok::IriRef(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Expr::Iri(self.parse_iri()?))
            }
            t => Err(self.err(format!("bad expr triple term verb: {t:?}"))),
        }
    }

    /// [23] ExpressionList ::= NIL | '(' Expression ( ',' Expression )* ')'
    /// 与 [22] ArgList 同产生式形，委托复用（IN / CONCAT 消费）。
    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, ReasonerError> {
        self.parse_arg_list()
    }

    /// [22] ArgList ::= NIL | '(' Expression ( ',' Expression )* ')'
    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, ReasonerError> {
        self.expect(Tok::LParen)?;
        let mut args = Vec::new();
        if self.cur != Tok::RParen {
            loop {
                args.push(self.parse_expr()?);
                if self.cur == Tok::Comma {
                    self.bump()?;
                    continue;
                }
                break;
            }
        }
        self.expect(Tok::RParen)?;
        Ok(args)
    }

    /// [121] BuiltInCall（元数按文法逐族钉版；`IF` 经 IfKw  token 复用入口）
    fn parse_builtin_call(&mut self, name: &'static str) -> Result<Expr, ReasonerError> {
        self.bump()?; // 函数名 token
        let args = self.parse_arg_list()?;
        let n = args.len();
        let ok = match name {
            "STR" | "LANG" | "LANGDIR" | "DATATYPE" | "IRI" | "URI" | "ABS" | "CEIL" | "FLOOR"
            | "ROUND" | "STRLEN" | "UCASE" | "LCASE" | "ENCODE_FOR_URI" | "YEAR" | "MONTH"
            | "DAY" | "HOURS" | "MINUTES" | "SECONDS" | "TIMEZONE" | "TZ" | "ISIRI" | "ISURI"
            | "ISBLANK" | "ISLITERAL" | "ISNUMERIC" | "HASLANG" | "HASLANGDIR" | "ISTRIPLE"
            | "SUBJECT" | "PREDICATE" | "OBJECT" => n == 1,
            "LANGMATCHES" | "CONTAINS" | "STRSTARTS" | "STRENDS" | "STRBEFORE" | "STRAFTER"
            | "STRLANG" | "STRDT" | "SAMETERM" => n == 2,
            "SUBSTR" | "REGEX" => n == 2 || n == 3,
            "IF" | "STRLANGDIR" => n == 3,
            "REPLACE" => n == 3 || n == 4,
            "NOW" | "UUID" | "STRUUID" => n == 0,
            "BNODE" => n <= 1,
            "CONCAT" => true, // ExpressionList 任意元
            _ => false,
        };
        if !ok {
            return Err(self.err(format!("内建函数 {name} 元数越界（实得 {n}）")));
        }
        Ok(Expr::Builtin(name, args))
    }

    // ================= 工具 =================

    fn expect(&mut self, t: Tok) -> Result<(), ReasonerError> {
        if std::mem::discriminant(&self.cur) == std::mem::discriminant(&t) {
            self.bump()
        } else {
            Err(self.err(format!("expected {t:?}, got {:?}", self.cur)))
        }
    }

    fn expect_kw(&mut self, t: Tok, name: &str) -> Result<(), ReasonerError> {
        if self.cur == t {
            self.bump()
        } else {
            Err(self.err(format!("expected {name}, got {:?}", self.cur)))
        }
    }

    fn take_var(&mut self) -> Result<String, ReasonerError> {
        match &self.cur {
            Tok::Var(v) => {
                let v = v.clone();
                self.bump()?;
                Ok(v)
            }
            t => Err(self.err(format!("expected variable, got {t:?}"))),
        }
    }

    fn take_iri_ref(&mut self) -> Result<String, ReasonerError> {
        match &self.cur {
            Tok::IriRef(i) => {
                let i = i.clone();
                self.bump()?;
                Ok(i)
            }
            t => Err(self.err(format!("expected IRIREF, got {t:?}"))),
        }
    }
}

/// 体三元组收口（RawTriple → TriplePat；体位 pred 全形态合法直迁）
fn raw_to_pat(r: RawTriple) -> TriplePat {
    TriplePat {
        s: r.s,
        pred: r.pred,
        o: r.o,
        anns: r.anns,
    }
}

/// 词法错误 → ReasonerError::SrlParse
fn lex_err(e: LexError) -> ReasonerError {
    ReasonerError::SrlParse(format!("line {} col {}: {}", e.line, e.col, e.msg))
}

/// scheme 判定（`http:` 等；RFC 3986 scheme 首字母 + [A-Za-z0-9+.-]*）
fn has_scheme(s: &str) -> bool {
    let Some(i) = s.find(':') else {
        return false;
    };
    let head = &s[..i];
    !head.is_empty()
        && head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// 内建函数名规范化（[121] 枚举，大小写不敏感 → 大写规范形；未知名 None）
fn canonical_builtin(w: &str) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "STR",
        "LANG",
        "LANGMATCHES",
        "LANGDIR",
        "DATATYPE",
        "IRI",
        "URI",
        "BNODE",
        "ABS",
        "CEIL",
        "FLOOR",
        "ROUND",
        "CONCAT",
        "SUBSTR",
        "STRLEN",
        "REPLACE",
        "UCASE",
        "LCASE",
        "ENCODE_FOR_URI",
        "CONTAINS",
        "STRSTARTS",
        "STRENDS",
        "STRBEFORE",
        "STRAFTER",
        "YEAR",
        "MONTH",
        "DAY",
        "HOURS",
        "MINUTES",
        "SECONDS",
        "TIMEZONE",
        "TZ",
        "NOW",
        "UUID",
        "STRUUID",
        "STRLANG",
        "STRLANGDIR",
        "STRDT",
        "SAMETERM",
        "ISIRI",
        "ISURI",
        "ISBLANK",
        "ISLITERAL",
        "ISNUMERIC",
        "HASLANG",
        "HASLANGDIR",
        "REGEX",
        "ISTRIPLE",
        "TRIPLE",
        "SUBJECT",
        "PREDICATE",
        "OBJECT",
    ];
    let upper = w.to_ascii_uppercase();
    NAMES.iter().find(|n| **n == upper).copied()
}
