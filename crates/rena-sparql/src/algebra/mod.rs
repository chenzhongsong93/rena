//! SPARQL Algebra（功能详细设计 §3.2.7，批 D 子计划 ADR-D1）
//!
//! Algebra 贴近执行：AST 的 `Sequence`/`Optional{left,right}` 等语法结构在此折叠为
//! `Bgp`/`LeftJoin` 等算子。GraphPattern 对齐 sparopt algebra 结构（不引依赖，自管实现）。
//!
//! 模块：mod（算子定义）→ translate（AST→Algebra 翻译）。执行器见批 D T4。

use crate::ast::{PathExpr, PredicatePat, TermPat};
use rena_rdf::term::{NamedNode, Term};

pub mod translate;

pub use translate::translate;
pub(crate) use translate::translate_update_where;

/// 查询变量（Algebra 层强类型包装，区别于 AST 的裸 String）
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Variable(pub String);

/// GRAPH 算子的图名
#[derive(Debug, Clone, PartialEq)]
pub enum GraphName {
    Default,
    Named(NamedNode),
    /// Internal default read-source remapping (SPARQL Update WITH).
    /// Reads quads from this named graph, but an empty default pattern remains
    /// the unit solution even when the source graph does not yet exist.
    /// Explicit GRAPH clauses always use Named and retain membership checks.
    DefaultSource(NamedNode),
    Variable(Variable),
    /// 子查询作用域枚举（批 J T5 基址子项，M-4 + 评审 M-1）：逐图扫描**不绑定**图变量——
    /// GRAPH ?g 内子查询投影已裁剪图变量时，外层 {g→G'} 绑定不注入内层
    /// （§18.2.2.4 子查询作用域：内层 ?g 为自由变量，SPARQL 1.1 §18.2.2.6 与
    /// subquery#subquery03 锚），仅由执行器内部使用（plan 期从 Variable 转换，
    /// 查询解析不会产生该形态）。
    /// 评审 M-1 扩展：`backfill` = 图身份回填源（隐藏变量名）——逐图扫描以该隐藏
    /// 变量携带图名（不直接绑外层 ?g：内层 ?g 为自由变量按对象位匹配，预绑定会
    /// 误过滤，M-4 语义保持），隐藏变量经内层 Project 追加保留（plan 期），
    /// GRAPH 边界（BackfillGraphVar 算子）回填到外层 ?g（§18.2.2.6
    /// eval(GRAPH var(P), D) = { μ ∪ {var:i} | i∈D, μ∈eval(P, D[G(i)]) }）
    Enumerate {
        backfill: Option<Variable>,
    },
}

/// Algebra 层三元组模式（沿用 AST 的 TermPat/PredicatePat 项表示）
#[derive(Debug, Clone, PartialEq)]
pub struct TriplePattern {
    pub s: TermPat,
    pub p: PredicatePat,
    pub o: TermPat,
}

/// 图模式算子（SPARQL 1.1 全形态；`#[non_exhaustive]` 允许后续扩展不破坏下游 match）
///
/// Clone 为手写迭代实现（见下方 impl）——derive 递归克隆在深脊柱链上栈溢出
/// （批 K T1，Debt #56 根治扩面）；Debug/PartialEq 仍为 derive 递归（有界使用面：
/// 错误消息与测试断言均小模式）。
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum GraphPattern {
    Bgp(Vec<TriplePattern>),
    Path {
        subject: TermPat,
        path: PathExpr,
        object: TermPat,
    },
    Filter {
        expr: Expr,
        inner: Box<GraphPattern>,
    },
    LeftJoin {
        left: Box<GraphPattern>,
        right: Box<GraphPattern>,
        expr: Option<Expr>,
    },
    /// 普通 Join（Sequence 折叠的占位算子）
    ///
    /// 与 OPTIONAL 的 `LeftJoin` 类型可区分：Sequence 按序折叠时非双 Bgp 情形
    /// 用本变体，执行器按 Join 语义（左右均须匹配）执行；`LeftJoin` 仅由
    /// OPTIONAL 产生，执行器按 LeftJoin 语义（保留左侧未匹配行）执行。
    Join(Box<GraphPattern>, Box<GraphPattern>),
    Union(Box<GraphPattern>, Box<GraphPattern>),
    Minus(Box<GraphPattern>, Box<GraphPattern>),
    /// Issue `#145`: W3C §18.6 安全半连接（仅输出 `left` 行与槽位，存在至少一条兼容 `right` 行即产出）
    SemiJoin {
        left: Box<GraphPattern>,
        right: Box<GraphPattern>,
    },
    /// Issue `#145`: W3C §18.6 安全反半连接（仅输出 `left` 行与槽位，不存在任意兼容 `right` 行才产出）
    AntiJoin {
        left: Box<GraphPattern>,
        right: Box<GraphPattern>,
    },
    Graph {
        graph: GraphName,
        inner: Box<GraphPattern>,
    },
    Values {
        vars: Vec<Variable>,
        rows: Vec<Vec<Option<Term>>>,
    },
    Subquery {
        algebra: Box<GraphPattern>,
        projection: Vec<Variable>,
    },
    Group {
        inner: Box<GraphPattern>,
        group_vars: Vec<Variable>,
        aggregations: Vec<(Variable, AggExpr)>,
    },
    /// BIND 算子
    Extend {
        inner: Box<GraphPattern>,
        var: Variable,
        expr: Expr,
    },
    Project {
        inner: Box<GraphPattern>,
        projection: Vec<Variable>,
    },
    Distinct(Box<GraphPattern>),
    Reduced(Box<GraphPattern>),
    OrderBy {
        inner: Box<GraphPattern>,
        conditions: Vec<(Expr, bool)>, // bool = asc
    },
    Slice {
        inner: Box<GraphPattern>,
        start: usize,
        length: Option<usize>,
    },
    Service {
        silent: bool,
        endpoint: TermPat,
        inner: Box<GraphPattern>,
    },
    Empty,
}

/// 批 K T1（ADR-K1 扩面，Debt #56 根治）：derive Clone 的编译器生成递归在 debug
/// 下帧极肥——2000 FILTER 左深链克隆在 8MB 主线程栈即溢出（spine_probe 分阶段
/// 实证：parse/translate 过、pattern.clone() 崩，矩阵外残余面 R2 命中登记）。
/// 手写迭代 Clone：六脊柱形态 {Filter, Extend, Join-left, Union-left, Minus-left,
/// LeftJoin-left} while-let 沿 inner/left 下行收帧（右支下行时急切克隆——右支
/// 深链需 braced 右嵌套，组嵌套经 parser MAX_PARSE_DEPTH=128 封顶有界），脊柱底
/// 叶臂递归克隆（Graph/Subquery/Group/Project/OrderBy/Slice/Service 内层链同经
/// 组嵌套/子查询封顶），`.rev()` 自底向上重建——与 derive 逐字段复制语义逐字
/// 等价（纯结构复制、无共享状态、帧应用序 = 递归展开序）。
impl Clone for GraphPattern {
    fn clone(&self) -> Self {
        enum Frame<'a> {
            Filter(&'a Expr),
            Extend {
                var: &'a Variable,
                expr: &'a Expr,
            },
            LeftJoinRight {
                right: GraphPattern,
                expr: Option<Expr>,
            },
            JoinRight(GraphPattern),
            UnionRight(GraphPattern),
            MinusRight(GraphPattern),
            SemiJoinRight(GraphPattern),
            AntiJoinRight(GraphPattern),
        }
        let mut spine: Vec<Frame> = Vec::new();
        let mut tail = self;
        loop {
            match tail {
                GraphPattern::Filter { expr, inner } => {
                    spine.push(Frame::Filter(expr));
                    tail = inner;
                }
                GraphPattern::Extend { inner, var, expr } => {
                    spine.push(Frame::Extend { var, expr });
                    tail = inner;
                }
                GraphPattern::LeftJoin { left, right, expr } => {
                    // 右支急切克隆：递归有界（braced 右嵌套 = 组嵌套封顶）
                    spine.push(Frame::LeftJoinRight {
                        right: (**right).clone(),
                        expr: expr.clone(),
                    });
                    tail = left;
                }
                GraphPattern::Join(l, r) => {
                    spine.push(Frame::JoinRight((**r).clone()));
                    tail = l;
                }
                GraphPattern::Union(l, r) => {
                    spine.push(Frame::UnionRight((**r).clone()));
                    tail = l;
                }
                GraphPattern::Minus(l, r) => {
                    spine.push(Frame::MinusRight((**r).clone()));
                    tail = l;
                }
                GraphPattern::SemiJoin { left, right } => {
                    spine.push(Frame::SemiJoinRight((**right).clone()));
                    tail = left;
                }
                GraphPattern::AntiJoin { left, right } => {
                    spine.push(Frame::AntiJoinRight((**right).clone()));
                    tail = left;
                }
                _ => break,
            }
        }
        // 脊柱底叶臂（非脊柱节点）：递归克隆有界（组嵌套/子查询 parser 封顶）
        let mut acc = match tail {
            GraphPattern::Bgp(pats) => GraphPattern::Bgp(pats.clone()),
            GraphPattern::Path {
                subject,
                path,
                object,
            } => GraphPattern::Path {
                subject: subject.clone(),
                path: path.clone(),
                object: object.clone(),
            },
            GraphPattern::Graph { graph, inner } => GraphPattern::Graph {
                graph: graph.clone(),
                inner: Box::new((**inner).clone()),
            },
            GraphPattern::Values { vars, rows } => GraphPattern::Values {
                vars: vars.clone(),
                rows: rows.clone(),
            },
            GraphPattern::Subquery {
                algebra,
                projection,
            } => GraphPattern::Subquery {
                algebra: Box::new((**algebra).clone()),
                projection: projection.clone(),
            },
            GraphPattern::Group {
                inner,
                group_vars,
                aggregations,
            } => GraphPattern::Group {
                inner: Box::new((**inner).clone()),
                group_vars: group_vars.clone(),
                aggregations: aggregations.clone(),
            },
            GraphPattern::Project { inner, projection } => GraphPattern::Project {
                inner: Box::new((**inner).clone()),
                projection: projection.clone(),
            },
            GraphPattern::Distinct(inner) => GraphPattern::Distinct(Box::new((**inner).clone())),
            GraphPattern::Reduced(inner) => GraphPattern::Reduced(Box::new((**inner).clone())),
            GraphPattern::OrderBy { inner, conditions } => GraphPattern::OrderBy {
                inner: Box::new((**inner).clone()),
                conditions: conditions.clone(),
            },
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => GraphPattern::Slice {
                inner: Box::new((**inner).clone()),
                start: *start,
                length: *length,
            },
            GraphPattern::Service {
                silent,
                endpoint,
                inner,
            } => GraphPattern::Service {
                silent: *silent,
                endpoint: endpoint.clone(),
                inner: Box::new((**inner).clone()),
            },
            GraphPattern::Empty => GraphPattern::Empty,
            // 脊柱六形态不可达（while-let 已沿左脊柱展开）。深审 O-3：原
            // `tail.clone()` 防御臂若可达将无限递归克隆——改 unreachable!
            // 显式化不变式（防御臂语义由「静默错克隆」升级为「违例即 panic」）
            GraphPattern::Filter { .. }
            | GraphPattern::Extend { .. }
            | GraphPattern::LeftJoin { .. }
            | GraphPattern::Join(..)
            | GraphPattern::Union(..)
            | GraphPattern::Minus(..)
            | GraphPattern::SemiJoin { .. }
            | GraphPattern::AntiJoin { .. } => {
                unreachable!(
                    "spine variants exhausted by iterative descent (batch K T4 review O-3)"
                )
            }
        };
        // 自底向上重建：rev = 最内层先包裹（与递归展开序同构）
        for f in spine.into_iter().rev() {
            acc = match f {
                Frame::Filter(expr) => GraphPattern::Filter {
                    expr: expr.clone(),
                    inner: Box::new(acc),
                },
                Frame::Extend { var, expr } => GraphPattern::Extend {
                    inner: Box::new(acc),
                    var: var.clone(),
                    expr: expr.clone(),
                },
                Frame::LeftJoinRight { right, expr } => GraphPattern::LeftJoin {
                    left: Box::new(acc),
                    right: Box::new(right),
                    expr,
                },
                Frame::JoinRight(r) => GraphPattern::Join(Box::new(acc), Box::new(r)),
                Frame::UnionRight(r) => GraphPattern::Union(Box::new(acc), Box::new(r)),
                Frame::MinusRight(r) => GraphPattern::Minus(Box::new(acc), Box::new(r)),
                Frame::SemiJoinRight(r) => GraphPattern::SemiJoin {
                    left: Box::new(acc),
                    right: Box::new(r),
                },
                Frame::AntiJoinRight(r) => GraphPattern::AntiJoin {
                    left: Box::new(acc),
                    right: Box::new(r),
                },
            };
        }
        acc
    }
}

/// 表达式（Algebra 层：变量为 Variable，函数 IRI 为 NamedNode）
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Variable(Variable),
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
    FunctionCall { iri: NamedNode, args: Vec<Expr> },
    Exists(Box<GraphPattern>),
    NotExists(Box<GraphPattern>),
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

/// 查询形态（Algebra 层：投影/目标升级为 Variable/TriplePattern）
#[derive(Debug, Clone)]
pub enum QueryForm {
    Select {
        projection: Vec<Variable>,
        distinct: bool,
        reduced: bool,
    },
    Ask,
    Construct {
        template: Vec<TriplePattern>,
    },
    Describe {
        targets: Vec<TermPat>,
    },
}

/// FROM / FROM NAMED 数据集子句
#[derive(Debug, Clone, Default)]
pub struct DatasetClause {
    pub default: Vec<NamedNode>,
    pub named: Vec<NamedNode>,
}

/// 翻译产物：查询形态 + 根图模式 + 数据集子句
#[derive(Debug, Clone)]
pub struct Algebra {
    pub form: QueryForm,
    pub pattern: GraphPattern,
    pub dataset: DatasetClause,
}
