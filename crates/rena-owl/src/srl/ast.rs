//! SPARQL 1.2 RL（原 SHACL 1.2 Rules / SRL）AST（对齐 W3C sparql12-rl WD 2026-11-26）
//!
//! 文法单源：W3C data-shapes `sparql-rl`（commit `b59a977a336fd7e99a1312318923fc2ceaca7ba8`，
//! 与 `tests/conformance/w3c-shacl12/VERSION.txt` 同钉）。AST 按产生式树形直译。
//!
//! 三面结构差异（负语法锚定）：
//! - DATA 块：禁变量/禁变量 reifier/禁路径（VerbData = iri|'a'）——Ctx::Data 解析期硬拒；
//! - 体（WHERE）：允许 Var/Path（仅序列+逆）/变量 reifier + FILTER/NOT/SET/GROUP；
//! - 头（模板）：允许 Var 但**禁路径**（Verb 非 VerbPath——syntax-template-bad-05 锚）。

use rena_rdf::term::{Literal, NamedNode};

/// rdf:type IRI（'a' 关键字展开单源——rena-rdf 未置该常量，本模块自带）
pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// 规则集（文法 [1] RuleSet）：prologue 声明 + 文档序规则/数据块
#[derive(Debug, Clone, Default)]
pub struct SrlRuleSet {
    /// BASE 声明（后者覆写前者——文法允许 prologue 交错再现）
    pub base: Option<String>,
    /// PREFIX 声明（文档序；(prefix, iri)）
    pub prefixes: Vec<(String, String)>,
    /// VERSION 短串声明（文法 [8][9]，校验=短串形态；语义本批不裁决）
    pub version: Option<String>,
    /// IMPORTS iri 表（记录不抓取——网络抓取面归 S2，安全策略待定）
    pub imports: Vec<String>,
    /// 规则与顶层 DATA 块（文档序）
    pub blocks: Vec<SrlBlock>,
}

impl SrlRuleSet {
    /// 规则迭代器（文档序）
    pub fn rules(&self) -> impl Iterator<Item = &SrlRule> {
        self.blocks.iter().filter_map(|b| match b {
            SrlBlock::Rule(r) => Some(r),
            _ => None,
        })
    }
}

/// 规则或顶层 DATA 块（文法 [3] RuleOrData）
#[derive(Debug, Clone)]
pub enum SrlBlock {
    Rule(SrlRule),
    /// 顶层 DATA 块：ground 三元组（含 reified/注解结构，解析期已禁变量）
    Data(Vec<DataTriple>),
}

/// 规则（Rule1 `RULE ... WHERE` 与 Rule2 `IF ... THEN` 对偶归一）
#[derive(Debug, Clone)]
pub struct SrlRule {
    /// 规则标识 iri（可选）
    pub id: Option<String>,
    /// WHERE GROUND 形态：体仅匹配基图（ground data）
    pub body_ground_only: bool,
    /// 头模板三元组（文档序展开）
    pub head: Vec<TmplTriple>,
    /// 体元素序列（良构性分析的有序语义单位）
    pub body: Vec<BodyElt>,
}

/// 体元素（三元组模式块 | FILTER | NOT | SET | GROUP）
#[derive(Debug, Clone)]
pub enum BodyElt {
    /// 三元组模式块（`.` 分隔的若干模式）
    Triples(Vec<TriplePat>),
    /// FILTER(constraint)
    Filter(Expr),
    /// NOT [GROUND] { ... }（ground_only = 仅基图匹配）
    Not {
        ground_only: bool,
        body: Vec<BodyBasicElt>,
    },
    /// SET(?v := expr)
    Assign { var: String, expr: Expr },
    /// GROUP (BY Var+)? { GroupPattern } [ AggAssign, ... ]
    Group {
        keys: Vec<String>,
        body: Vec<GroupElt>,
        aggs: Vec<AggAssign>,
    },
}

/// NOT 体内元素（三元组块 | FILTER——NOT 内禁嵌套 NOT/SET/GROUP，
/// syntax-rule-bad-06 / group-bad-32 锚）
#[derive(Debug, Clone)]
pub enum BodyBasicElt {
    Triples(Vec<TriplePat>),
    Filter(Expr),
}

/// GROUP 体内元素（三元组块 | FILTER | SET——GROUP 内禁嵌套 NOT/GROUP，
/// syntax-rule-elements-group-bad-31/33 锚）
#[derive(Debug, Clone)]
pub enum GroupElt {
    Triples(Vec<TriplePat>),
    Filter(Expr),
    Assign { var: String, expr: Expr },
}

/// GROUP 聚合赋值项（`?var := AggExpr`）
#[derive(Debug, Clone)]
pub struct AggAssign {
    pub var: String,
    pub agg: AggExpr,
}

/// GROUP 支持的聚合函数（SPARQL-RL 规范：`COUNT`/`SUM`/`MIN`/`MAX`；
/// 仅 `COUNT` 支持 `DISTINCT` 与 `*`）
#[derive(Debug, Clone)]
pub enum AggExpr {
    Count { distinct: bool, arg: Option<String> },
    Sum { var: String },
    Min { var: String },
    Max { var: String },
}

/// 三元组模式（体）：主语 + 谓语（可路径/变量）+ 宾语 + 注解序列
#[derive(Debug, Clone)]
pub struct TriplePat {
    pub s: GNode,
    pub pred: Pred,
    pub o: GNode,
    /// 注解序列（文档序；`~reifier` 与 `{| ... |}` 块混排——块挂**最近** reifier，
    /// 无前置 reifier 则语义期 fresh（批 P Turtle 1.2 口径），本层只记录结构）
    pub anns: Vec<AnnPat>,
}

/// 模板三元组（头）：谓语禁路径（parser 保证 pred 非 Path——syntax-template-bad-05 锚）
#[derive(Debug, Clone)]
pub struct TmplTriple {
    pub s: GNode,
    pub pred: Pred,
    pub o: GNode,
    pub anns: Vec<AnnPat>,
}

/// 顶层 DATA 块三元组：ground（GNode 内无 Var、pred 仅 Iri/A——解析期保证，
/// syntax-data-bad-01~06 锚）
#[derive(Debug, Clone)]
pub struct DataTriple {
    pub s: GNode,
    pub pred: Pred,
    pub o: GNode,
    pub anns: Vec<AnnPat>,
}

/// 注解项（文法 [39][61][75]：Reifier | AnnotationBlock）
#[derive(Debug, Clone)]
pub enum AnnPat {
    /// `~` reifier 简写（id 缺省 = 语义期 fresh）
    Reifier(Option<ReifierId>),
    /// `{| ... |}` 注解块（非空属性表——空块解析期拒，批 P 同口径）
    Block(Vec<PredObjects>),
}

/// reifier 标识（模式/模板位允许 Var；DATA 位禁 Var——Ctx 解析期分派）
#[derive(Debug, Clone)]
pub enum ReifierId {
    Var(String),
    Iri(NamedNode),
    BNode(String),
}

/// 谓语（体属性表位，文法 [69]：VerbPath | Var；模板/数据位 parser 收窄
/// 为 Iri/A（模板另许 Var——[86] Verb 含 VarOrIri））
#[derive(Debug, Clone)]
pub enum Pred {
    Iri(NamedNode),
    A,
    Var(String),
    /// 路径（仅体位，文法 [87-91]：序列 + 逆——无 `|`/`*`/`+`/`?`）
    Path(Path),
}

/// 路径（文法 [88-91]，嵌套保结构：`'(' Path ')'` 组与 `^` 逆）
#[derive(Debug, Clone)]
pub enum Path {
    Iri(NamedNode),
    A,
    Inverse(Box<Path>),
    Seq(Vec<Path>),
}

/// 动词（triple term / reified 内部谓语位，文法 [86]：iri | 'a' | Var）
#[derive(Debug, Clone)]
pub enum Verb {
    Iri(NamedNode),
    A,
    Var(String),
}

/// 三元组项（模式/模板位 `<<( s p o )>>`，文法 [83]：成员可含 Var——
/// 与 rena-rdf ground TripleTerm 不同构，SRL 自持）
#[derive(Debug, Clone)]
pub struct TripleTermPat {
    pub s: GNode,
    pub p: Verb,
    pub o: GNode,
}

/// reified triple 节点（`<< s p o ~r? >>`，verb 位禁路径，文法 [80-82]）
#[derive(Debug, Clone)]
pub struct ReifiedNode {
    pub s: GNode,
    pub pred: Verb,
    pub o: GNode,
    pub reifier: Option<ReifierId>,
}

/// 图节点（体/模板/数据三面共用，Ctx 解析期约束 Var/集合/属性列表出现位——
/// triple term 与 reified 内部成员位文法禁集合/属性列表/NIL，解析函数分口把关）
#[derive(Debug, Clone)]
pub enum GNode {
    Var(String),
    Iri(NamedNode),
    Literal(Literal),
    /// 空白节点标签（`_:b` / `[]`——ANON 解析期分配 fresh 标签 `_anon:N`）
    BNode(String),
    /// rdf:nil（`()` 空集合）
    Nil,
    /// 集合 `( ... )`
    Collection(Vec<GNode>),
    /// 空白节点属性列表 `[ ... ]`（结构化保留——主语=fresh bnode 的展开归语义期）
    BNodePlist(Vec<PredObjects>),
    /// 三元组项 `<<( s p o )>>`
    TripleTerm(Box<TripleTermPat>),
    /// reified triple `<< s p o ~r? >>`
    Reified(Box<ReifiedNode>),
}

/// 属性表对（`[ ... ]` 空白节点属性列表 / `{| ... |}` 注解块内容共用）：
/// 宾语各自携带注解序列
#[derive(Debug, Clone)]
pub struct PredObjects {
    pub pred: Pred,
    pub objects: Vec<(GNode, Vec<AnnPat>)>,
}

impl Pred {
    /// 谓语位变量（Var 臂）
    pub fn collect_vars(&self, out: &mut Vec<String>) {
        if let Pred::Var(v) = self {
            out.push(v.clone());
        }
    }

    /// 谓语位 IRI（依赖分析；Path 臂收集路径内全部 IRI——变量谓语 = 全可能，
    /// 保守近似由调用方处理）
    pub fn collect_iris(&self, out: &mut Vec<String>) {
        match self {
            Pred::Iri(n) => out.push(n.0.clone()),
            Pred::A => out.push(RDF_TYPE.to_string()),
            Pred::Var(_) => {}
            Pred::Path(p) => p.collect_iris(out),
        }
    }
}

impl Path {
    /// 路径内全部 IRI（依赖分析保守近似）
    pub fn collect_iris(&self, out: &mut Vec<String>) {
        match self {
            Path::Iri(n) => out.push(n.0.clone()),
            Path::A => out.push(RDF_TYPE.to_string()),
            Path::Inverse(p) => p.collect_iris(out),
            Path::Seq(ps) => ps.iter().for_each(|p| p.collect_iris(out)),
        }
    }
}

impl PredObjects {
    /// 属性表对全变量收集（谓语位 + 宾语位 + 注解序列）
    pub fn collect_vars(&self, out: &mut Vec<String>) {
        self.pred.collect_vars(out);
        for (o, anns) in &self.objects {
            o.collect_vars(out);
            for a in anns {
                a.collect_vars(out);
            }
        }
    }

    /// 属性表对全 IRI 收集
    pub fn collect_iris(&self, out: &mut Vec<String>) {
        self.pred.collect_iris(out);
        for (o, anns) in &self.objects {
            o.collect_iris(out);
            for a in anns {
                a.collect_iris(out);
            }
        }
    }
}

impl AnnPat {
    /// 注解项变量收集（reifier Var + 块内容）
    pub fn collect_vars(&self, out: &mut Vec<String>) {
        match self {
            AnnPat::Reifier(Some(ReifierId::Var(v))) => out.push(v.clone()),
            AnnPat::Reifier(_) => {}
            AnnPat::Block(pos) => pos.iter().for_each(|p| p.collect_vars(out)),
        }
    }

    /// 注解项 IRI 收集
    pub fn collect_iris(&self, out: &mut Vec<String>) {
        match self {
            AnnPat::Reifier(Some(ReifierId::Iri(n))) => out.push(n.0.clone()),
            AnnPat::Reifier(_) => {}
            AnnPat::Block(pos) => pos.iter().for_each(|p| p.collect_iris(out)),
        }
    }
}

impl GNode {
    /// 节点内出现的全部变量名（深度优先，含 triple term/reified/collection 内部）
    pub fn collect_vars(&self, out: &mut Vec<String>) {
        match self {
            GNode::Var(v) => out.push(v.clone()),
            GNode::Collection(members) => members.iter().for_each(|m| m.collect_vars(out)),
            GNode::BNodePlist(pos) => pos.iter().for_each(|p| p.collect_vars(out)),
            GNode::TripleTerm(tt) => {
                tt.s.collect_vars(out);
                if let Verb::Var(v) = &tt.p {
                    out.push(v.clone());
                }
                tt.o.collect_vars(out);
            }
            GNode::Reified(r) => {
                r.s.collect_vars(out);
                if let Verb::Var(v) = &r.pred {
                    out.push(v.clone());
                }
                r.o.collect_vars(out);
                if let Some(ReifierId::Var(v)) = &r.reifier {
                    out.push(v.clone());
                }
            }
            _ => {}
        }
    }

    /// 节点内出现的全部 IRI（依赖分析保守近似用；含 triple term/reified 内部谓语位）
    pub fn collect_iris(&self, out: &mut Vec<String>) {
        match self {
            GNode::Iri(n) => out.push(n.0.clone()),
            GNode::Collection(members) => members.iter().for_each(|m| m.collect_iris(out)),
            GNode::BNodePlist(pos) => pos.iter().for_each(|p| p.collect_iris(out)),
            GNode::TripleTerm(tt) => {
                tt.s.collect_iris(out);
                if let Verb::Iri(n) = &tt.p {
                    out.push(n.0.clone());
                }
                tt.o.collect_iris(out);
            }
            GNode::Reified(r) => {
                r.s.collect_iris(out);
                if let Verb::Iri(n) = &r.pred {
                    out.push(n.0.clone());
                }
                r.o.collect_iris(out);
            }
            _ => {}
        }
    }

    /// 是否含/产生空白节点（分层 run-once 判定：bnode 产头 = run-once）。
    /// 批 S2 求值面校准（srl064 捕获）：**非空集合实例化必产 fresh 胞元
    /// bnode**（first/rest 链），reified 无显式 reifier 必产 fresh reifier——
    /// 二者同计，否则 run-once 误判为 general 致 do-while 发散（护栏实证）。
    pub fn has_bnode(&self) -> bool {
        match self {
            GNode::BNode(_) => true,
            // 非空集合 = 胞元 fresh bnode 产头（成员递归同计）
            GNode::Collection(members) => {
                !members.is_empty() || members.iter().any(GNode::has_bnode)
            }
            // 属性列表主语本身是 fresh bnode（`[ ... ]` 结构语义）
            GNode::BNodePlist(_) => true,
            GNode::TripleTerm(tt) => tt.s.has_bnode() || tt.o.has_bnode(),
            GNode::Reified(r) => {
                r.s.has_bnode()
                    || r.o.has_bnode()
                    // 无显式 reifier = 语义期 fresh bnode；显式 bnode 标签同
                    || r.reifier.is_none()
                    || matches!(&r.reifier, Some(ReifierId::BNode(_)))
            }
            _ => false,
        }
    }

    /// 是否含带变量的 triple term（分层：模板侧含变量 triple term 若成环可致无限嵌套，
    /// 须标为 closed 边——stratification-bad-06/07 锚）
    pub fn has_var_triple_term(&self) -> bool {
        match self {
            GNode::TripleTerm(_) => {
                let mut vars = Vec::new();
                self.collect_vars(&mut vars);
                !vars.is_empty()
            }
            GNode::Collection(ms) => ms.iter().any(GNode::has_var_triple_term),
            GNode::BNodePlist(pos) => pos
                .iter()
                .any(|po| po.objects.iter().any(|(o, _)| o.has_var_triple_term())),
            GNode::Reified(r) => r.s.has_var_triple_term() || r.o.has_var_triple_term(),
            _ => false,
        }
    }
}

/// 表达式（文法 [106-121]：SPARQL §17 子集 + 1.2 增补函族）
#[derive(Debug, Clone)]
pub enum Expr {
    Var(String),
    /// iri 项（非函数调用形态，文法 [116] iriOrFunction 无 ArgList 臂）
    Iri(NamedNode),
    Literal(Literal),
    /// 表达式位三元组项 `<<( s p o )>>`（文法 [117-119]）
    TripleTerm(Box<ExprTripleTerm>),
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Eq(Box<Expr>, Box<Expr>),
    Ne(Box<Expr>, Box<Expr>),
    Lt(Box<Expr>, Box<Expr>),
    Gt(Box<Expr>, Box<Expr>),
    Le(Box<Expr>, Box<Expr>),
    Ge(Box<Expr>, Box<Expr>),
    /// IN / NOT IN 列表
    In {
        negated: bool,
        expr: Box<Expr>,
        list: Vec<Expr>,
    },
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    /// 一元 `-` / `+` / `!`
    Neg(Box<Expr>),
    Pos(Box<Expr>),
    Not(Box<Expr>),
    /// 内建函数（文法 [121] 枚举名，规范化为大写——关键字大小写不敏感口径）
    Builtin(&'static str, Vec<Expr>),
    /// 自由函数调用 iri(args)
    Call(NamedNode, Vec<Expr>),
}

/// 表达式位三元组项（文法 [117]）
#[derive(Debug, Clone)]
pub struct ExprTripleTerm {
    pub s: Expr,
    pub p: Expr,
    pub o: Expr,
}

impl Expr {
    /// 表达式内变量收集（良构性：FILTER/SET 变量 ⊆ V_{i-1} 判定）
    pub fn collect_vars(&self, out: &mut Vec<String>) {
        match self {
            Expr::Var(v) => out.push(v.clone()),
            Expr::TripleTerm(tt) => {
                tt.s.collect_vars(out);
                tt.p.collect_vars(out);
                tt.o.collect_vars(out);
            }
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
            | Expr::Div(a, b) => {
                a.collect_vars(out);
                b.collect_vars(out);
            }
            Expr::In { expr, list, .. } => {
                expr.collect_vars(out);
                list.iter().for_each(|e| e.collect_vars(out));
            }
            Expr::Neg(a) | Expr::Pos(a) | Expr::Not(a) => a.collect_vars(out),
            Expr::Builtin(_, args) | Expr::Call(_, args) => {
                args.iter().for_each(|e| e.collect_vars(out));
            }
            Expr::Iri(_) | Expr::Literal(_) => {}
        }
    }
}
