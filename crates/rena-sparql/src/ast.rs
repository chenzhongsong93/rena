//! SPARQL AST（批 D 扩展全形态；P0 TermPat/TriplePat/SelectQuery 保留兼容）
//!
//! AST 贴近语法（含 `Sequence`/`Optional{left,right}`），Algebra 贴近执行（见 algebra 模块）。
//! 功能详细设计 §3.2；批 D 子计划 ADR-D1/ADR-D2。
//! 批 H T2 审查修复（评审 I-2）：在域变量收集（`Query::in_scope_vars` /
//! `Query::select_projection_vars`）归属本模块——它是对 AST 的语义遍历
//! （`SELECT *` 的 head.vars 展开语义，SPARQL 1.2 草案 §18.2.1 in-scope 规则），
//! 非 HTTP 层私有逻辑；rena-fuseki routes 仅调用，纯追加公开 API 不动既有签名（ADR-H2 兼容）。

use rena_rdf::term::{NamedNode, Term};

/// 三元组模式中的主语/宾语项
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
pub struct TriplePat {
    pub s: TermPat,
    pub p: PredicatePat,
    pub o: TermPat,
}

/// 谓语位：具名 IRI 或属性路径
#[derive(Debug, Clone, PartialEq)]
pub enum PredicatePat {
    Iri(String),
    Path(PathExpr),
}

/// 属性路径表达式（SPARQL 1.1 Property Path，批 D T6 执行）
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DatasetClause {
    pub default: Vec<String>,
    pub named: Vec<String>,
}

/// GRAPH 子句的图引用
#[derive(Debug, Clone, PartialEq)]
pub enum GraphRef {
    Default,
    Named(String),
    Variable(String),
}

/// 组图模式（语法层，保留 Sequence/Optional 等语法结构）
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
pub struct ReifiedTriplePat {
    pub s: TermPat,
    pub p: TermPat,
    pub o: TermPat,
    pub trail: Vec<ReifiedTrail>,
}

/// reified 尾序列元素
#[derive(Debug, Clone, PartialEq)]
pub enum ReifiedTrail {
    /// `~ term`（term = var/iri/bnode）
    Reifier(TermPat),
    /// `{| predicateObjectList |}`（成员 TriplePat 由 parse 期构建）
    Block(Vec<TriplePat>),
}

/// TripleTerm 模式载荷（批 Q1 / ADR-Q2）
#[derive(Debug, Clone, PartialEq)]
pub struct TripleTermPat {
    pub s: TermPat,
    pub p: TermPat,
    pub o: TermPat,
}

/// 过滤器/绑定表达式（语法层：变量为 String，函数 IRI 为 String）
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub form: QueryForm,
    pub pattern: GroupGraphPattern,
    pub dataset: DatasetClause,
    pub order_by: Vec<(Expr, bool)>, // bool = asc
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// P0 兼容别名（parse_select 仍返回 SelectQuery，T2 重写 parse_query 返回 Query）
#[derive(Debug, Clone)]
pub struct SelectQuery {
    pub projection: Vec<String>,
    pub bgp: Vec<TriplePat>,
}

impl Query {
    /// 在域变量收集（首次出现序）——`SELECT *` 的 head.vars 展开语义
    /// （批 H T2/ADR-H2；SPARQL 1.2 草案 §18.2.1 in-scope 规则）。
    ///
    /// 严禁从结果行反推——空结果集零行即零变量信息，反推无解。
    /// MINUS 右侧独有变量不在域（右侧仅作剔除判定，SPARQL 1.2 草案明确排除，Jena 同口径）。
    pub fn in_scope_vars(&self) -> Vec<String> {
        // 批 Q1（ADR-Q2）：translate 脱糖 fresh 变量（__rena 前缀）不得入投影面
        //（SELECT * 泄漏 = eval 套件 actual 多出 __rena_reif_N 列锚）
        pattern_in_scope_vars(&self.pattern)
            .into_iter()
            .filter(|v| !v.starts_with("__rena"))
            .collect()
    }

    /// SELECT 投影变量（head.vars 语义）：非 `*` 投影用书写原序；投影含 `*`
    /// （含 `SELECT * ?s` 混合形态——parser 未拒绝混合投影，guard 兜住）回退在域变量收集。
    /// 非 SELECT 形态返回 None（调用方按协议错误处理，不得静默产空 vars）。
    pub fn select_projection_vars(&self) -> Option<Vec<String>> {
        match &self.form {
            QueryForm::Select { projection, .. } if !projection.iter().any(|v| v == "*") => {
                Some(projection.clone())
            }
            QueryForm::Select { .. } => Some(self.in_scope_vars()),
            _ => None,
        }
    }
}

/// 变量首次出现序收集辅助：去重保序追加
fn push_var(vars: &mut Vec<String>, v: &str) {
    if !vars.iter().any(|x| x == v) {
        vars.push(v.to_string());
    }
}

/// 组图模式在域变量收集（首次出现序）——SPARQL 1.1 §18.2.1 在域变量表
/// （批 J T4：由私有 collect_pattern_vars 提升为公开 API——静态作用域校验 pass
/// （parser.rs check_query_scope）复用；语义与 Query::in_scope_vars 完全一致，
/// 零行为变化）。
pub fn pattern_in_scope_vars(pat: &GroupGraphPattern) -> Vec<String> {
    let mut vars = Vec::new();
    collect_pattern_vars(pat, &mut vars);
    vars
}

/// 显式栈迭代遍历组图模式收集在域变量（首次出现序）：
/// - Bgp：逐项按「主语→谓语变量→宾语」序（与 parse_select `*` 展开同序）；变量谓语在
///   AST 中编码为 `PredicatePat::Path(PathExpr::Iri("?name"))` 占位，按 `?` 前缀识别收集；
/// - Filter/Optional/Union/Graph/Bind/Service/Sequence：递归子模式
///   （Filter 表达式内变量不引入作用域，EXISTS 内层同理不递归——其变量不在外层域内）；
/// - Minus：只递归左侧——右侧独有变量不在域（SPARQL 1.2 草案明确排除，Jena 同口径）；
/// - Values：vars 列即在域变量；
/// - Subquery：投影列即在域变量；投影含 `*`（parser 对内层 `SELECT *` 保留字面 `"*"`）
///   时递归内层 query 做同样的在域收集——直传 `"*"` 会产出 head.vars=["*"] 的
///   W3C 协议错误响应且绑定数据被 vars 过滤静默丢失（批 H T2 审查 I-1）；
/// - Group（GROUP BY）：在域变量 = 分组变量 + 聚合产出变量（组内明细变量已聚合出域，
///   不递归 inner）。
///
/// 批 Q1b：显式工作栈迭代化——左深 Bind 脊柱（parser 预算 10_000 档）在 2MB 测试
/// 线程下递归收集帧溢出（spq_k_budget_bind_10k_full_pipeline_ok 回归锚；批 K 脊柱
/// 迭代化同纪律）。工作项逆序压栈保持「首次出现序」逐字一致；Subquery 臂递归内层
/// query 保持（子查询实层封顶 12，帧数有界）；项位变量收集（collect_term_pat_vars）
/// 深度受项嵌套约束、帧小，保持递归逐字。
fn collect_pattern_vars(pat: &GroupGraphPattern, vars: &mut Vec<String>) {
    enum Work<'a> {
        Pat(&'a GroupGraphPattern),
        PushVar(&'a str),
    }
    let mut stack = vec![Work::Pat(pat)];
    while let Some(w) = stack.pop() {
        let p = match w {
            Work::PushVar(v) => {
                push_var(vars, v);
                continue;
            }
            Work::Pat(p) => p,
        };
        match p {
            GroupGraphPattern::Bgp(triples) => {
                for tp in triples {
                    if let TermPat::Var(v) = &tp.s {
                        push_var(vars, v);
                    }
                    if let PredicatePat::Path(PathExpr::Iri(s)) = &tp.p {
                        if let Some(v) = s.strip_prefix('?') {
                            push_var(vars, v);
                        }
                    }
                    if let TermPat::Var(v) = &tp.o {
                        push_var(vars, v);
                    }
                    // 批 Q1：TripleTerm/Reified 项位内变量（顶层三员之后——c2 顺序锁保持）
                    collect_term_pat_vars(&tp.s, vars);
                    collect_term_pat_vars(&tp.o, vars);
                }
            }
            GroupGraphPattern::Filter { inner, .. } | GroupGraphPattern::Service { inner, .. } => {
                stack.push(Work::Pat(inner));
            }
            GroupGraphPattern::Optional { left, right, .. }
            | GroupGraphPattern::Union { left, right } => {
                stack.push(Work::Pat(right));
                stack.push(Work::Pat(left));
            }
            GroupGraphPattern::Minus { left, .. } => {
                stack.push(Work::Pat(left));
            }
            GroupGraphPattern::Graph { graph, inner } => {
                stack.push(Work::Pat(inner));
                if let GraphRef::Variable(v) = graph {
                    stack.push(Work::PushVar(v));
                }
            }
            GroupGraphPattern::Values { vars: vs, .. } => {
                for v in vs {
                    push_var(vars, v);
                }
            }
            GroupGraphPattern::Subquery { query, projection } => {
                for v in projection {
                    if v == "*" {
                        for iv in query.in_scope_vars() {
                            push_var(vars, &iv);
                        }
                    } else {
                        push_var(vars, v);
                    }
                }
            }
            GroupGraphPattern::Group {
                group_vars,
                aggregations,
                ..
            } => {
                for v in group_vars {
                    push_var(vars, v);
                }
                for (name, _) in aggregations {
                    push_var(vars, name);
                }
            }
            GroupGraphPattern::Bind { inner, var, .. } => {
                stack.push(Work::PushVar(var));
                stack.push(Work::Pat(inner));
            }
            GroupGraphPattern::Sequence(pats) => {
                for p in pats.iter().rev() {
                    stack.push(Work::Pat(p));
                }
            }
        }
    }
}

/// SPARQL 1.1 Update 请求（一个或多个操作；操作间 `;` 必需、仅末尾可省/可带单个，I1；
/// 操作间可夹序言——collect_prologue 全局收集，M4）
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub operations: Vec<UpdateOperation>,
}

/// Update 操作（SPARQL 1.1 Update §3 全操作）
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
pub enum GraphTarget {
    Default,
    Named,
    All,
    Graph(String),
}

/// COPY/MOVE/ADD 图源/目标（文法 GraphOrDefault：DEFAULT | GRAPH? iri）
#[derive(Debug, Clone, PartialEq)]
pub enum GraphRefLit {
    Default,
    Graph(String),
}

/// quad 模板：GRAPH 限定的三元组模板。
/// g=None = 默认图（Modify 带 WITH 时为活动图，执行期套用 ADR-E6）；
/// GRAPH ?v 仅模板（QuadPattern）允许，DATA 块（QuadData）解析期拒绝。
#[derive(Debug, Clone, PartialEq)]
pub struct QuadPat {
    pub g: Option<TermPat>,
    pub triple: TriplePat,
}

/// 项位模式变量收集（批 Q1：TripleTerm/Reified 三员递归下钻——含成员 Var 本体）
fn collect_term_pat_vars(t: &TermPat, vars: &mut Vec<String>) {
    let members: Option<(&TermPat, &TermPat, &TermPat)> = match t {
        TermPat::Var(v) => {
            push_var(vars, v);
            None
        }
        TermPat::TripleTerm(tt) => Some((&tt.s, &tt.p, &tt.o)),
        TermPat::Reified(tt) => Some((&tt.s, &tt.p, &tt.o)),
        _ => None,
    };
    if let Some((a, b, c)) = members {
        for m in [a, b, c] {
            collect_term_pat_vars(m, vars);
        }
    }
}

#[cfg(test)]
mod tests {
    //! 深审 C-2：`in_scope_vars` / `select_projection_vars` / `collect_pattern_vars`
    //! 逐 GraphPattern 变体单测矩阵（修复前零单元测试，仅 HTTP 层间接覆盖 4 分支，
    //! Union 右支/Optional 右支/Filter/Graph 变量/Values/Group/Bind/Service/Sequence/
    //! Subquery 非*投影 10 分支裸奔）。锁定收集语义 = 实现在域语义：
    //! 首次出现序、去重保序；Minus 右支/Filter 表达式/Group 内层明细不引入作用域。
    //!
    //! 变体→测试映射：
    //! Bgp→c2_bgp_*（含谓语变量与去重顺序）、Filter→c2_filter_*、Optional→c2_optional、
    //! Union→c2_union、Minus→c2_minus、Graph→c2_graph_*、Values→c2_values、
    //! Subquery→c2_subquery_*（*递归/显式投影）、Group→c2_group、Bind→c2_bind、
    //! Service→c2_service、Sequence→c2_sequence；select_projection_vars→c2_proj_*。

    use super::*;

    /// 变量三元组模式快捷构造（谓语恒 IRI）
    fn bgp_of(vars: &[&str]) -> GroupGraphPattern {
        GroupGraphPattern::Bgp(
            vars.iter()
                .map(|v| TriplePat {
                    s: TermPat::Var(v.to_string()),
                    p: PredicatePat::Iri("http://ex/p".to_string()),
                    o: TermPat::Iri("http://ex/o".to_string()),
                })
                .collect(),
        )
    }

    /// 以给定模式构造最小 Query（形态对 in_scope_vars 无影响，取 Ask）
    fn query_with(pattern: GroupGraphPattern) -> Query {
        Query {
            form: QueryForm::Ask,
            pattern,
            dataset: DatasetClause::default(),
            order_by: vec![],
            limit: None,
            offset: None,
        }
    }

    fn in_scope(pattern: GroupGraphPattern) -> Vec<String> {
        query_with(pattern).in_scope_vars()
    }

    // ---- Bgp：主谓宾变量 + 首次出现序 + 跨三元组去重 ----
    #[test]
    fn c2_bgp_subject_predicate_object_order_and_dedup() {
        let pat = GroupGraphPattern::Bgp(vec![
            // 三元组内顺序：主语 → 谓语变量 → 宾语
            TriplePat {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Path(PathExpr::Iri("?p".into())), // 变量谓语占位编码
                o: TermPat::Var("o".into()),
            },
            // 跨三元组去重保序：?s 不重复收录；IRI/字面量/bnode 位不收录
            TriplePat {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Iri("http://ex/q".into()),
                o: TermPat::Var("x".into()),
            },
            TriplePat {
                s: TermPat::Iri("http://ex/s".into()),
                p: PredicatePat::Iri("http://ex/r".into()),
                o: TermPat::Literal("v".into(), None, None, None),
            },
            TriplePat {
                s: TermPat::BlankNode("b".into()),
                p: PredicatePat::Iri("http://ex/t".into()),
                o: TermPat::Var("y".into()),
            },
        ]);
        assert_eq!(in_scope(pat), vec!["s", "p", "o", "x", "y"]);
    }

    // ---- Filter：递归内层模式；表达式内变量（含 EXISTS/NOT EXISTS 内层）不引入作用域 ----
    #[test]
    fn c2_filter_recurses_inner_but_not_expr() {
        let pat = GroupGraphPattern::Filter {
            expr: Expr::And(
                Box::new(Expr::Variable("fe".into())),
                Box::new(Expr::NotExists(Box::new(bgp_of(&["hidden"])))),
            ),
            inner: Box::new(bgp_of(&["a"])),
        };
        assert_eq!(in_scope(pat), vec!["a"]);
    }

    // ---- Optional：左右支都收（左先右后）----
    #[test]
    fn c2_optional_collects_both_sides() {
        let pat = GroupGraphPattern::Optional {
            left: Box::new(bgp_of(&["l"])),
            right: Box::new(bgp_of(&["r", "l"])),
            filter: Some(Expr::Variable("ignored".into())),
        };
        assert_eq!(in_scope(pat), vec!["l", "r"]);
    }

    // ---- Union：左右支都收（右支变量在域——修复前裸奔分支）----
    #[test]
    fn c2_union_collects_both_sides() {
        let pat = GroupGraphPattern::Union {
            left: Box::new(bgp_of(&["ul"])),
            right: Box::new(bgp_of(&["ur"])),
        };
        assert_eq!(in_scope(pat), vec!["ul", "ur"]);
    }

    // ---- Minus：只收左支（SPARQL 1.2 草案 §18.2.1：右支独有变量不在域，Jena 同口径）----
    #[test]
    fn c2_minus_collects_left_only() {
        let pat = GroupGraphPattern::Minus {
            left: Box::new(bgp_of(&["m"])),
            right: Box::new(bgp_of(&["right_only"])),
        };
        assert_eq!(in_scope(pat), vec!["m"]);
    }

    // ---- Graph：命名图只收内层；变量图名先收图名变量再收内层 ----
    #[test]
    fn c2_graph_named_and_variable() {
        let named = GroupGraphPattern::Graph {
            graph: GraphRef::Named("http://ex/g".into()),
            inner: Box::new(bgp_of(&["g"])),
        };
        assert_eq!(in_scope(named), vec!["g"]);
        let variable = GroupGraphPattern::Graph {
            graph: GraphRef::Variable("gv".into()),
            inner: Box::new(bgp_of(&["g"])),
        };
        assert_eq!(in_scope(variable), vec!["gv", "g"]);
    }

    // ---- Values：vars 列即在域变量（行内项不收录）----
    #[test]
    fn c2_values_vars_in_scope() {
        let pat = GroupGraphPattern::Values {
            vars: vec!["v1".into(), "v2".into()],
            rows: vec![vec![Some(TermPat::Iri("http://ex/a".into())), None]],
        };
        assert_eq!(in_scope(pat), vec!["v1", "v2"]);
    }

    // ---- Subquery：显式投影只收投影列（内层非投影变量不在域）----
    #[test]
    fn c2_subquery_explicit_projection_only() {
        let inner = Query {
            form: QueryForm::Select {
                projection: vec!["x".into()],
                distinct: false,
                reduced: false,
            },
            pattern: bgp_of(&["x", "inner_hidden"]),
            dataset: DatasetClause::default(),
            order_by: vec![],
            limit: None,
            offset: None,
        };
        let pat = GroupGraphPattern::Subquery {
            query: Box::new(inner),
            projection: vec!["x".into()],
        };
        assert_eq!(in_scope(pat), vec!["x"]);
    }

    // ---- Subquery `*`：递归内层 query 在域收集展开（批 H T2 审查 I-1 修复点——
    // 直传 "*" 会产出 head.vars=["*"] 的 W3C 协议错误响应）----
    #[test]
    fn c2_subquery_star_projection_recurses_inner() {
        let inner = Query {
            form: QueryForm::Select {
                projection: vec!["*".into()],
                distinct: false,
                reduced: false,
            },
            pattern: bgp_of(&["x", "y"]),
            dataset: DatasetClause::default(),
            order_by: vec![],
            limit: None,
            offset: None,
        };
        let pat = GroupGraphPattern::Subquery {
            query: Box::new(inner),
            projection: vec!["*".into()],
        };
        assert_eq!(in_scope(pat), vec!["x", "y"]);
    }

    // ---- Group：在域 = 分组变量 + 聚合产出变量；内层明细变量已聚合出域不递归 ----
    #[test]
    fn c2_group_group_vars_plus_aggregates() {
        let pat = GroupGraphPattern::Group {
            inner: Box::new(bgp_of(&["detail"])),
            group_vars: vec!["g1".into()],
            aggregations: vec![(
                "total".into(),
                AggExpr::Count {
                    distinct: false,
                    expr: None,
                },
            )],
        };
        assert_eq!(in_scope(pat), vec!["g1", "total"]);
    }

    // ---- Bind：先收内层再收产出变量（表达式内引用变量不重复引入）----
    #[test]
    fn c2_bind_inner_then_bound_var() {
        let pat = GroupGraphPattern::Bind {
            inner: Box::new(bgp_of(&["b"])),
            var: "nb".into(),
            expr: Expr::Variable("b".into()),
        };
        assert_eq!(in_scope(pat), vec!["b", "nb"]);
    }

    // ---- Service：递归内层（endpoint 变量位不引入——endpoint 为 TermPat 非作用域变量）----
    #[test]
    fn c2_service_recurses_inner() {
        let pat = GroupGraphPattern::Service {
            silent: true,
            endpoint: TermPat::Iri("http://ex/ep".into()),
            inner: Box::new(bgp_of(&["sv"])),
        };
        assert_eq!(in_scope(pat), vec!["sv"]);
    }

    // ---- Sequence：按序拼接各元素、跨元素去重保序 ----
    #[test]
    fn c2_sequence_concat_with_dedup() {
        let pat = GroupGraphPattern::Sequence(vec![
            bgp_of(&["a", "b"]),
            bgp_of(&["b", "c"]),
            GroupGraphPattern::Values {
                vars: vec!["d".into()],
                rows: vec![],
            },
        ]);
        assert_eq!(in_scope(pat), vec!["a", "b", "c", "d"]);
    }

    // ---- 嵌套组合矩阵：多算子叠加时的语义合流（左右/内外顺序一次锁定）----
    #[test]
    fn c2_nested_combination_matrix() {
        // { ?s ?p ?o . OPTIONAL { ?s :n ?n } MINUS { ?s :x ?mx }
        //   GRAPH ?g { ?h :p ?o2 } BIND(1 AS ?b) }
        let pat = GroupGraphPattern::Sequence(vec![
            GroupGraphPattern::Bgp(vec![TriplePat {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Path(PathExpr::Iri("?p".into())),
                o: TermPat::Var("o".into()),
            }]),
            GroupGraphPattern::Optional {
                left: Box::new(bgp_of(&["s"])),
                right: Box::new(bgp_of(&["n"])),
                filter: None,
            },
            GroupGraphPattern::Minus {
                left: Box::new(GroupGraphPattern::Bgp(vec![])),
                right: Box::new(bgp_of(&["mx"])),
            },
            GroupGraphPattern::Graph {
                graph: GraphRef::Variable("g".into()),
                inner: Box::new(bgp_of(&["h"])),
            },
            GroupGraphPattern::Bind {
                inner: Box::new(GroupGraphPattern::Bgp(vec![])),
                var: "b".into(),
                expr: Expr::Variable("o".into()),
            },
        ]);
        // ?mx（Minus 右支独有）不在域；其余按首次出现序
        assert_eq!(in_scope(pat), vec!["s", "p", "o", "n", "g", "h", "b"]);
    }

    // ---- select_projection_vars：非*投影按书写原序 ----
    #[test]
    fn c2_proj_explicit_select_written_order() {
        let q = Query {
            form: QueryForm::Select {
                projection: vec!["y".into(), "x".into()],
                distinct: true,
                reduced: false,
            },
            ..query_with(bgp_of(&["x", "y", "z"]))
        };
        assert_eq!(
            q.select_projection_vars(),
            Some(vec!["y".into(), "x".into()])
        );
    }

    // ---- select_projection_vars：`SELECT *` 回退在域变量收集 ----
    #[test]
    fn c2_proj_star_falls_back_to_in_scope() {
        let q = Query {
            form: QueryForm::Select {
                projection: vec!["*".into()],
                distinct: false,
                reduced: false,
            },
            ..query_with(bgp_of(&["x", "y"]))
        };
        assert_eq!(
            q.select_projection_vars(),
            Some(vec!["x".into(), "y".into()])
        );
    }

    // ---- select_projection_vars：混合投影 `SELECT * ?s` 同回退（guard 兜住，
    // parser 未拒绝混合投影）----
    #[test]
    fn c2_proj_mixed_star_falls_back() {
        let q = Query {
            form: QueryForm::Select {
                projection: vec!["*".into(), "x".into()],
                distinct: false,
                reduced: false,
            },
            ..query_with(bgp_of(&["x", "y"]))
        };
        assert_eq!(
            q.select_projection_vars(),
            Some(vec!["x".into(), "y".into()])
        );
    }

    // ---- select_projection_vars：非 SELECT 形态返回 None（调用方按协议错误处理，
    // 不得静默产空 vars）----
    #[test]
    fn c2_proj_non_select_returns_none() {
        for form in [
            QueryForm::Ask,
            QueryForm::Construct { template: vec![] },
            QueryForm::Describe { targets: vec![] },
        ] {
            let q = Query {
                form,
                ..query_with(bgp_of(&["x"]))
            };
            assert_eq!(q.select_projection_vars(), None);
        }
    }
}
