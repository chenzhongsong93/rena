//! SPARQL AST（批 D 扩展全形态；P0 TermPat/TriplePat/SelectQuery 保留兼容）
//!
//! AST 贴近语法（含 `Sequence`/`Optional{left,right}`），Algebra 贴近执行（见 algebra 模块）。
//! 功能详细设计 §3.2；批 D 子计划 ADR-D1/ADR-D2。
//! 批 H T2 审查修复（评审 I-2）：在域变量收集（`Query::in_scope_vars` /
//! `Query::select_projection_vars`）归属本模块——它是对 AST 的语义遍历
//! （`SELECT *` 的 head.vars 展开语义，SPARQL 1.2 草案 §18.2.1 in-scope 规则），
//! 非 HTTP 层私有逻辑；rena-fuseki routes 仅调用，纯追加公开 API 不动既有签名（ADR-H2 兼容）。

use super::admitted_term81_candidate::{NamedNode, Term};
use super::parse_admission81_candidate::ParseBox as Box;
use super::parse_admission81_candidate::{check_on, CloneOn, ParseAdmission, ParseResult};

/// 三元组模式中的主语/宾语项
#[derive(Debug, PartialEq)]
pub enum TermPat {
    Var(String),
    Iri(String),
    /// 字面量：lexical + datatype + lang（批 D 扩展 datatype/lang，P0 解析点恒 None）
    /// 批 P（ADR-P1）：第 4 槽位 = RDF 1.2 base direction（`@en--ltr` → lang="en"
    /// + dir=Some(Ltr) 归一，摄入边界 = parser parse_literal / GSP 装载面）
    Literal(
        String,
        Option<NamedNode>,
        Option<String>,
        Option<rena_rdf::term::BaseDir>,
    ),
    /// 批 Q1（ADR-Q2）：triple term 模式项 `<<( s p o )>>`——三员可为变量/ground/
    /// 嵌套（BGP 匹配 triple term 值；VALUES 数据项；BIND 位 = TRIPLE() 糖在
    /// parser 表达式层处理）
    TripleTerm(Box<TripleTermPat>),
    /// 批 Q1（ADR-Q2）：reified triple 项位 `<< s p o >>`——匹配语义 = reifier
    /// join（exec 端 bind_pat 双约束）；CONSTRUCT/INSERT 模板位 = 每解 fresh
    /// reifier 构造（ADR-Q3）
    Reified(Box<ReifiedTriplePat>),
    BlankNode(String),
}

impl TermPat {
    /// Iri 项返回其 IRI 字符串，其余返回 None
    pub fn o_iri(&self) -> Option<&str> {
        if let TermPat::Iri(s) = self {
            Some(s)
        } else {
            None
        }
    }
}

/// 三元组模式（批 D：谓语升级为 PredicatePat，支持属性路径）
#[derive(Debug, PartialEq)]
pub struct TriplePat {
    pub s: TermPat,
    pub p: PredicatePat,
    pub o: TermPat,
}

/// 谓语位：具名 IRI 或属性路径
#[derive(Debug, PartialEq)]
pub enum PredicatePat {
    Iri(String),
    Path(PathExpr),
}

/// 属性路径表达式（SPARQL 1.1 Property Path，批 D T6 执行）
#[derive(Debug, PartialEq)]
pub enum PathExpr {
    Iri(String),
    Sequence(Box<PathExpr>, Box<PathExpr>),
    Inverse(Box<PathExpr>),
    ZeroOrOne(Box<PathExpr>),
    ZeroOrMore(Box<PathExpr>),
    OneOrMore(Box<PathExpr>),
    Alternative(Box<PathExpr>, Box<PathExpr>),
    /// 否定属性集（NegatedPropertySet，批 J T3，SPARQL §9.1/§18.5.1）：
    /// `!(iri|^iri|...)` 拆直向/逆向两类——direct 存直向谓词、inverse 存逆向
    /// 谓词（`a` 关键字即 rdf:type，解析期展开）；求值 = 原方向排除 direct
    /// 谓词的边 ∪ 逆方向排除 inverse 谓词的边（§18.2.2.4 翻译表：
    /// alt(NPS(direct), inv(NPS(inverse)))）；空否定集解析期已拒
    Negated {
        direct: Vec<NamedNode>,
        inverse: Vec<NamedNode>,
    },
}

/// 查询形态（SELECT/ASK/CONSTRUCT/DESCRIBE）
#[derive(Debug, PartialEq)]
pub enum QueryForm {
    Select {
        projection: Vec<String>,
        distinct: bool,
        reduced: bool,
    },
    Ask,
    Construct {
        template: Vec<TriplePat>,
    },
    Describe {
        targets: Vec<TermPat>,
    },
}

/// FROM / FROM NAMED 数据集子句（IRI 字符串，翻译期升级为 NamedNode）
#[derive(Debug, Default, PartialEq)]
pub struct DatasetClause {
    pub default: Vec<String>,
    pub named: Vec<String>,
}

/// GRAPH 子句的图引用
#[derive(Debug, PartialEq)]
pub enum GraphRef {
    Default,
    Named(String),
    Variable(String),
}

/// 组图模式（语法层，保留 Sequence/Optional 等语法结构）
#[derive(Debug, PartialEq)]
pub enum GroupGraphPattern {
    Bgp(Vec<TriplePat>),
    Filter {
        expr: Expr,
        inner: Box<GroupGraphPattern>,
    },
    Optional {
        left: Box<GroupGraphPattern>,
        right: Box<GroupGraphPattern>,
        filter: Option<Expr>,
    },
    Union {
        left: Box<GroupGraphPattern>,
        right: Box<GroupGraphPattern>,
    },
    Minus {
        left: Box<GroupGraphPattern>,
        right: Box<GroupGraphPattern>,
    },
    Graph {
        graph: GraphRef,
        inner: Box<GroupGraphPattern>,
    },
    Values {
        vars: Vec<String>,
        rows: Vec<Vec<Option<TermPat>>>,
    },
    Subquery {
        query: Box<Query>,
        projection: Vec<String>,
    },
    Group {
        inner: Box<GroupGraphPattern>,
        group_vars: Vec<String>,
        aggregations: Vec<(String, AggExpr)>,
    },
    Bind {
        inner: Box<GroupGraphPattern>,
        var: String,
        expr: Expr,
    },
    Service {
        silent: bool,
        endpoint: TermPat,
        inner: Box<GroupGraphPattern>,
    },
    Sequence(Vec<GroupGraphPattern>),
}

/// ReifiedTriple 载荷（三员 TermPat，批 Q1：可嵌套 TripleTerm/Reified）
/// 批 Q1-T5c：trail = `(~ reifier | {| block |})*` 尾序列（查询面 SPARQL 1.2
/// ReifiedTripleExpression——annotation-reifier 套件族）；block 内容挂最近
/// reifier（无则 fresh——与数据面 Turtle 同构语义）
#[derive(Debug, PartialEq)]
pub struct ReifiedTriplePat {
    pub s: TermPat,
    pub p: TermPat,
    pub o: TermPat,
    pub trail: Vec<ReifiedTrail>,
}

/// reified 尾序列元素
#[derive(Debug, PartialEq)]
pub enum ReifiedTrail {
    /// `~ term`（term = var/iri/bnode）
    Reifier(TermPat),
    /// `{| predicateObjectList |}`（成员 TriplePat 由 parse 期构建）
    Block(Vec<TriplePat>),
}

/// TripleTerm 模式载荷（批 Q1 / ADR-Q2）
#[derive(Debug, PartialEq)]
pub struct TripleTermPat {
    pub s: TermPat,
    pub p: TermPat,
    pub o: TermPat,
}

/// 过滤器/绑定表达式（语法层：变量为 String，函数 IRI 为 String）
#[derive(Debug, PartialEq)]
pub enum Expr {
    Variable(String),
    Term(Term),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Eq(Box<Expr>, Box<Expr>),
    Ne(Box<Expr>, Box<Expr>),
    Lt(Box<Expr>, Box<Expr>),
    Le(Box<Expr>, Box<Expr>),
    Gt(Box<Expr>, Box<Expr>),
    Ge(Box<Expr>, Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    FunctionCall { iri: String, args: Vec<Expr> },
    Exists(Box<GroupGraphPattern>),
    NotExists(Box<GroupGraphPattern>),
}

/// 聚合表达式
#[derive(Debug, PartialEq)]
pub enum AggExpr {
    Count {
        distinct: bool,
        expr: Option<Box<Expr>>,
    },
    Sum {
        distinct: bool,
        expr: Box<Expr>,
    },
    Min {
        distinct: bool,
        expr: Box<Expr>,
    },
    Max {
        distinct: bool,
        expr: Box<Expr>,
    },
    Avg {
        distinct: bool,
        expr: Box<Expr>,
    },
    GroupConcat {
        distinct: bool,
        expr: Box<Expr>,
        separator: Option<String>,
    },
    Sample {
        distinct: bool,
        expr: Box<Expr>,
    },
}

/// 完整查询（批 D T2 解析器产出；P0 parse_select 仍返回 SelectQuery）
/// PartialEq：Subquery 内嵌 Box<Query> 且 GroupGraphPattern 派生 PartialEq
#[derive(Debug, PartialEq)]
pub struct Query {
    pub form: QueryForm,
    pub pattern: GroupGraphPattern,
    pub dataset: DatasetClause,
    pub order_by: Vec<(Expr, bool)>, // bool = asc
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// P0 兼容别名（parse_select 仍返回 SelectQuery，T2 重写 parse_query 返回 Query）
#[derive(Debug)]
pub struct SelectQuery {
    pub projection: Vec<String>,
    pub bgp: Vec<TriplePat>,
}

/// SPARQL 1.1 Update 请求（一个或多个操作；操作间 `;` 必需、仅末尾可省/可带单个，I1；
/// 操作间可夹序言——collect_prologue 全局收集，M4）
#[derive(Debug, PartialEq)]
pub struct Update {
    pub operations: Vec<UpdateOperation>,
}

/// Update 操作（SPARQL 1.1 Update §3 全操作）
#[allow(
    clippy::large_enum_variant,
    reason = "Preserve the inline update pattern and its allocation accounting"
)]
#[derive(Debug, PartialEq)]
pub enum UpdateOperation {
    /// INSERT DATA { quads }（ground，解析期校验无变量/无 GRAPH ?v）
    InsertData {
        quads: Vec<QuadPat>,
    },
    /// DELETE DATA { quads }（ground，同校验）
    DeleteData {
        quads: Vec<QuadPat>,
    },
    /// DELETE WHERE { quads }（模板即 WHERE 模式；模板 bnode 解析期 Parse 拒绝，ADR-E3/C2）
    DeleteWhere {
        quads: Vec<QuadPat>,
    },
    /// [WITH g] DELETE {..} [INSERT {..}] WHERE {..} / INSERT {..} WHERE {..}
    /// （delete/insert 可一空、不可均空；WITH 与 USING 可共存——文法 [32] Modify 允许，
    /// syntax-update-32 正语法背书；执行侧 WITH 优先于 USING，ADR-E6/I2）
    Modify {
        with: Option<String>,
        delete: Vec<QuadPat>,
        insert: Vec<QuadPat>,
        using: Vec<String>,
        using_named: Vec<String>,
        where_pattern: GroupGraphPattern,
    },
    /// LOAD [SILENT] <iri> [INTO [GRAPH] <iri>]
    Load {
        silent: bool,
        source: String,
        dest: Option<String>,
    },
    Clear {
        silent: bool,
        target: GraphTarget,
    },
    Drop {
        silent: bool,
        target: GraphTarget,
    },
    Create {
        silent: bool,
        graph: String,
    },
    Copy {
        silent: bool,
        source: GraphRefLit,
        dest: GraphRefLit,
    },
    Move {
        silent: bool,
        source: GraphRefLit,
        dest: GraphRefLit,
    },
    Add {
        silent: bool,
        source: GraphRefLit,
        dest: GraphRefLit,
    },
}

/// CLEAR/DROP 图目标（文法 GraphRefAll：GRAPH iri | DEFAULT | NAMED | ALL）
#[derive(Debug, PartialEq)]
pub enum GraphTarget {
    Default,
    Named,
    All,
    Graph(String),
}

/// COPY/MOVE/ADD 图源/目标（文法 GraphOrDefault：DEFAULT | GRAPH? iri）
#[derive(Debug, PartialEq)]
pub enum GraphRefLit {
    Default,
    Graph(String),
}

/// quad 模板：GRAPH 限定的三元组模板。
/// g=None = 默认图（Modify 带 WITH 时为活动图，执行期套用 ADR-E6）；
/// GRAPH ?v 仅模板（QuadPattern）允许，DATA 块（QuadData）解析期拒绝。
#[derive(Debug, PartialEq)]
pub struct QuadPat {
    pub g: Option<TermPat>,
    pub triple: TriplePat,
}

macro_rules! clone_struct {
    ($name:ident{$($field:ident),*})=>{impl CloneOn for $name{fn clone_on<A:ParseAdmission>(&self,a:&A)->ParseResult<Self,A>{check_on(a)?;Ok(Self{$($field:self.$field.clone_on(a)?),*})}}};
}
macro_rules! clone_enum {
    ($name:ident { $($variant:ident ( $($field:ident),+ ) ),* ; $($structured:ident { $($member:ident),+ }),* ; $($unit:ident),* }) => {
        impl CloneOn for $name { fn clone_on<A:ParseAdmission>(&self,a:&A)->ParseResult<Self,A>{check_on(a)?;match self {
            $(Self::$variant($($field),+)=>Ok(Self::$variant($($field.clone_on(a)?),+)),)*
            $(Self::$structured{$($member),+}=>Ok(Self::$structured{$($member:$member.clone_on(a)?),+}),)*
            $(Self::$unit=>Ok(Self::$unit),)*
        }}}
    };
}
clone_struct!(TriplePat { s, p, o });
clone_struct!(TripleTermPat { s, p, o });
clone_struct!(ReifiedTriplePat { s, p, o, trail });
clone_struct!(DatasetClause { default, named });
clone_struct!(Query {
    form,
    pattern,
    dataset,
    order_by,
    limit,
    offset
});
clone_struct!(SelectQuery { projection, bgp });
clone_struct!(Update { operations });
clone_struct!(QuadPat { g, triple });
clone_enum!(TermPat{Var(v),Iri(v),Literal(v,d,l,b),TripleTerm(v),Reified(v),BlankNode(v);;});
clone_enum!(PredicatePat{Iri(v),Path(v);;});
clone_enum!(PathExpr{Iri(v),Sequence(l,r),Inverse(v),ZeroOrOne(v),ZeroOrMore(v),OneOrMore(v),Alternative(l,r);Negated{direct,inverse};});
clone_enum!(QueryForm{;Select{projection,distinct,reduced},Construct{template},Describe{targets};Ask});
clone_enum!(GraphRef{Named(v),Variable(v);;Default});
clone_enum!(GroupGraphPattern{Bgp(v),Sequence(v);Filter{expr,inner},Optional{left,right,filter},Union{left,right},Minus{left,right},Graph{graph,inner},Values{vars,rows},Subquery{query,projection},Group{inner,group_vars,aggregations},Bind{inner,var,expr},Service{silent,endpoint,inner};});
clone_enum!(ReifiedTrail{Reifier(v),Block(v);;});
clone_enum!(Expr{Variable(v),Term(v),And(l,r),Or(l,r),Not(v),Eq(l,r),Ne(l,r),Lt(l,r),Le(l,r),Gt(l,r),Ge(l,r),Add(l,r),Sub(l,r),Mul(l,r),Div(l,r),Exists(v),NotExists(v);FunctionCall{iri,args};});
clone_enum!(AggExpr{;Count{distinct,expr},Sum{distinct,expr},Min{distinct,expr},Max{distinct,expr},Avg{distinct,expr},GroupConcat{distinct,expr,separator},Sample{distinct,expr};});
clone_enum!(GraphTarget{Graph(v);;Default,Named,All});
clone_enum!(GraphRefLit{Graph(v);;Default});
clone_enum!(UpdateOperation{;InsertData{quads},DeleteData{quads},DeleteWhere{quads},Modify{with,delete,insert,using,using_named,where_pattern},Load{silent,source,dest},Clear{silent,target},Drop{silent,target},Create{silent,graph},Copy{silent,source,dest},Move{silent,source,dest},Add{silent,source,dest};});

pub fn pattern_in_scope_vars<A: ParseAdmission>(
    a: &A,
    pat: &GroupGraphPattern,
) -> ParseResult<Vec<String>, A> {
    enum Work<'a> {
        Pat(&'a GroupGraphPattern),
        Var(&'a str),
    }
    let mut vars = Vec::new();
    let mut stack = Vec::new();
    super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(pat))?;
    while let Some(work) = stack.pop() {
        check_on(a)?;
        let p = match work {
            Work::Var(v) => {
                push_var_on(a, &mut vars, v)?;
                continue;
            }
            Work::Pat(p) => p,
        };
        match p {
            GroupGraphPattern::Bgp(triples) => {
                for t in triples {
                    if let TermPat::Var(v) = &t.s {
                        push_var_on(a, &mut vars, v)?;
                    }
                    if let PredicatePat::Path(PathExpr::Iri(p)) = &t.p {
                        if let Some(v) = p.strip_prefix('?') {
                            push_var_on(a, &mut vars, v)?;
                        }
                    }
                    if let TermPat::Var(v) = &t.o {
                        push_var_on(a, &mut vars, v)?;
                    }
                    term_vars_on(a, &t.s, &mut vars)?;
                    term_vars_on(a, &t.o, &mut vars)?;
                }
            }
            GroupGraphPattern::Filter { inner, .. }
            | GroupGraphPattern::Service { inner, .. }
            | GroupGraphPattern::Minus { left: inner, .. } => {
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(inner))?
            }
            GroupGraphPattern::Optional { left, right, .. }
            | GroupGraphPattern::Union { left, right } => {
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(right))?;
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(left))?;
            }
            GroupGraphPattern::Graph { graph, inner } => {
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(inner))?;
                if let GraphRef::Variable(v) = graph {
                    super::parse_admission81_candidate::push_on(a, &mut stack, Work::Var(v))?;
                }
            }
            GroupGraphPattern::Values { vars: values, .. } => {
                for v in values {
                    push_var_on(a, &mut vars, v)?;
                }
            }
            GroupGraphPattern::Subquery { query, projection } => {
                for v in projection {
                    if v == "*" {
                        for inner in query.in_scope_vars_on(a)? {
                            push_var_on(a, &mut vars, &inner)?;
                        }
                    } else {
                        push_var_on(a, &mut vars, v)?;
                    }
                }
            }
            GroupGraphPattern::Group {
                group_vars,
                aggregations,
                ..
            } => {
                for v in group_vars {
                    push_var_on(a, &mut vars, v)?;
                }
                for (v, _) in aggregations {
                    push_var_on(a, &mut vars, v)?;
                }
            }
            GroupGraphPattern::Bind { inner, var, .. } => {
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Var(var))?;
                super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(inner))?;
            }
            GroupGraphPattern::Sequence(parts) => {
                for p in parts.iter().rev() {
                    super::parse_admission81_candidate::push_on(a, &mut stack, Work::Pat(p))?;
                }
            }
        }
    }
    Ok(vars)
}
fn push_var_on<A: ParseAdmission>(a: &A, vars: &mut Vec<String>, v: &str) -> ParseResult<(), A> {
    for old in vars.iter() {
        check_on(a)?;
        if old == v {
            return Ok(());
        }
    }
    super::parse_admission81_candidate::push_on(
        a,
        vars,
        super::parse_admission81_candidate::text_on(a, v)?,
    )
}
fn term_vars_on<A: ParseAdmission>(
    a: &A,
    term: &TermPat,
    vars: &mut Vec<String>,
) -> ParseResult<(), A> {
    check_on(a)?;
    match term {
        TermPat::Var(v) => push_var_on(a, vars, v)?,
        TermPat::TripleTerm(t) => {
            for child in [&t.s, &t.p, &t.o] {
                term_vars_on(a, child, vars)?;
            }
        }
        TermPat::Reified(t) => {
            for child in [&t.s, &t.p, &t.o] {
                term_vars_on(a, child, vars)?;
            }
        }
        _ => {}
    }
    Ok(())
}
impl Query {
    pub fn in_scope_vars_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Vec<String>, A> {
        let mut vars = pattern_in_scope_vars(a, &self.pattern)?;
        vars.retain(|v| !v.starts_with("__rena"));
        check_on(a)?;
        Ok(vars)
    }
    pub fn select_projection_vars_on<A: ParseAdmission>(
        &self,
        a: &A,
    ) -> ParseResult<Option<Vec<String>>, A> {
        match &self.form {
            QueryForm::Select { projection, .. } if !projection.iter().any(|v| v == "*") => {
                Ok(Some(projection.clone_on(a)?))
            }
            QueryForm::Select { .. } => Ok(Some(self.in_scope_vars_on(a)?)),
            _ => {
                check_on(a)?;
                Ok(None)
            }
        }
    }
}
