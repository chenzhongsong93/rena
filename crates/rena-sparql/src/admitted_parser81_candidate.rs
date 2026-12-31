//! SPARQL 1.1 Query 解析器（批 D T2 升级全语法；ADR-D2 自管递归下降）
//!
//! 覆盖：SELECT/ASK/CONSTRUCT/DESCRIBE 四形态、BGP、FILTER、OPTIONAL、UNION、MINUS、
//! GRAPH、SERVICE、VALUES（组内 + 尾挂）、BIND、子查询、GROUP BY + 聚合（COUNT/SUM/MIN/MAX/AVG/
//! SAMPLE/GROUP_CONCAT）、HAVING（聚合脱糖为隐式聚合变量 + Filter 外裹）、
//! 非聚合投影 `(expr AS ?v)`（脱糖为 Extend/Bind 外裹）、属性路径（序列/逆/交替/闭包）、
//! ORDER BY/LIMIT/OFFSET、FROM、`;`/`,` 多谓语/多宾语、匿名 bnode `[]` 与集合 `()`
//! （WHERE 模式内脱糖为 fresh 变量 + 生成三元组；CONSTRUCT 模板内为真实 bnode）、
//! 省略 WHERE 关键字、CONSTRUCT WHERE 简写、BASE 序言（相对 IRI 基址拼接）、
//! IN / NOT IN、`\uXXXX` 码点转义校验（孤代理对/超范围 → Parse）。
//! 关键字大小写不敏感（SPARQL 规范），且带词边界检查防止前缀误匹配（如 "FILTERX"）。
//!
//! 兼容设计（P0 硬约束保留）：
//! - `parse_select` 为 P0 兼容入口：内部委托 `parse_query`，但保持 P0 语义——
//!   非 SELECT/Update 形态、非纯 BGP 模式、变量谓语/属性路径 → `QueryError::Unsupported`；
//! - 变量谓语在 AST 中无专用变体（对齐 T1 ast.rs），暂编码为
//!   `PredicatePat::Path(PathExpr::Iri("?name"))` 占位，执行器（update.rs
//!   instantiate_row，批 E T5 落地）按 `?` 前缀识别；
//! - 边界（不做即报错，不静默）：`!()` 空否定集 → Parse 拒（NegatedPropertySet
//!   本体已实现，批 J T3；空集无成员无排除面，语法级拒绝）。

use super::admitted_ast81_candidate::*;
use super::parse_admission81_candidate::ParseBox as Box;
use super::parse_admission81_candidate::*;
#[cfg(test)]
use crate::error::QueryError;
use crate::parser::{is_pn_chars, is_pn_chars_u, parse_version_label, SparqlVersionProfile};

/// 字面量解析产出四元组（lex, datatype, lang, dir）——批 P / ADR-P1（clippy
/// type_complexity 收口）
pub(crate) type LiteralParts = (
    String,
    Option<NamedNode>,
    Option<String>,
    Option<rena_rdf::term::BaseDir>,
);
use super::admitted_term81_candidate::{normalize_datatype, Literal, NamedNode, Term};
use super::parse_admission81_candidate::{ParseMap as HashMap, ParseSet as HashSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";

/// Full Unicode uppercase, including scalar expansions; no ASCII reduction.
/// Count the exact mapped UTF8 payload before its sole fallible allocation.
fn unicode_upper_on<A: ParseAdmission>(a: &A, text: &str) -> ParseResult<String, A> {
    check_on(a)?;
    let mut bytes = 0usize;
    for c in text.chars() {
        check_on(a)?;
        for mapped in c.to_uppercase() {
            bytes = bytes
                .checked_add(mapped.len_utf8())
                .ok_or(ParseFailure::LayoutOverflow)?;
        }
    }
    let mut out = String::new();
    reserve_string_on(a, &mut out, bytes)?;
    for c in text.chars() {
        check_on(a)?;
        for mapped in c.to_uppercase() {
            out.push(mapped);
        }
    }
    check_on(a)?;
    Ok(out)
}

/// Same LANG_DIR normalization and exact diagnostics as RDF split_lang_dir;
/// every owned result/diagnostic is admitted through the original caller.
fn split_lang_dir_on<A: ParseAdmission>(
    a: &A,
    tag: &str,
) -> ParseResult<(String, Option<rena_rdf::term::BaseDir>), A> {
    check_on(a)?;
    let Some(index) = tag.find("--") else {
        return Ok((text_on(a, tag)?, None));
    };
    let base = &tag[..index];
    let suffix = &tag[index + 2..];
    if base.is_empty() || suffix.contains('-') {
        return Err(parse_error_on(a, format_args!("bad dir lang tag: @{tag}")));
    }
    let dir = match suffix {
        "ltr" => rena_rdf::term::BaseDir::Ltr,
        "rtl" => rena_rdf::term::BaseDir::Rtl,
        _ => {
            return Err(parse_error_on(
                a,
                format_args!("bad base direction in lang tag: @{tag} (expect ltr|rtl)"),
            ))
        }
    };
    Ok((text_on(a, base)?, Some(dir)))
}

/// RFC 3986 绝对 IRI 判定：`scheme ":" hier-part`，scheme = ALPHA *( ALPHA / DIGIT /
/// "+" / "-" / "." )。与 rena-rdf turtle.rs is_absolute_iri 同口径（批 J T5 基址
/// 子项：mailto:/tel:/file: 等无 `//` 形态不误判为相对 IRI）。
pub(crate) fn is_absolute_iri(iri: &str) -> bool {
    let (scheme, rest) = match iri.split_once(':') {
        Some(s) => s,
        None => return false,
    };
    if rest.starts_with("//") {
        return true;
    }
    !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
}

/// 解析递归深度上限（深审 C-1：未认证远程栈溢出防护——`{`×N 嵌套组/`(`×N 嵌套
/// 集合等 400 字节级输入即可在 tokio worker 上栈溢出打挂进程，query/update 未认证
/// 端点直接中招；Windows 下栈溢出非 panic 不可捕获，必须在解析器内主动限深）。
/// 取值依据（双侧实测定值）：
/// - 合法侧：全量 W3C 语料（conformance 目录 563 个 .rq/.ru 全量解析）峰值
///   深度 = 9 层，128 留出 14 倍余量——正常手写/生成查询远不触及；
/// - 安全侧：上限必须保证「触发限深前的最大递归」在最严苛目标栈（2MB tokio
///   worker / debug 测试线程）下也不溢出——实测 debug 构建 2MB 栈：500 层组
///   嵌套直接 STATUS_STACK_OVERFLOW（≈4KB+/层，128 层 ≈0.5MB 安全）；纯子查询
///   嵌套（帧最胖）80 层可扛、100 层溢出——原「本函数 + WHERE 组」双帧计费
///   实层封顶 63 仅覆盖 parse 面；**批 K T4 深审 C-3**：translate 阶段子查询
///   臂 + 修饰器外裹链帧放大 4~6+ 帧/级未计入双帧口径（带修饰器嵌套 debug
///   2MB 实测 15 层过 / 20 层崩，「触发限深前的最大 translate 递归不溢出」
///   不变式违背）→ parse_subquery 每层加征 8 帧（合计 10 帧/级，实层封顶
///   收紧 63→12，见 SUBQUERY_DEPTH_EXTRA 与 parse_subquery 注释）；512 在
///   debug 构建下会先溢出后限深，形同虚设，故不定 512。
const MAX_PARSE_DEPTH: usize = 128;

/// 子查询嵌套加征帧数（批 K T4 深审 C-3，定标见 parse_subquery 注释）：
/// 每层子查询计费 = 天然双帧（parse_query_level + WHERE 组）+ 本加征 = 10 帧，
/// 实层封顶 12（顶层骨架 2 + 12×10 = 122 ≤ 128；15 层安全档 20% 边际；
/// 全量 W3C 语料子查询嵌套峰值 ≤4 层的 3× 余量）
const SUBQUERY_DEPTH_EXTRA: usize = 8;

/// 批 K T1 双审修复（A 审 I-1）：模式/表达式双深度预算（Drop 胶 + 表达式
/// 递归通用防线，HTTP 400 语义）。批 K T1 移除组模式链护栏（MAX_CHAIN_DEPTH/
/// MAX_BGP_ELEMS）后，残余递归面 = 三类型深链值（AST/algebra/PhysicalOp）的
/// **Drop 胶递归** + **表达式左深链递归**（parse_addsub/parse_muldiv/parse_and/
/// parse_or 循环折叠不耗 parse depth——translate_expr/eval_expr 递归无界，
/// 批 D 起活体远程崩溃面，批 J 护栏从未覆盖）。
/// 定标（drop_probe 实测后删，debug 2MB 线程等效 tokio worker）：
/// - 组模式脊柱链：12_000 全管线+drop 安全 / 14_000 崩 → 阈值 10_000
///   （安全档 20% 边际；语料峰值 106 的 94×，w3c 套件零压迫）；
/// - 表达式左深链（Add）：裸 2MB 线程 160 过 / 200 崩；libtest 框架帧吃掉
///   余量（256 档实测崩）→ 阈值 128（与 MAX_PARSE_DEPTH 同值同体系；
///   spq_k_budget::spq_k_budget_add_128_full_pipeline_ok 锚 libtest 环境实证）。
///
/// 计费口径（批 K T4 深审 C-2 升级为**有效高度**）：最深路径 = 脊柱节点数 +
/// Bgp 元素数 + Sequence 折叠宽度——Bgp 叶按 `(d-1) + 元素数` 精确帧计
/// （plan_bgp 折左深 Join 链高度≈元素数，深审探针 release 40k / debug 15k
/// 元素 drop 胶崩，批 J 时代 MAX_BGP_ELEMS=128 移除后的无预算面；叶上方
/// 包装节点数 = d-1 的 (d-1) 口径由 T1 bind_10k 锚「10_000 包装 + 底空 BGP
/// 叶须放行」反推锁定）、Sequence 各部下推 `d + K`（translate 折 Join 链
/// 高度 K-1 + max 部高，批 J 护栏从未覆盖的既有面，与 C-2 同根）、Values
/// 叶保留 d 检（防 Sequence[Values×N] 绕过）；阈值沿用 10_000（Extend 脊柱
/// 12k 安全档定标保守覆盖混合脊柱；复合形态「深链包大 BGP」跨形态叠加同
/// 口径收口）。
///
/// 穿越点深度重置——模式挂接表达式从 1 重计（独立表达式树），Expr::Exists
/// 内层模式从 1 重计（嵌套 EXISTS 叠加由 MAX_PARSE_DEPTH=128 天然收口，
/// T1 后 EXISTS 内链 substitute/plan/execute 已全迭代化）。
const MAX_PATTERN_DEPTH: usize = 10_000;
const MAX_EXPR_DEPTH: usize = 128;

/// 组级元素关键字（三元组块终止判定 + 组循环分派）
const GROUP_KEYWORDS: &[&str] = &[
    "OPTIONAL", "MINUS", "FILTER", "GRAPH", "SERVICE", "VALUES", "BIND", "UNION",
];

/// 聚合函数关键字（GROUP_CONCAT 含下划线，须先于词边界检查理解）
const AGG_KEYWORDS: &[&str] = &[
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "SAMPLE",
    "GROUP_CONCAT",
];

/// P0 兼容入口（返回 SelectQuery）：委托 parse_query 后施加 P0 语义门禁
#[expect(
    dead_code,
    reason = "Retain the P0 compatibility candidate while the public SELECT entry uses the standard parser"
)]
pub fn parse_select<A: ParseAdmission>(a: &A, input: &str) -> ParseResult<SelectQuery, A> {
    let (prefixes, base, version, rest) =
        collect_prologue_with_version(a, input, SparqlVersionProfile::V1_2)?;
    // P0 硬约束预检：非 SELECT 形态/Update → Unsupported（即便 parse_query 已支持
    // ASK/CONSTRUCT/DESCRIBE，parse_select 兼容入口仍保持 P0 的 Unsupported 语义；
    // 更新形态对 parse_query 是 Parse，这里统一升级为 Unsupported）
    let head = rest.trim_start();
    for kw in [
        "CONSTRUCT",
        "ASK",
        "DESCRIBE",
        "INSERT",
        "DELETE",
        "LOAD",
        "CLEAR",
        "COPY",
        "MOVE",
        "ADD",
        "DROP",
        "CREATE",
        "WITH",
    ] {
        if str_starts_kw(head, kw) {
            return Err(unsupported_error_on(
                a,
                format_args!("{kw} not supported in P0 (SELECT only)"),
            ));
        }
    }

    let q = parse_query_inner(a, &rest, &prefixes, base.as_deref(), version)?;
    let projection = match q.form {
        QueryForm::Select { projection, .. } => projection,
        _ => {
            return Err(unsupported_error_on(
                a,
                format_args!("{}", text_on(a, "non-SELECT form in parse_select compat")?,),
            ))
        }
    };
    let bgp = collect_bgp(a, &q.pattern)?;
    for pat in &bgp {
        if matches!(pat.p, PredicatePat::Path(_)) {
            return Err(unsupported_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(a, "variable predicate / property path not supported in P0")?,
                ),
            ));
        }
    }
    // `SELECT *` 按 P0 语义展开为 BGP 中按首次出现序的全部变量
    let projection = if projection == ["*"] {
        let mut vars = Vec::new();
        for pat in &bgp {
            for t in [&pat.s, &pat.o] {
                if let TermPat::Var(v) = t {
                    if !vars.contains(v) {
                        vars.push_on(a, v.clone_on(a)?)?;
                    }
                }
            }
        }
        vars
    } else {
        projection
    };
    Ok(SelectQuery { projection, bgp })
}

/// 批 D 主入口：解析完整 SPARQL 1.1/1.2 查询为 AST `Query`
pub fn parse_query_admitted_on<A: ParseAdmission>(a: &A, input: &str) -> ParseResult<Query, A> {
    parse_query_admitted_on_with_version(a, input, SparqlVersionProfile::V1_2)
}

/// 协议版本协同入口（受控解析版）
pub fn parse_query_admitted_on_with_version<A: ParseAdmission>(
    a: &A,
    input: &str,
    profile: SparqlVersionProfile,
) -> ParseResult<Query, A> {
    let (prefixes, base, version, rest) = collect_prologue_with_version(a, input, profile)?;
    parse_query_inner(a, &rest, &prefixes, base.as_deref(), version)
}

/// 批 E 主入口：解析 SPARQL 1.1/1.2 Update 请求为 AST `Update`。
/// 序言（PREFIX/BASE）由 collect_prologue 统一收集——操作序列中间夹的序言行
/// 同样生效（SPARQL 1.1 文法允许 Prologue 出现在每个操作前，syntax-update-37 覆盖）。
/// M4 简化登记：collect_prologue 是全局收集——多个 BASE 声明「最后胜出」且对全部操作
/// 回溯生效（含文本上位于 BASE 行之前的操作）；该边界无套件覆盖（syntax-update-37 无 BASE），
/// 此处注释如实标注，不另立 ADR。
#[expect(
    dead_code,
    reason = "Retain the admitted UPDATE candidate while the public UPDATE entry uses the standard parser"
)]
pub fn parse_update<A: ParseAdmission>(a: &A, input: &str) -> ParseResult<Update, A> {
    parse_update_opts(a, input, false, SparqlVersionProfile::V1_2)
}

#[expect(
    dead_code,
    reason = "Retain the versioned admitted UPDATE candidate while the public UPDATE entry uses the standard parser"
)]
pub fn parse_update_with_version<A: ParseAdmission>(
    a: &A,
    input: &str,
    profile: SparqlVersionProfile,
) -> ParseResult<Update, A> {
    parse_update_opts(a, input, false, profile)
}

/// 批 AT：严格 PName 模式入口——未声明前缀的 PName 报 Parse 错（宽松策略仅
/// 适用于人写查询冒烟容忍；数据承载面〔rena-action updateTemplate 等〕模板
/// 内 PName 无声明即静默残留，WHERE 求值后匹配零行假成功——严格消费）。
#[expect(
    dead_code,
    reason = "Retain the strict admitted UPDATE candidate while strict UPDATE callers use the standard parser"
)]
pub fn parse_update_strict<A: ParseAdmission>(a: &A, input: &str) -> ParseResult<Update, A> {
    parse_update_opts(a, input, true, SparqlVersionProfile::V1_2)
}

#[expect(
    dead_code,
    reason = "Retain the versioned strict admitted UPDATE candidate while strict UPDATE callers use the standard parser"
)]
pub fn parse_update_strict_with_version<A: ParseAdmission>(
    a: &A,
    input: &str,
    profile: SparqlVersionProfile,
) -> ParseResult<Update, A> {
    parse_update_opts(a, input, true, profile)
}

fn parse_update_opts<A: ParseAdmission>(
    a: &A,
    input: &str,
    strict_pname: bool,
    profile: SparqlVersionProfile,
) -> ParseResult<Update, A> {
    let (prefixes, base, version, rest) = collect_prologue_with_version(a, input, profile)?;
    let mut p = Parser::new(a, &rest, &prefixes, base.as_deref(), version)?;
    p.strict_pname = strict_pname;
    // C2：全请求级 bnode 标签台账（跨操作复用拒绝，syntax-update-54）；查询路径恒 None
    p.update_bnode_ctx = Some(HashMap::new());
    let u = p.parse_update_request()?;
    // 批 J T4 I-2（P1-J T4 双审 B I-2）：update 侧 WHERE 挂接静态作用域校验——
    // parse_update 路径原本不经过 check_query_scope，Modify 的 WHERE 组内 BIND
    // 重绑定被接受（BGP 绑定后 BIND 同名 / VALUES 后 BIND 同名 / 子查询投影后
    // BIND 同名三种违规）；现与查询路径同口径逐操作校验（§18.2.1 约束适用于
    // update 的 WHERE 求值模式）。INSERT/DELETE 模板（QuadPattern，无 BIND 语法）
    // 与 DELETE WHERE 简写（模板即 WHERE，同样无 BIND 语法）不受影响。
    for op in &u.operations {
        if let UpdateOperation::Modify { where_pattern, .. } = op {
            // 批 K T1 双审修复（A 审 I-1）：update 侧 WHERE 同挂深度预算（400 语义）
            check_pattern_budget(a, where_pattern)?;
            check_pattern_scope(a, where_pattern)?;
        }
    }
    p.skip_ws();
    if p.pos < rest.len() {
        return Err(parse_error_on(
            a,
            format_args!("trailing input: {}", p.rest_preview()),
        ));
    }
    Ok(u)
}

/// 内部入口：在给定前缀表（+ 可选 BASE + 生效版本档案）上解析，附带尾随垃圾检查
fn parse_query_inner<A: ParseAdmission>(
    a: &A,
    rest: &str,
    prefixes: &HashMap<String, String>,
    base: Option<&str>,
    version: SparqlVersionProfile,
) -> ParseResult<Query, A> {
    let mut p = Parser::new(a, rest, prefixes, base, version)?;
    let q = p.parse_query()?;
    // 批 K T1 双审修复（A 审 I-1）：深度预算先于作用域校验——超深模式/表达式
    // 在 parse 期拒（400 语义），后续 translate/drop 全程不再遇 >阈值深链
    check_query_budget(a, &q)?;
    // 批 J T4：post-parse 静态作用域校验（SPARQL 1.1 §18.2.1）——(expr AS v) 目标
    // 作用域冲突 → ParseError（W3C NegativeSyntax 分类；BINDscope6/7/8 + SELECTscope2）
    check_query_scope(a, &q)?;
    p.skip_ws();
    if p.pos < rest.len() {
        return Err(parse_error_on(
            a,
            format_args!("trailing input: {}", p.rest_preview()),
        ));
    }
    Ok(q)
}

// ---------------------------------------------------------------------------
// 深度预算（批 K T1 双审修复 A 审 I-1：Drop 胶/表达式递归通用防线）
// ---------------------------------------------------------------------------

/// 查询级深度预算入口：模式 + ORDER BY 表达式（SELECT 投影纯变量名、HAVING
/// 脱糖进 Filter、CONSTRUCT/DESCRIBE 模板平坦 Vec——均无额外面）
fn check_query_budget<A: ParseAdmission>(a: &A, q: &Query) -> ParseResult<(), A> {
    check_pattern_budget(a, &q.pattern)?;
    for (e, _) in &q.order_by {
        check_expr_budget(a, e)?;
    }
    Ok(())
}

/// 模式有效高度预算（显式栈 DFS 零递归——10 万链时本函数自身不得递归）：
/// 最深路径（脊柱节点 + Bgp 元素 + Sequence 折叠）> MAX_PATTERN_DEPTH →
/// Parse Err（400 语义）。挂接表达式逐条独立过 `check_expr_budget`（穿越点
/// 深度重置，见常量注释）；Expr::Exists/NotExists 内层模式经
/// `check_expr_budget` 递归点从 1 重计（本函数对 Exists 的调用 = 预算口径
/// 的穿越，非深度叠加）。
fn check_pattern_budget<A: ParseAdmission>(a: &A, root: &GroupGraphPattern) -> ParseResult<(), A> {
    let mut stack: Vec<(&GroupGraphPattern, usize)> = collect_on(a, [(root, 1)])?;
    while let Some((p, d)) = stack.pop() {
        match p {
            // 批 K T4 深审 C-2：Bgp 叶按有效高度计——元素经 plan_bgp 折成左深
            // Join 链（PhysicalOp 高度≈元素数，drop 胶递归面）。精确帧口径 =
            // (d-1) + 元素数（叶上方包装节点数 = d-1，叶自身帧即折叠链首；
            // 10_000 BIND 链 = 10_000 包装 + 底空 BGP 叶 = 10_001 节点须放行
            // ——T1 bind_10k 锚行为保持），根 BGP 上限 10_000 元素（语料峰值
            // 106 的 94× 不变）
            GroupGraphPattern::Bgp(pats) => {
                if (d - 1) + pats.len() > MAX_PATTERN_DEPTH {
                    return Err(parse_error_on(a,format_args!(
                        "pattern depth exceeds budget {MAX_PATTERN_DEPTH} (bgp element fold counts, batch K T4 review C-2)"
                    )));
                }
            }
            // Values 叶：高度 1 不折叠，但 Sequence 下推计费可将其送至阈值
            // （Sequence[Values×N] 折叠高度 N-1 不得以叶免检绕过）→ 保留 d 检
            GroupGraphPattern::Values { .. } => {
                if d > MAX_PATTERN_DEPTH {
                    return Err(parse_error_on(a,format_args!(
                        "pattern depth exceeds budget {MAX_PATTERN_DEPTH} (drop-glue guard, batch K T1 review A I-1)"
                    )));
                }
            }
            _ => {
                if d > MAX_PATTERN_DEPTH {
                    return Err(parse_error_on(a,format_args!(
                        "pattern depth exceeds budget {MAX_PATTERN_DEPTH} (drop-glue guard, batch K T1 review A I-1)"
                    )));
                }
                match p {
                    GroupGraphPattern::Filter { expr, inner } => {
                        check_expr_budget(a, expr)?;
                        stack.push_on(a, (inner, d + 1))?;
                    }
                    GroupGraphPattern::Optional {
                        left,
                        right,
                        filter,
                    } => {
                        if let Some(e) = filter {
                            check_expr_budget(a, e)?;
                        }
                        stack.push_on(a, (left, d + 1))?;
                        stack.push_on(a, (right, d + 1))?;
                    }
                    GroupGraphPattern::Union { left, right }
                    | GroupGraphPattern::Minus { left, right } => {
                        stack.push_on(a, (left, d + 1))?;
                        stack.push_on(a, (right, d + 1))?;
                    }
                    GroupGraphPattern::Graph { inner, .. } => stack.push_on(a, (inner, d + 1))?,
                    GroupGraphPattern::Subquery { query, .. } => {
                        // 子查询：内层模式 + 其 ORDER BY 从 1 重计（穿越点重置）；
                        // 子查询节点本身不额外加深外层计费（嵌套已由 MAX_PARSE_DEPTH 收口）
                        check_query_budget(a, query)?;
                    }
                    GroupGraphPattern::Group {
                        inner,
                        aggregations,
                        ..
                    } => {
                        for (_, agg) in aggregations {
                            check_agg_budget(a, agg)?;
                        }
                        stack.push_on(a, (inner, d + 1))?;
                    }
                    GroupGraphPattern::Bind { inner, expr, .. } => {
                        check_expr_budget(a, expr)?;
                        stack.push_on(a, (inner, d + 1))?;
                    }
                    GroupGraphPattern::Service { inner, .. } => stack.push_on(a, (inner, d + 1))?,
                    GroupGraphPattern::Sequence(parts) => {
                        // 批 K T4 深审 C-2 同族：translate 将 parts 折成左深 Join
                        // 链（高度 K-1 + max 部高——d 计费不可见的既有面，批 J 护栏
                        // 时代起即存在）→ 部下推 d + K（折叠帧计入统一有效高度）
                        let nd = d + parts.len();
                        for part in parts {
                            stack.push_on(a, (part, nd))?;
                        }
                    }
                    _ => unreachable!("leaf arms handled above"),
                }
            }
        }
    }
    Ok(())
}

/// 表达式深度预算（显式栈 DFS）：最深路径节点数 > MAX_EXPR_DEPTH → Parse Err。
/// Exists/NotExists 内层模式从 1 重计（穿越点重置；check_pattern_budget 对
/// 内层模式完整检查——含其挂接表达式，各自独立树）。
fn check_expr_budget<A: ParseAdmission>(a: &A, root: &Expr) -> ParseResult<(), A> {
    let mut stack: Vec<(&Expr, usize)> = collect_on(a, [(root, 1)])?;
    while let Some((e, d)) = stack.pop() {
        match e {
            // 叶：自身深度不参与判定（父链已计）
            Expr::Variable(_) | Expr::Term(_) => {}
            _ => {
                if d > MAX_EXPR_DEPTH {
                    return Err(parse_error_on(a,format_args!(
                        "expression depth exceeds budget {MAX_EXPR_DEPTH} (expression recursion guard, batch K T1 review A I-1)"
                    )));
                }
                match e {
                    Expr::Not(inner) => stack.push_on(a, (inner, d + 1))?,
                    Expr::And(left, right)
                    | Expr::Or(left, right)
                    | Expr::Eq(left, right)
                    | Expr::Ne(left, right)
                    | Expr::Lt(left, right)
                    | Expr::Le(left, right)
                    | Expr::Gt(left, right)
                    | Expr::Ge(left, right)
                    | Expr::Add(left, right)
                    | Expr::Sub(left, right)
                    | Expr::Mul(left, right)
                    | Expr::Div(left, right) => {
                        stack.push_on(a, (left, d + 1))?;
                        stack.push_on(a, (right, d + 1))?;
                    }
                    Expr::FunctionCall { args, .. } => {
                        for argument in args {
                            stack.push_on(a, (argument, d + 1))?;
                        }
                    }
                    Expr::Exists(p) | Expr::NotExists(p) => {
                        // 穿越点重置：内层模式独立预算（自身深度由 MAX_PARSE_DEPTH 收口）
                        check_pattern_budget(a, p)?;
                    }
                    _ => unreachable!("leaf arms handled above"),
                }
            }
        }
    }
    Ok(())
}

/// 聚合表达式预算：内层表达式逐条独立树
fn check_agg_budget<A: ParseAdmission>(a: &A, agg: &AggExpr) -> ParseResult<(), A> {
    match agg {
        AggExpr::Count { expr, .. } => {
            if let Some(e) = expr {
                check_expr_budget(a, e)?;
            }
        }
        AggExpr::Sum { expr, .. }
        | AggExpr::Min { expr, .. }
        | AggExpr::Max { expr, .. }
        | AggExpr::Avg { expr, .. }
        | AggExpr::GroupConcat { expr, .. }
        | AggExpr::Sample { expr, .. } => check_expr_budget(a, expr)?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 静态作用域校验（批 J T4，SPARQL 1.1 §18.2.1 在域变量表 + (expr AS v) 约束）
// ---------------------------------------------------------------------------

/// post-parse 全查询作用域校验：递归遍历查询（含子查询），施加 §18.2.1 约束
/// （违规 → ParseError）：
///
/// - **BIND (expr AS ?v)**：?v 不得在**本组先行元素**在域。parser 左折叠把先行元素
///   折叠为 `Bind.inner`（take_parts），故校验 = `?v ∉ in_scope(inner)`；
///   嵌套组（OPTIONAL 右支/UNION 支/GRAPH 内层/裸子组）为独立组，BIND 检查
///   不继承外层在域（syntax-BINDscope2/3 正语法背书：`{ BIND((1+?o) AS ?o1) }`
///   内层组 BIND 合法；BINDscope4/5：UNION 支内 BIND 合法）；
/// - **SELECT 投影 (expr AS ?v)**：脱糖为 Bind 外裹 WHERE（parse_query_level_body
///   proj_extends）→ 同一 Bind 校验即「?v 不得在 WHERE 全量在域」（§18.2.1：
///   "In SELECT, the variable v must not be in-scope in the graph pattern of the
///   SELECT clause"——SELECTscope2：内层子查询投影 ?X 使 ?X 在外层 WHERE 在域 → 拒；
///   多个投影表达式经嵌套 Bind 逐层校验，兼含「不得用于同子句更早的 select
///   表达式」）；聚合投影目标（aggs）同款接入（批 J T4 I-1：§18.2.1 SELECT 行
///   同样约束聚合目标——`SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?n }` 与
///   `SELECT (COUNT(?x) AS ?x) WHERE { ?x :p ?o }` 拒；聚合 expr 内变量不入在域，
///   仅目标 v 检查；Group 节点在域 = group_vars + 聚合产出名）；
/// - **GROUP BY (expr AS ?v)**：脱糖为 Bind 内裹分组前模式 → ?v 不得在分组前
///   模式在域（§18.2.1 通用约束「The variable v must not be in-scope at the point
///   of the (expr AS v) form」，GROUP BY 点 = 分组前）。
///
/// 不在域（§18.2.1 明确排除）：FILTER 表达式变量、MINUS 右支变量——in_scope 收集
/// 由 ast.rs pattern_in_scope_vars 承担，语义一致；EXISTS/NOT EXISTS 内层模式在
/// Expr 内（Expr::Exists/NotExists），本遍历只走 GroupGraphPattern 不入 Expr——
/// 天然豁免（T2 词法遮蔽模型 I-1 登记：EXISTS 内 BIND 目标遮蔽按词法模型设计
/// 自锁，spq_j_exists_bgp_mu_substitution A2c2/组合锚 依赖该豁免，对照 Jena
/// 行为注记待主 agent 裁决）。
///
/// M-1 性能面（P1-J T4 双审 M-1 必修，红绿证据）：旧实现逐 Bind 递归下行后
/// `pattern_in_scope_vars(a,inner)?` 全量重扫先行元素——左深 Bind 脊柱 O(k²) 且递归
/// 无界：2000 BIND 链 debug 实测 21.4s / release 139s、5000 链 debug 直接
/// STATUS_STACK_OVERFLOW（0xc00000fd）；现实现单遍左到右累积（HashSet 成员判定
/// O(1)）+ 脊柱 while-let 迭代展开（不递归 Bind 链）：2000 链 debug 实测 ~5ms、
/// 5000 链解析成功不溢出（spq_j_scope::spq_j_scope_bind_chain_perf_lock 锁性能面，
/// 仅断言解析成功不测耗时，防 CI 波动）。
fn check_query_scope<A: ParseAdmission>(a: &A, q: &Query) -> ParseResult<(), A> {
    check_pattern_scope(a, &q.pattern)?;
    Ok(())
}

/// 单遍左到右累积作用域校验（SPARQL 1.1 §18.2.1）。返回该模式校验后的在域变量
/// （首次出现序 + 去重，与 ast.rs pattern_in_scope_vars 同构）。
///
/// 与旧实现（每 Bind 全量重扫先行元素）**逐例等价**的要点：
/// - parser 左折叠使 `Bind.inner` 恰含本组全部先行元素，故「?v ∉ 先行在域」= 单遍
///   累积 acc 在目标检查时不含 ?v；左深 Bind 脊柱（同组连续 BIND 折叠而成）用
///   while-let 迭代收集后**自底向上**（时间序：脊柱底 → 内层 BIND → … → 外层 BIND）
///   检查——不递归 Bind 链（M-1 栈安全面）；
/// - 子结构独立校验（fresh acc，不继承外层累积——与旧实现逐例一致）：
///   Sequence 分部、Filter/Graph/Service/Group 内层、Optional/Union/Minus 支、
///   子查询模式——各自组作用域自洽（`{ :s :p ?x . { BIND(1 AS ?x) } }` 内层组
///   BIND 合法，syntax-BINDscope2/3 背书）；子结构在域按时间序并入外层 acc；
/// - Minus 右支仅校验不累积（§18.2.1 排除 MINUS 右支在域）；
/// - Subquery 投影集入 acc（`*` 展开用内层校验返回的在域，不再递归收集——
///   亦避免深脊柱经 collect_pattern_vars 二次递归）。
fn check_pattern_scope<A: ParseAdmission>(
    a: &A,
    pat: &GroupGraphPattern,
) -> ParseResult<Vec<String>, A> {
    let mut acc: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    check_pattern_scope_acc(a, pat, &mut acc, &mut seen)?;
    Ok(acc)
}

/// 单遍累积主体：acc/seen = 已处理元素的在域（时间序 / 成员集）。
/// Bind 脊柱迭代展开；非 Bind 节点按变体独立递归校验后并入。
fn check_pattern_scope_acc<A: ParseAdmission>(
    a: &A,
    pat: &GroupGraphPattern,
    acc: &mut Vec<String>,
    seen: &mut HashSet<String>,
) -> ParseResult<(), A> {
    if let GroupGraphPattern::Bind { .. } = pat {
        // 左深 Bind 脊柱：while-let 沿 inner 下行收集（不递归——M-1 栈安全面），
        // 脊柱底（非 Bind）独立校验后按时间序自底向上检查各 BIND 目标
        let mut spine: Vec<&String> = Vec::new();
        let mut tail = pat;
        while let GroupGraphPattern::Bind { inner, var, .. } = tail {
            spine.push_on(a, var)?;
            tail = inner;
        }
        for v in check_pattern_scope(a, tail)? {
            push_scope(a, acc, seen, &v)?;
        }
        for var in spine.iter().rev() {
            if seen.lookup_on(a, *var)? {
                return Err(parse_error_on(
                    a,
                    format_args!(
                        "BIND target ?{var} already in-scope in group (SPARQL 1.1 §18.2.1)"
                    ),
                ));
            }
            push_scope(a, acc, seen, var)?;
        }
        return Ok(());
    }
    match pat {
        GroupGraphPattern::Bgp(_) => {
            for v in pattern_in_scope_vars(a, pat)? {
                push_scope(a, acc, seen, &v)?;
            }
        }
        GroupGraphPattern::Sequence(parts) => {
            for part in parts {
                for v in check_pattern_scope(a, part)? {
                    push_scope(a, acc, seen, &v)?;
                }
            }
        }
        GroupGraphPattern::Filter { inner, .. } => {
            // 深审 C-1 扩展（2026-08-13，M-1 Bind 脊柱同款迭代化）：FILTER 链
            // （组级 FILTER/HAVING 外裹折叠而成的单子节点脊柱）while-let 展开
            // 不递归——600 FILTER 链在 debug 2MB 栈下递归检查直接
            // STATUS_STACK_OVERFLOW（0xc00000fd，与 M-1 前 BIND 链同款）；
            // FILTER 表达式变量不入在域（§18.2.1），脊柱中间层无累积语义，
            // 扁平化与逐层递归逐例等价
            let mut tail = inner;
            while let GroupGraphPattern::Filter { inner, .. } = &**tail {
                tail = inner;
            }
            for v in check_pattern_scope(a, tail)? {
                push_scope(a, acc, seen, &v)?;
            }
        }
        GroupGraphPattern::Graph { graph, inner } => {
            if let GraphRef::Variable(v) = graph {
                push_scope(a, acc, seen, v)?;
            }
            for v in check_pattern_scope(a, inner)? {
                push_scope(a, acc, seen, &v)?;
            }
        }
        GroupGraphPattern::Service { inner, .. } => {
            for v in check_pattern_scope(a, inner)? {
                push_scope(a, acc, seen, &v)?;
            }
        }
        GroupGraphPattern::Optional { .. }
        | GroupGraphPattern::Union { .. }
        | GroupGraphPattern::Minus { .. } => {
            // 批 K T1（ADR-K1，红步实证新面）：Union/Optional/Minus 左脊柱递归无界——
            // 2000 UNION/OPTIONAL 链 parse 期直接 STATUS_STACK_OVERFLOW（0xc00000fd，
            // 临时探针 bisect 300 OK / 500 溢出）；批 J 只迭代化了 Bind/Filter 脊柱，
            // 本批补齐三形态。手法同 Bind 脊柱：while-let 沿 left 下行收右支帧（不递归），
            // 脊柱底（最内 left）独立校验后 .rev() 自底向上应用——与递归版逐例等价：
            // 递归序 = 最内 left 在域先入 acc → 各右支按包裹序（内→外）处理
            // （Union/Optional 右支在域并入 acc；Minus 右支仅校验不累积，§18.2.1）。
            enum SpineFrame<'a> {
                UnionRight(&'a GroupGraphPattern),
                MinusRight(&'a GroupGraphPattern),
            }
            let mut spine: Vec<SpineFrame> = Vec::new();
            let mut tail = pat;
            loop {
                match tail {
                    GroupGraphPattern::Optional { left, right, .. }
                    | GroupGraphPattern::Union { left, right } => {
                        spine.push_on(a, SpineFrame::UnionRight(right))?;
                        tail = left;
                    }
                    GroupGraphPattern::Minus { left, right } => {
                        spine.push_on(a, SpineFrame::MinusRight(right))?;
                        tail = left;
                    }
                    _ => break,
                }
            }
            for v in check_pattern_scope(a, tail)? {
                push_scope(a, acc, seen, &v)?;
            }
            for f in spine.iter().rev() {
                match f {
                    SpineFrame::UnionRight(r) => {
                        for v in check_pattern_scope(a, r)? {
                            push_scope(a, acc, seen, &v)?;
                        }
                    }
                    SpineFrame::MinusRight(r) => {
                        // 右支独立校验，在域不外泄（§18.2.1 排除 MINUS 右支）
                        check_pattern_scope(a, r)?;
                    }
                }
            }
        }
        GroupGraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => {
            // 批 J T4 I-1（§18.2.1 SELECT 行字面）：聚合投影目标 v 不得在该 SELECT
            // 图模式在域——`SELECT (COUNT(?x) AS ?n) WHERE { ?s :p ?n }` /
            // `SELECT (COUNT(?x) AS ?x) WHERE { ?x :p ?o }` 拒（W3C 套件无覆盖，
            // 审查 I-1 指定形态）；GROUP BY (expr AS v) 脱糖 Bind 已内裹于 inner，
            // 故表达式分组目标同名 → 拒（与 extends 路径经 Group 在域含 group_vars
            // 的判定同口径；裸分组变量不在 inner，同名目标不在此面拒——登记边界，
            // 套件无覆盖，conf005 全绿为准）。聚合 expr 内变量不入在域，仅目标 v。
            let inner_scope = check_pattern_scope(a, inner)?;
            for (v, _) in aggregations {
                if inner_scope.iter().any(|x| x == v) {
                    return Err(parse_error_on(a,format_args!(
                        "aggregation target ?{v} already in-scope in SELECT graph pattern (SPARQL 1.1 §18.2.1)"
                    )));
                }
            }
            // 组在域 = 分组变量 + 聚合产出名（组内明细变量已聚合出域）
            for v in group_vars {
                push_scope(a, acc, seen, v)?;
            }
            for (name, _) in aggregations {
                push_scope(a, acc, seen, name)?;
            }
        }
        GroupGraphPattern::Subquery { query, projection } => {
            // 子查询模式独立校验（fresh）；投影集并入外层在域（SELECTscope2：
            // 内层子查询投影 ?X 使 ?X 在外层在域 → 外层后续 BIND/投影目标同名拒）
            let inner_scope = check_pattern_scope(a, &query.pattern)?;
            for v in projection {
                if v == "*" {
                    for iv in &inner_scope {
                        push_scope(a, acc, seen, iv)?;
                    }
                } else {
                    push_scope(a, acc, seen, v)?;
                }
            }
        }
        GroupGraphPattern::Values { vars, .. } => {
            for v in vars {
                push_scope(a, acc, seen, v)?;
            }
        }
        GroupGraphPattern::Bind { .. } => unreachable!("Bind 脊柱已在上方迭代展开"),
    }
    Ok(())
}

/// 在域累积辅助：成员判定 + 首次出现序追加（与 ast.rs push_var 同构，追加成员集）
fn push_scope<A: ParseAdmission>(
    a: &A,
    acc: &mut Vec<String>,
    seen: &mut HashSet<String>,
    v: &str,
) -> ParseResult<(), A> {
    if seen.insert_on(a, v.display_copy_on(a)?)? {
        acc.push_on(a, v.display_copy_on(a)?)?;
    }

    Ok(())
}

struct Parser<'a, A: ParseAdmission> {
    admission: &'a A,
    chars: &'a str,
    pos: usize,
    prefixes: &'a HashMap<String, String>,
    /// BASE 序言声明的基址 IRI（相对 `<iri>` 解析用）
    base: Option<String>,
    /// 匿名 bnode/集合生成的 fresh 名计数器
    gensym: usize,
    /// 表达式上下文是否允许聚合调用（HAVING 约束解析时置位）
    allow_agg: bool,
    /// HAVING 中聚合的脱糖产物（fresh 变量 + 聚合体），并入 Group 节点
    having_aggs: Vec<(String, AggExpr)>,
    /// 匿名 bnode/集合的 fresh 名形态：true=WHERE 模式（fresh 变量，SPARQL 语义
    /// 匿名 bnode 即非区分变量）；false=CONSTRUCT 模板（真实 bnode，每行实例化）
    anon_as_var: bool,
    /// 子查询上下文标记（`SELECT *` 在子查询中非法——SPARQL 1.1 语法约束）
    in_subquery: bool,
    /// 数据项上下文标记（批 Q1b / ADR-Q1b-2）：VALUES DataBlockValue / INSERT·DELETE
    /// DATA 块解析期置位——`<<( )>>`/`<< >>` 成员项走**数据产式**（`[]` 空 bnode 拒、
    /// 嵌套 tt 主语拒——tripleterm-subject-01~06/bindbnode-reifier 负例锚）；
    /// false = BGP 模式/模板产式（`[]` fresh、嵌套 tt 主语收——nested-tripleterm-02 锚）。
    in_data_term: bool,
    // ---- 批 E Update 解析状态（C2；查询路径恒 None/0） ----
    /// 全请求级 bnode 标签台账：标签 → 首次使用的操作序号。
    /// INSERT DATA 单操作内同标签共享同一 bnode（insert-data-same-bnode 语义保留）；
    /// 跨操作复用 → Parse 错误（bnode 标签文档作用域，syntax-update-54 负语法背书）。
    update_bnode_ctx: Option<HashMap<String, usize>>,
    /// 当前 Update 操作序号（parse_update_request 逐操作递增）
    update_op_seq: usize,
    /// 批 AT：严格 PName 模式（默认 false = 宽松保留——P0 冒烟容忍）。true 时
    /// expand 对未声明前缀的 PName 报错（UndefinedPrefix）——数据承载面（如
    /// rena-action updateTemplate：RDF 文档级 PREFIX 声明随 Turtle 解析丢失，
    /// 模板内 PName 无声明即静默残留原样串，WHERE 参与求值后匹配零行假成功）
    /// 须走 [`parse_update_strict`] 消费严格语义。
    strict_pname: bool,
    /// 当前生效的 SPARQL 版本档案（受协议参数与 prologue `VERSION` 约束）
    version: SparqlVersionProfile,
    /// 递归深度计数（深审 C-1）：六个输入可控递归加深点
    /// （parse_query_level / parse_group_pattern / parse_triple_term /
    /// parse_primary / parse_unary / parse_path_unary）对称 inc/dec，
    /// 超 MAX_PARSE_DEPTH → Parse 错误
    depth: usize,
}

impl<'a, A: ParseAdmission> Parser<'a, A> {
    fn new(
        a: &'a A,
        s: &'a str,
        prefixes: &'a HashMap<String, String>,
        base: Option<&str>,
        version: SparqlVersionProfile,
    ) -> ParseResult<Self, A> {
        Ok(Self {
            admission: a,
            chars: s,
            pos: 0,
            prefixes,
            base: base.map(|s| text_on(a, s)).transpose()?,
            gensym: 0,
            allow_agg: false,
            having_aggs: Vec::new(),
            anon_as_var: true,
            in_subquery: false,
            in_data_term: false,
            update_bnode_ctx: None,
            update_op_seq: 0,
            depth: 0,
            strict_pname: false,
            version,
        })
    }

    /// 递归加深点进入（深审 C-1）：计数 +1，超限回退计数后返回 Parse 错误——
    /// 回退保证错误早退路径不滞留计数（调用方见到 Err 直接 `?` 返回，不会再
    /// 配对调用 depth_leave）
    fn depth_enter(&mut self) -> ParseResult<(), A> {
        let a = self.admission;

        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err(parse_error_on(
                a,
                format_args!("nesting depth exceeds parse limit {MAX_PARSE_DEPTH}"),
            ));
        }
        Ok(())
    }

    /// 递归加深点离开：与 depth_enter 成功路径严格对称（包裹法：先收结果再 dec，
    /// 任何 `?` 早退都不泄漏计数）
    fn depth_leave(&mut self) {
        debug_assert!(self.depth > 0, "depth_leave 与 depth_enter 必须配对");
        self.depth -= 1;
    }

    /// 批量加深（批 K T4 深审 C-3：子查询 translate 帧放大加征）——单次原子
    /// 增减，超限整体回退（不存在部分加帧滞留计数的形态）
    fn depth_enter_n(&mut self, n: usize) -> ParseResult<(), A> {
        let a = self.admission;

        self.depth += n;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= n;
            return Err(parse_error_on(
                a,
                format_args!("nesting depth exceeds parse limit {MAX_PARSE_DEPTH}"),
            ));
        }
        Ok(())
    }

    /// 与 depth_enter_n 成功路径严格对称（包裹法：先收结果再减，早退不泄漏）
    fn depth_leave_n(&mut self, n: usize) {
        debug_assert!(self.depth >= n, "depth_leave_n 与 depth_enter_n 必须配对");
        self.depth -= n;
    }

    /// 子查询递归入口（`{ SELECT ... }` 与裸 SubSelect 组共用；保留 in_subquery
    /// 字段以备后续作用域校验扩展——v1 未施加子查询投影限制，SPARQL 1.1 允许
    /// 子查询 `SELECT *`，W3C subquery 套件背书）
    ///
    /// 批 K T4 深审 C-3：每层加征 SUBQUERY_DEPTH_EXTRA 帧——本层天然计费仅
    /// parse_query_level + WHERE 组双帧，但 translate 阶段子查询臂 + 修饰器
    /// 外裹链（wrap_modifiers）帧放大 4~6+ 帧/级未计入（深审探针：带修饰器
    /// 嵌套 debug 2MB 实测 15 层过 / 20 层崩，「触发限深前的最大 translate
    /// 递归在 debug 2MB 下不溢出」校准不变式违背）。加征后 10 帧/级，实层
    /// 封顶 12（15 层安全档 20% 边际；W3C 语料嵌套峰值 ≤4 的 3× 余量）；
    /// release 本安全（60 层过 + MAX_EXEC_DEPTH=256 兜底优雅 Err），本加征
    /// 为 debug 测试线程校准不变式兜底
    fn parse_subquery(&mut self) -> ParseResult<Query, A> {
        self.depth_enter_n(SUBQUERY_DEPTH_EXTRA)?;
        let saved = self.in_subquery;
        self.in_subquery = true;
        let q = self.parse_query();
        self.in_subquery = saved;
        self.depth_leave_n(SUBQUERY_DEPTH_EXTRA);
        q
    }

    /// fresh 匿名节点名（`__t9anon_N`：用户变量/bnode 标签不会与之冲突）
    fn fresh_anon(&mut self) -> ParseResult<TermPat, A> {
        Ok({
            let a = self.admission;

            let n = self.gensym;
            self.gensym += 1;
            if self.anon_as_var {
                TermPat::Var(format_on(a, format_args!("__t9anon_{n}"))?)
            } else {
                TermPat::BlankNode(format_on(a, format_args!("__t9anon_{n}"))?)
            }
        })
    }

    // ---- 词法原语 ----

    fn peek(&self) -> Option<char> {
        self.chars[self.pos..].chars().next()
    }

    fn skip_ws(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.pos += c.len_utf8();
                }
                // SPARQL 注释：`#` 到行尾（skip_ws 只在 token 间调用，
                // 字符串/IRI 由 parse_literal/parse_iriref 整体消费，不会进这里）
                Some('#') => {
                    while let Some(c) = self.peek() {
                        self.pos += c.len_utf8();
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    /// 大小写不敏感前缀匹配（按字节比较，kw 为 ASCII，不切多字节字符）
    fn starts_with(&self, kw: &str) -> bool {
        let rest = &self.chars.as_bytes()[self.pos..];
        rest.len() >= kw.len() && rest[..kw.len()].eq_ignore_ascii_case(kw.as_bytes())
    }

    /// 词边界关键字匹配：后继为名字字符（alnum/_/-/:）时不视为关键字，
    /// 防止 "FILTER" 误匹配 "FILTERX" 或前缀名 "MIN:x"
    fn at_kw(&self, kw: &str) -> bool {
        if !self.starts_with(kw) {
            return false;
        }
        match self.chars[self.pos + kw.len()..].chars().next() {
            Some(c) => !(c.is_alphanumeric() || c == '_' || c == '-' || c == ':'),
            None => true,
        }
    }

    /// 消费符号/运算符（无词边界要求，如 "{" "||" "<="）
    fn consume(&mut self, sym: &str) -> bool {
        if self.starts_with(sym) {
            self.pos += sym.len();
            true
        } else {
            false
        }
    }

    /// 消费关键字（先跳过空白 + 词边界检查）
    fn consume_kw(&mut self, kw: &str) -> bool {
        self.skip_ws();
        if self.at_kw(kw) {
            self.pos += kw.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, sym: &str) -> ParseResult<(), A> {
        let a = self.admission;

        self.skip_ws();
        if self.consume(sym) {
            Ok(())
        } else {
            Err(parse_error_on(
                a,
                format_args!("expected {sym} at {}", self.rest_preview()),
            ))
        }
    }

    fn expect_kw(&mut self, kw: &str) -> ParseResult<(), A> {
        let a = self.admission;

        if self.consume_kw(kw) {
            Ok(())
        } else {
            Err(parse_error_on(
                a,
                format_args!("expected {kw} at {}", self.rest_preview()),
            ))
        }
    }

    /// 错误消息用的剩余输入预览（限长，避免超大查询刷屏）
    fn rest_preview(&self) -> &str {
        let count = self.chars[self.pos..]
            .chars()
            .take(30)
            .map(char::len_utf8)
            .sum::<usize>();
        &self.chars[self.pos..self.pos + count]
    }

    // ---- 查询骨架 ----

    /// 查询骨架：形态 + FROM + [WHERE] 组模式 + 解决方案修饰器（GROUP BY/HAVING/ORDER/
    /// LIMIT/OFFSET）+ 尾挂 VALUES。顶层与子查询共用（子查询由组元素分派递归进入）。
    ///
    /// 脱糖（语法层完成，Algebra 无需新算子）：
    /// - 非聚合投影 `(expr AS ?v)` → Bind 外裹（Extend 语义）；
    /// - `GROUP BY (expr AS ?v)` → Bind 内裹 + 按 fresh 变量分组；
    /// - HAVING 中的聚合 → fresh 变量 + 隐式聚合并入 Group，HAVING 整体 → Filter 外裹 Group；
    /// - CONSTRUCT WHERE 简写 → 模板从 WHERE 纯三元组模式抽取。
    fn parse_query(&mut self) -> ParseResult<Query, A> {
        self.skip_ws();
        // 聚合脱糖收集器按查询层隔离：子查询递归时保存外层收集状态，
        // 防止内层聚合混入外层 Group（反之亦然）
        let saved_aggs = std::mem::take(&mut self.having_aggs);
        let q = self.parse_query_level()?;
        self.having_aggs = saved_aggs;
        Ok(q)
    }

    /// 单层查询骨架（聚合脱糖收集器本层私有，由 parse_query 保存/恢复）。
    /// 递归加深点⑥（深审 C-1）：子查询经 parse_subquery → parse_query 回本函数——
    /// 本函数栈帧是全解析器最胖（DatasetClause + 六个 Vec + 形态元组），实测 debug
    /// 构建 2MB 栈纯子查询嵌套 80 层可扛、100 层溢出，故子查询链按「本函数 +
    /// WHERE 组」双帧 + parse_subquery 加征 8 帧计费（批 K T4 深审 C-3：translate
    /// 修饰器外裹链帧放大 4~6+ 帧/级未计入双帧口径，实层封顶 63→12，定标见
    /// SUBQUERY_DEPTH_EXTRA 与 parse_subquery 注释）。
    fn parse_query_level(&mut self) -> ParseResult<Query, A> {
        self.depth_enter()?;
        let r = self.parse_query_level_body();
        self.depth_leave();
        r
    }

    fn parse_query_level_body(&mut self) -> ParseResult<Query, A> {
        let a = self.admission;

        let (mut form, aggregations, proj_extends, construct_deferred) = self.parse_form()?;
        let mut dataset = DatasetClause::default();
        loop {
            self.skip_ws();
            if self.consume_kw("FROM") {
                self.skip_ws();
                if self.consume_kw("NAMED") {
                    dataset.named.push_on(a, self.parse_iri()?)?;
                } else {
                    dataset.default.push_on(a, self.parse_iri()?)?;
                }
            } else {
                break;
            }
        }
        // WHERE 关键字可省略（SPARQL 1.1 语法：GroupGraphPattern 直随形态/数据集子句）；
        // DESCRIBE 允许无 WHERE（仅按 IRI 目标描述，模式为空 BGP）
        self.consume_kw("WHERE");
        self.skip_ws();
        let mut pattern = if self.peek() == Some('{') {
            self.parse_group_pattern()?
        } else if matches!(form, QueryForm::Describe { .. }) {
            GroupGraphPattern::Bgp(collect_on(a, [])?)
        } else {
            return Err(parse_error_on(
                a,
                format_args!("expected {{ at {}", self.rest_preview()),
            ));
        };
        // CONSTRUCT WHERE 简写：模板 = WHERE 模式的纯三元组（TripletsWhere 仅允许三元组）
        if construct_deferred {
            let mut template = collect_bgp(a, &pattern).map_err(|_| {
                parse_error_on(a, format_args!("{}", "CONSTRUCT WHERE 只允许纯三元组模式"))
            })?;
            // 批 Q1b T4（ADR-Q1b-6，construct-5 锚）：隐式 annotation 持有者的
            // 内容三元组 fresh 化（约束三元组原样提升带入数据 reifier）
            Self::freshen_construct_where_annotations(a, &mut template)?;
            form = QueryForm::Construct { template };
        }

        let mut group_vars = Vec::new();
        let mut group_binds: Vec<(String, Expr)> = Vec::new();
        let mut having: Vec<Expr> = Vec::new();
        let mut order_by = Vec::new();
        let mut limit = None;
        let mut offset = None;
        loop {
            self.skip_ws();
            if self.consume_kw("GROUP") {
                self.expect_kw("BY")?;
                loop {
                    self.skip_ws();
                    if matches!(self.peek(), Some('?') | Some('$')) {
                        group_vars.push_on(a, self.parse_var()?)?;
                    } else if self.peek() == Some('(') {
                        // GROUP BY (expr AS ?v)：Bind 内裹 + 按 fresh 变量分组
                        self.pos += 1;
                        let e = self.parse_expr()?;
                        self.skip_ws();
                        if self.consume_kw("AS") {
                            let v = self.parse_var()?;
                            self.expect(")")?;
                            group_vars.push_on(a, v.clone_on(a)?)?;
                            group_binds.push_on(a, (v, e))?;
                        } else {
                            self.expect(")")?;
                            return Err(unsupported_error_on(
                                a,
                                format_args!(
                                    "{}",
                                    text_on(
                                        a,
                                        "GROUP BY bare expression (without AS var) not supported"
                                    )?,
                                ),
                            ));
                        }
                    } else {
                        break;
                    }
                }
            } else if self.consume_kw("HAVING") {
                // HavingCondition+：可多个连续约束（含聚合调用，allow_agg 置位脱糖）
                loop {
                    self.skip_ws();
                    self.allow_agg = true;
                    let e = self.parse_expr();
                    self.allow_agg = false;
                    having.push_on(a, e?)?;
                    self.skip_ws();
                    if self.peek() == Some('(') {
                        continue;
                    }
                    break;
                }
            } else if self.consume_kw("ORDER") {
                self.expect_kw("BY")?;
                self.parse_order_conditions(&mut order_by)?;
            } else if self.consume_kw("LIMIT") {
                limit = Some(self.parse_uint()?);
            } else if self.consume_kw("OFFSET") {
                offset = Some(self.parse_uint()?);
            } else {
                break;
            }
        }

        // GROUP BY 表达式脱糖：Bind 内裹（先算表达式再分组）
        for (v, e) in group_binds {
            pattern = GroupGraphPattern::Bind {
                inner: Box::new_on(a, pattern)?,
                var: v,
                expr: e,
            };
        }
        // GROUP BY 或投影/HAVING 聚合存在 → 包裹 Group 节点（聚合载体，对齐 T1 AST）
        let having_aggs = std::mem::take(&mut self.having_aggs);
        let agg_targets: Vec<String> =
            collect_results_on(a, aggregations.iter().map(|(v, _)| v.clone_on(a)))?;
        if !group_vars.is_empty() || !aggregations.is_empty() || !having_aggs.is_empty() {
            let mut aggs = aggregations;
            aggs.extend_on(a, having_aggs)?;
            pattern = GroupGraphPattern::Group {
                inner: Box::new_on(a, pattern)?,
                group_vars: group_vars.clone_on(a)?,
                aggregations: aggs,
            };
        }
        // HAVING → Filter 外裹（聚合已脱糖为组内变量，Filter 按组求值）
        for e in having {
            pattern = GroupGraphPattern::Filter {
                expr: e,
                inner: Box::new_on(a, pattern)?,
            };
        }
        // 尾挂 VALUES（ValuesClause 位于 GROUP BY / HAVING / 解决方案修饰器之后、
        // SELECT 投影表达式计算之前——SPARQL 1.1/1.2 §18.2.5）：按 Join 语义并入
        let mut trailing_values_vars: Vec<String> = Vec::new();
        if self.consume_kw("VALUES") {
            let v = self.parse_values()?;
            if let GroupGraphPattern::Values { vars, .. } = &v {
                for tv in vars {
                    trailing_values_vars.push_on(a, tv.clone_on(a)?)?;
                }
            }
            pattern = GroupGraphPattern::Sequence(collect_on(a, [pattern, v])?);
        }
        // 非聚合投影表达式脱糖：Bind 外裹（Extend 在分组/过滤/VALUES 之后按行求值）
        for (v, e) in &proj_extends {
            pattern = GroupGraphPattern::Bind {
                inner: Box::new_on(a, pattern)?,
                var: v.clone_on(a)?,
                expr: e.clone_on(a)?,
            };
        }
        // 静态校验：分组查询的投影变量须在 GROUP BY / 聚合 / 投影表达式 / 尾挂 VALUES 内，
        // 且投影赋值目标不得与尾挂 VALUES 已在域变量同名（SPARQL 1.1 §18.2.4.1 / §18.2.1）
        check_projection_grouping(
            a,
            &form,
            &group_vars,
            &agg_targets,
            &proj_extends,
            &trailing_values_vars,
        )?;
        Ok(Query {
            form,
            pattern,
            dataset,
            order_by,
            limit,
            offset,
        })
    }

    /// ORDER BY 条件列表：支持 `?var`、`ASC(expr)`、`DESC(expr)`、逗号或空白分隔多条件
    fn parse_order_conditions(&mut self, order_by: &mut Vec<(Expr, bool)>) -> ParseResult<(), A> {
        let a = self.admission;

        loop {
            self.skip_ws();
            let (e, asc) = if self.consume_kw("ASC") {
                self.expect("(")?;
                let e = self.parse_expr()?;
                self.expect(")")?;
                (e, true)
            } else if self.consume_kw("DESC") {
                self.expect("(")?;
                let e = self.parse_expr()?;
                self.expect(")")?;
                (e, false)
            } else {
                (self.parse_expr()?, true)
            };
            order_by.push_on(a, (e, asc))?;
            self.skip_ws();
            if self.peek() == Some(',') {
                self.pos += 1;
                continue;
            }
            // 后续修饰器关键字/ValuesClause/组结束/EOF → 条件列表结束
            if self.at_kw("LIMIT")
                || self.at_kw("OFFSET")
                || self.at_kw("GROUP")
                || self.at_kw("HAVING")
                || self.at_kw("VALUES")
                || self.peek() == Some('}')
                || self.peek().is_none()
            {
                break;
            }
        }
        Ok(())
    }

    /// 查询形态：返回 (形态, 投影聚合, 投影表达式脱糖 extends, CONSTRUCT 模板延后标记)。
    /// 聚合须挂到 Group 节点故随形态上浮；非聚合 `(expr AS ?v)` 脱糖为 Bind 外裹（随形态上浮）。
    #[allow(clippy::type_complexity)]
    fn parse_form(
        &mut self,
    ) -> ParseResult<(QueryForm, Vec<(String, AggExpr)>, Vec<(String, Expr)>, bool), A> {
        let a = self.admission;

        self.skip_ws();
        if self.consume_kw("SELECT") {
            let distinct = self.consume_kw("DISTINCT");
            // distinct/reduced 互斥（Algebra 层外裹唯一载体，parser 保证不同时置位）
            let reduced = !distinct && self.consume_kw("REDUCED");
            let mut projection = Vec::new();
            let mut aggs = Vec::new();
            let mut extends: Vec<(String, Expr)> = Vec::new();
            loop {
                self.skip_ws();
                match self.peek() {
                    Some('*') => {
                        self.pos += 1;
                        projection.push_on(a, "*".display_copy_on(a)?)?;
                    }
                    Some('?') | Some('$') => {
                        projection.push_on(a, self.parse_var()?)?;
                    }
                    Some('(') => {
                        self.pos += 1;
                        self.skip_ws();
                        if self.at_agg() {
                            // 纯聚合路径（(COUNT(...) AS ?v)）；聚合混入算术表达式
                            // （((MIN(?x)+MAX(?x))/2 AS ?v)）回退一般表达式解析——
                            // allow_agg 置位，聚合脱糖为 fresh 变量 + 隐式聚合
                            // （agg-err 套件覆盖）
                            let save = self.pos;
                            let agg = self.parse_agg()?;
                            self.skip_ws();
                            if self.at_kw("AS") {
                                self.expect_kw("AS")?;
                                let v = self.parse_var()?;
                                self.expect(")")?;
                                aggs.push_on(a, (v.clone_on(a)?, agg))?;
                                projection.push_on(a, v)?;
                            } else {
                                self.pos = save;
                                self.allow_agg = true;
                                let e = self.parse_expr();
                                self.allow_agg = false;
                                let e = e?;
                                self.expect_kw("AS")?;
                                let v = self.parse_var()?;
                                self.expect(")")?;
                                extends.push_on(a, (v.clone_on(a)?, e))?;
                                projection.push_on(a, v)?;
                            }
                        } else {
                            // 非聚合投影表达式 (expr AS ?v)：脱糖为 Bind 外裹（Extend 语义）；
                            // 聚合可在表达式内出现（allow_agg 置位脱糖）
                            self.allow_agg = true;
                            let e = self.parse_expr();
                            self.allow_agg = false;
                            let e = e?;
                            self.expect_kw("AS")?;
                            let v = self.parse_var()?;
                            self.expect(")")?;
                            extends.push_on(a, (v.clone_on(a)?, e))?;
                            projection.push_on(a, v)?;
                        }
                    }
                    _ => break,
                }
            }
            if projection.is_empty() {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", "empty SELECT projection"),
                ));
            }
            // AS 目标唯一性：重复绑定或与裸投影变量同名 → Parse（syn-bad-03 覆盖）
            {
                let mut as_targets: HashSet<&str> = HashSet::new();
                for v in aggs
                    .iter()
                    .map(|(v, _)| v)
                    .chain(extends.iter().map(|(v, _)| v))
                {
                    if !as_targets.insert_on(a, v.as_str())?
                        || projection.iter().filter(|p| *p == v).count() > 1
                    {
                        return Err(parse_error_on(
                            a,
                            format_args!("duplicate AS target ?{v} in projection"),
                        ));
                    }
                }
            }
            Ok((
                QueryForm::Select {
                    projection,
                    distinct,
                    reduced,
                },
                aggs,
                extends,
                false,
            ))
        } else if self.consume_kw("ASK") {
            Ok((
                QueryForm::Ask,
                collect_on(a, [])?,
                collect_on(a, [])?,
                false,
            ))
        } else if self.consume_kw("CONSTRUCT") {
            self.skip_ws();
            if self.peek() == Some('{') {
                self.pos += 1;
                // 模板内匿名 bnode/集合须为真实 bnode（非变量）：实例化语义
                self.anon_as_var = false;
                let template = self.parse_triples_block()?;
                self.anon_as_var = true;
                self.expect("}")?;
                Ok((
                    QueryForm::Construct { template },
                    collect_on(a, [])?,
                    collect_on(a, [])?,
                    false,
                ))
            } else {
                // CONSTRUCT WHERE 简写 / CONSTRUCT 带 FROM：模板延后从 WHERE 模式抽取
                Ok((
                    QueryForm::Construct {
                        template: collect_on(a, [])?,
                    },
                    collect_on(a, [])?,
                    collect_on(a, [])?,
                    true,
                ))
            }
        } else if self.consume_kw("DESCRIBE") {
            let mut targets = Vec::new();
            loop {
                self.skip_ws();
                match self.peek() {
                    Some('?') | Some('$') => targets.push_on(a, TermPat::Var(self.parse_var()?))?,
                    Some('<') => targets.push_on(a, TermPat::Iri(self.parse_iriref()?))?,
                    // `DESCRIBE *`：目标由 WHERE 变量决定，v1 记空列表
                    Some('*') => {
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
            Ok((
                QueryForm::Describe { targets },
                collect_on(a, [])?,
                collect_on(a, [])?,
                false,
            ))
        } else {
            Err(parse_error_on(
                a,
                format_args!(
                    "expected SELECT/ASK/CONSTRUCT/DESCRIBE at {}",
                    self.rest_preview()
                ),
            ))
        }
    }

    // ---- 组模式 ----

    /// `{ element(. element)* }`：多元素折叠为 Sequence；
    /// OPTIONAL/MINUS/BIND 以前缀部分为左操作数；FILTER 收集后外裹整组。
    /// 裸 SubSelect 必须是组唯一内容（SPARQL 1.1 语法 [69]：GroupGraphPattern =
    /// '{' ( SubSelect | GroupGraphPatternSub ) '}'——syn-bad-07 `{ {} SELECT * ... }` 非法）。
    ///
    /// 递归加深点①（深审 C-1）：`{` 组嵌套（OPTIONAL/MINUS 右支、GRAPH/SERVICE
    /// 内层、裸子组、子查询、EXISTS/NOT EXISTS 内层组全部经此递归）对称 inc/dec。
    fn parse_group_pattern(&mut self) -> ParseResult<GroupGraphPattern, A> {
        self.depth_enter()?;
        let r = self.parse_group_pattern_body();
        self.depth_leave();
        r
    }

    // Keep unrelated grammar branch temporaries out of every recursive group
    // frame. Depth entry/leave remains solely in parse_group_pattern above.
    fn parse_group_pattern_body(&mut self) -> ParseResult<GroupGraphPattern, A> {
        self.expect("{")?;
        self.skip_ws();
        if self.at_kw("SELECT") {
            return self.parse_group_subquery_after_open();
        }
        self.parse_group_parts()
    }

    #[inline(never)]
    fn parse_group_subquery_after_open(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let q = self.parse_subquery()?;
        self.expect("}")?;
        let projection = match &q.form {
            QueryForm::Select { projection, .. } => projection.clone_on(a)?,
            _ => {
                return Err(unsupported_error_on(
                    a,
                    format_args!("{}", "non-SELECT subquery"),
                ))
            }
        };
        Ok(GroupGraphPattern::Subquery {
            query: Box::new_on(a, q)?,
            projection,
        })
    }

    fn parse_group_parts(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let mut parts: Vec<GroupGraphPattern> = Vec::new();
        let mut filters: Vec<Expr> = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err(parse_error_on(a, format_args!("{}", "unterminated group"))),
                Some('}') => break,
                _ => {}
            }
            self.parse_group_part(&mut parts, &mut filters)?;
            self.skip_ws();
            if self.peek() == Some('.') {
                self.pos += 1;
            }
        }
        self.expect("}")?;
        self.finish_group_parts(parts, filters)
    }

    fn parse_group_part(
        &mut self,
        parts: &mut Vec<GroupGraphPattern>,
        filters: &mut Vec<Expr>,
    ) -> ParseResult<(), A> {
        if self.consume_kw("OPTIONAL") {
            self.parse_optional_group_part(parts)
        } else if self.consume_kw("MINUS") {
            self.parse_minus_group_part(parts)
        } else if self.consume_kw("FILTER") {
            self.parse_filter_group_part(filters)
        } else if self.consume_kw("BIND") {
            self.parse_bind_group_part(parts)
        } else {
            let element = self.parse_group_element()?;
            parts.push_on(self.admission, element)
        }
    }

    #[inline(never)]
    fn parse_optional_group_part(
        &mut self,
        parts: &mut Vec<GroupGraphPattern>,
    ) -> ParseResult<(), A> {
        let a = self.admission;
        let right = self.parse_group_pattern()?;
        let left = take_parts(a, parts)?;
        parts.push_on(
            a,
            GroupGraphPattern::Optional {
                left: Box::new_on(a, left)?,
                right: Box::new_on(a, right)?,
                filter: None,
            },
        )
    }

    #[inline(never)]
    fn parse_minus_group_part(&mut self, parts: &mut Vec<GroupGraphPattern>) -> ParseResult<(), A> {
        let a = self.admission;
        let right = self.parse_group_pattern()?;
        let left = take_parts(a, parts)?;
        parts.push_on(
            a,
            GroupGraphPattern::Minus {
                left: Box::new_on(a, left)?,
                right: Box::new_on(a, right)?,
            },
        )
    }

    #[inline(never)]
    fn parse_filter_group_part(&mut self, filters: &mut Vec<Expr>) -> ParseResult<(), A> {
        self.skip_ws();
        let expr = if self.peek() == Some('(') || self.at_kw("EXISTS") || self.at_kw("NOT") {
            self.parse_primary()?
        } else {
            self.parse_expr()?
        };
        filters.push_on(self.admission, expr)
    }

    #[inline(never)]
    fn parse_bind_group_part(&mut self, parts: &mut Vec<GroupGraphPattern>) -> ParseResult<(), A> {
        let a = self.admission;
        self.expect("(")?;
        let e = self.parse_expr()?;
        self.expect_kw("AS")?;
        let var = self.parse_var()?;
        self.expect(")")?;
        let inner = take_parts(a, parts)?;
        parts.push_on(
            a,
            GroupGraphPattern::Bind {
                inner: Box::new_on(a, inner)?,
                var,
                expr: e,
            },
        )
    }

    #[inline(never)]
    fn finish_group_parts(
        &self,
        parts: Vec<GroupGraphPattern>,
        filters: Vec<Expr>,
    ) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let mut pattern = collapse_parts(a, parts)?;
        // FILTER applies to the complete group, in its original written order.
        for e in filters {
            pattern = GroupGraphPattern::Filter {
                expr: e,
                inner: Box::new_on(a, pattern)?,
            };
        }
        Ok(pattern)
    }

    /// Whole original element dispatch; each selected branch owns its locals.
    fn parse_group_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        self.skip_ws();
        if self.consume_kw("GRAPH") {
            self.parse_graph_group_element()
        } else if self.consume_kw("SERVICE") {
            self.parse_service_group_element()
        } else if self.consume_kw("VALUES") {
            self.parse_values()
        } else if self.peek() == Some('{') {
            self.parse_union_group_element()
        } else {
            self.parse_bgp_group_element()
        }
    }

    #[inline(never)]
    fn parse_graph_group_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        self.skip_ws();
        let graph = if matches!(self.peek(), Some('?') | Some('$')) {
            GraphRef::Variable(self.parse_var()?)
        } else {
            GraphRef::Named(self.parse_iri()?)
        };
        let inner = self.parse_group_pattern()?;
        Ok(GroupGraphPattern::Graph {
            graph,
            inner: Box::new_on(a, inner)?,
        })
    }

    #[inline(never)]
    fn parse_service_group_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let silent = self.consume_kw("SILENT");
        self.skip_ws();
        let endpoint = if matches!(self.peek(), Some('?') | Some('$')) {
            TermPat::Var(self.parse_var()?)
        } else {
            TermPat::Iri(self.parse_iri()?)
        };
        let inner = self.parse_group_pattern()?;
        Ok(GroupGraphPattern::Service {
            silent,
            endpoint,
            inner: Box::new_on(a, inner)?,
        })
    }

    #[inline(never)]
    fn parse_union_group_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let mut g = self.parse_braced_element()?;
        loop {
            self.skip_ws();
            if self.consume_kw("UNION") {
                let r = self.parse_braced_element()?;
                g = GroupGraphPattern::Union {
                    left: Box::new_on(a, g)?,
                    right: Box::new_on(a, r)?,
                };
            } else {
                break;
            }
        }
        Ok(g)
    }

    #[inline(never)]
    fn parse_bgp_group_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;
        let pats = self.parse_triples_block()?;
        if pats.is_empty() {
            return Err(parse_error_on(
                a,
                format_args!("expected group element at {}", self.rest_preview()),
            ));
        }
        Ok(GroupGraphPattern::Bgp(pats))
    }

    /// Braced UNION operand: retain original SubSelect lookahead and delimiters.
    fn parse_braced_element(&mut self) -> ParseResult<GroupGraphPattern, A> {
        self.skip_ws();
        if self.ahead_subquery() {
            self.expect("{")?;
            self.parse_group_subquery_after_open()
        } else {
            self.parse_group_pattern()
        }
    }

    /// 前瞻判定 `{` 后是否子查询（跳过空白后首个词为 SELECT）
    fn ahead_subquery(&self) -> bool {
        debug_assert_eq!(self.peek(), Some('{'));
        let rest = &self.chars[self.pos + 1..];
        let trimmed = rest.trim_start();
        str_starts_kw(trimmed, "SELECT")
    }

    /// tt/reified 成员项解析（批 Q1b / ADR-Q1b-2）：`parse_term` 之上补三类成员词法——
    /// `[]` 空 bnode（非数据位 → fresh_anon〔WHERE=var/模板=bnode〕；数据位拒——
    /// bindbnode-reifier 负例锚；非空 `[ po ]` 属性列表全位拒——quoted-list-* 负例近邻）、
    /// `true`/`false` 布尔字面量（双位收——basic-8/pattern-10/11 锚）。
    fn parse_tt_member(&mut self) -> ParseResult<TermPat, A> {
        let a = self.admission;

        self.skip_ws();
        match self.peek() {
            Some('[') => {
                if self.in_data_term {
                    return Err(parse_error_on(a,format_args!("{}",text_on(a,"[] in data-position triple term member is not allowed (RDF 1.2 data grammar)")?,)));
                }
                self.pos += 1;
                self.skip_ws();
                if self.peek() != Some(']') {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "{}",
                            text_on(
                                a,
                                "non-empty [ ] property list in << >> member is not allowed"
                            )?,
                        ),
                    ));
                }
                self.pos += 1;
                Ok(self.fresh_anon()?)
            }
            _ if self.consume_kw("TRUE") => Ok(TermPat::Literal(
                "true".display_copy_on(a)?,
                Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                None,
                None,
            )),
            _ if self.consume_kw("FALSE") => Ok(TermPat::Literal(
                "false".display_copy_on(a)?,
                Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                None,
                None,
            )),
            _ => self.parse_term(),
        }
    }

    /// tt/reified 内**谓语位**成员窄解析（批 Q1b T4 补洞——bnode-predicate-*
    /// 负例锚）：仅 iri/var；`[` anon/bnode/字面量/嵌套 tt 全拒。谓语位不走
    /// parse_tt_member——anon `[]` 经 anon_as_var 脱糖为 fresh var 会逃逸
    /// `<<( )>>` 臂的事后位约束（Var 合法），须词法位直接拒收
    fn parse_tt_predicate_member(&mut self) -> ParseResult<TermPat, A> {
        let a = self.admission;

        self.skip_ws();
        match self.peek() {
            Some('?') | Some('$') => Ok(TermPat::Var(self.parse_var()?)),
            Some('<') => Ok(TermPat::Iri(self.parse_iriref()?)),
            Some(c) if c.is_alphabetic() || c == ':' => Ok(TermPat::Iri(self.parse_prefixed()?)),
            _ => Err(parse_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(
                        a,
                        "illegal predicate in << >>/<<( )>> (iri or variable only)"
                    )?,
                ),
            )),
        }
    }

    /// 项位 triple term / reified triple 解析（批 Q1 / ADR-Q2）：`<<(` → TripleTerm、
    /// `<< ` → Reified；三员经 parse_term 递归（变量/ground/嵌套全收）；尾缀 `~`/
    /// `{|`（v2-J 残余查询形态）精确拒；`<<( )>>` 内嵌 `<< ` reified 项位拒
    ///（triple term 内员 = tt 文法不含 reified——数据面同口径）。
    fn parse_tt_or_reified_item(&mut self) -> ParseResult<TermPat, A> {
        let a = self.admission;

        self.skip_ws();
        if !self.version.allows_triple_terms() {
            return Err(parse_error_on(
                a,
                format_args!(
                    "triple terms / reified triples require SPARQL 1.2 profile (active: {})",
                    self.version.as_str()
                ),
            ));
        }
        // `<<( `：pos 在首个 '<'，括号在第三个字符（pos+2）
        let bracket = self.chars[self.pos + 2..].starts_with('(');
        self.expect("<<")?;
        if bracket {
            self.expect("(")?;
        }
        let s = self.parse_tt_member()?;
        self.skip_ws();
        if self.peek() == Some('~') {
            return Err(parse_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(
                        a,
                        "reifier ~ in query triple term is not supported (RDF 1.2 query surface)"
                    )?,
                ),
            ));
        }
        // 谓语位（批 Q1b / ADR-Q1b-2）：`a` 关键字收（rdf:type——triple-on-triple-terms
        // `<<(:x a :z)>>` 锚；双位收——数据位 Turtle 同构）
        // 批 Q1b T4 补洞（bnode-predicate-anonreifier/reifier/tripleterm 负例锚）：
        // 谓语位独立窄解析——仅 iri/var；anon `[]` 经 anon_as_var 脱糖为 var 会
        // 逃逸事后位约束，故不走 parse_tt_member
        let p = if self.at_kw("a") {
            self.pos += 1;
            TermPat::Iri(RDF_TYPE.display_copy_on(a)?)
        } else {
            self.parse_tt_predicate_member()?
        };
        self.skip_ws();
        if self.peek() == Some('~') {
            return Err(parse_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(
                        a,
                        "reifier ~ in query triple term is not supported (RDF 1.2 query surface)"
                    )?,
                ),
            ));
        }
        let o = self.parse_tt_member()?;
        self.skip_ws();
        // 批 Q1-T5c：trail 尾序列（仅 reified 形态收；triple term <<( )>> 文法无尾缀）
        let mut trail: Vec<super::admitted_ast81_candidate::ReifiedTrail> = Vec::new();
        if !bracket {
            loop {
                if self.peek() == Some('~') {
                    self.pos += 1;
                    self.skip_ws();
                    let r = match self.peek() {
                        Some('?') | Some('$') => TermPat::Var(self.parse_var()?),
                        Some('<') => TermPat::Iri(self.parse_iriref()?),
                        Some('_') => {
                            self.pos += 1;
                            self.expect(":")?;
                            TermPat::BlankNode(self.parse_bnode_label()?)
                        }
                        Some(c) if c.is_alphabetic() || c == ':' => {
                            TermPat::Iri(self.parse_prefixed()?)
                        }
                        _ => {
                            return Err(parse_error_on(
                                a,
                                format_args!("{}", "expected reifier term after ~"),
                            ))
                        }
                    };
                    trail.push_on(a, super::admitted_ast81_candidate::ReifiedTrail::Reifier(r))?;
                } else if self.starts_with("{|") {
                    self.pos += 2;
                    // block：谓宾列表展开为 TriplePat 组（s 位占位 None——translate
                    // 期由 reifier 项替换；此处直接用「s 位占位 Var 由闭包后填」的
                    // 简化：以谓宾递归解析两遍法太重——用 parse_predicate_object_
                    // list_into 到临时 pats（s=fresh var），translate 替换 s）
                    let fresh = format_on(a, format_args!("__rena_blk_{}", self.gensym))?;
                    self.gensym += 1;
                    let mut pats: Vec<TriplePat> = Vec::new();
                    let holder = TermPat::Var(fresh.clone_on(a)?);
                    self.parse_predicate_object_list_into(&mut pats, &holder)?;
                    self.skip_ws();
                    if !self.starts_with("|}") {
                        return Err(parse_error_on(a, format_args!("{}", "expected |}")));
                    }
                    self.pos += 2;
                    // s 位统一替换为重ifier 由 translate 承担——此处保留 fresh var
                    // 标记（trail Block 携带 pats；translate 以「最近 reifier 项」
                    // 重写 fresh var）
                    trail.push_on(
                        a,
                        super::admitted_ast81_candidate::ReifiedTrail::Block(pats),
                    )?;
                    let _ = fresh;
                } else {
                    break;
                }
                self.skip_ws();
            }
        }
        if bracket {
            self.expect(")")?;
            self.expect(">>")?;
            // 位约束（文法 [33]/[34] + negative 套件锚 tripleterm-subject-01~06）：
            // ttSubject = iri|bnode|var（tripleTerm/reified 拒）；谓语位 = iri|var；
            // ttObject 任意项（tripleTerm 可嵌）
            // 批 Q1b（ADR-Q1b-2）：**BGP 模式/模板位** ttSubject 放宽收嵌套 tt 模式
            //（nested-tripleterm-02 `<<( <<(?S :p :o)>> :r :z )>> :q 1` 锚）；数据位
            //（VALUES/BIND/DATA 块，in_data_term）保持拒（tripleterm-subject-01~03 锚）。
            let s_ok = matches!(
                &s,
                TermPat::Iri(_) | TermPat::BlankNode(_) | TermPat::Var(_)
            ) || (!self.in_data_term && matches!(&s, TermPat::TripleTerm(_)));
            let p_ok = matches!(&p, TermPat::Iri(_) | TermPat::Var(_));
            if !s_ok || !p_ok {
                return Err(parse_error_on(a,format_args!("{}",text_on(a,"illegal member position in <<( )>> (subject: iri/bnode/var; predicate: iri/var)")?,)));
            }
            // 批 Q1b T3（ADR-Q1b-2）：数据位 tt 成员须 ground（DataBlockValue
            // 文法 TripleTermData 无变量；SPQ-140 fail-closed 锚——嵌套层经
            // parse_tt_member 递归同旗同拒）
            if self.in_data_term && [&s, &p, &o].iter().any(|m| matches!(m, TermPat::Var(_))) {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", text_on(a, "variable in data-position triple term")?,),
                ));
            }
            Ok(TermPat::TripleTerm(Box::new_on(
                a,
                super::admitted_ast81_candidate::TripleTermPat { s, p, o },
            )?))
        } else {
            self.expect(">>")?;
            Ok(TermPat::Reified(Box::new_on(
                a,
                super::admitted_ast81_candidate::ReifiedTriplePat { s, p, o, trail },
            )?))
        }
    }

    /// VALUES 内联数据：`VALUES ?v { t* }` 或 `VALUES (?v*) { (t*)* }`，UNDEF → None
    fn parse_values(&mut self) -> ParseResult<GroupGraphPattern, A> {
        let a = self.admission;

        self.skip_ws();
        let (vars, multi) = if self.peek() == Some('(') {
            self.pos += 1;
            let mut vs = Vec::new();
            loop {
                self.skip_ws();
                if self.peek() == Some(')') {
                    self.pos += 1;
                    break;
                }
                if self.peek().is_none() {
                    return Err(parse_error_on(
                        a,
                        format_args!("{}", "unterminated VALUES vars"),
                    ));
                }
                vs.push_on(a, self.parse_var()?)?;
            }
            (vs, true)
        } else {
            (collect_on(a, [self.parse_var()?])?, false)
        };
        // 批 P（v2-F 残余面）：VALUES 变量重复拒（SPARQL 1.2 语法校验——
        // syntax#duplicated-values-variable 锚：`VALUES (?a ?a) { ... }` 非法）
        {
            let mut seen = HashSet::new();
            for v in &vars {
                if !seen.insert_on(a, v)? {
                    return Err(parse_error_on(
                        a,
                        format_args!("duplicated variable ?{v} in VALUES clause"),
                    ));
                }
            }
        }
        self.expect("{")?;
        let mut rows = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err(parse_error_on(a, format_args!("{}", "unterminated VALUES"))),
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            if multi {
                self.expect("(")?;
                let mut row = Vec::new();
                loop {
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        break;
                    }
                    if self.peek().is_none() {
                        return Err(parse_error_on(
                            a,
                            format_args!("{}", "unterminated VALUES row"),
                        ));
                    }
                    row.push_on(a, self.parse_data_term()?)?;
                }
                // 静态校验：行元数须等于变量数（W3C NegativeSyntax 套件覆盖）
                if row.len() != vars.len() {
                    return Err(parse_error_on(
                        a,
                        format_args!("VALUES row arity {} != vars {}", row.len(), vars.len()),
                    ));
                }
                rows.push_on(a, row)?;
            } else {
                rows.push_on(a, collect_on(a, [self.parse_data_term()?])?)?;
            }
        }
        Ok(GroupGraphPattern::Values { vars, rows })
    }

    /// VALUES 数据项：UNDEF → None；BooleanLiteral（true/false → xsd:boolean typed
    /// literal——SPARQL 1.1 文法 `DataBlockValue ::= iri | RDFLiteral |
    /// NumericLiteral | BooleanLiteral`，批 J T5 评审 M-2：`VALUES ?v { true }`
    /// 此前落 parse_term → 前缀名展开 `cannot expand: true`）；变量非法；
    /// 其余走 parse_term
    fn parse_data_term(&mut self) -> ParseResult<Option<TermPat>, A> {
        let a = self.admission;

        self.skip_ws();
        if self.consume_kw("UNDEF") {
            return Ok(None);
        }
        if self.consume_kw("TRUE") {
            return Ok(Some(TermPat::Literal(
                "true".display_copy_on(a)?,
                Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                None,
                None,
            )));
        }
        if self.consume_kw("FALSE") {
            return Ok(Some(TermPat::Literal(
                "false".display_copy_on(a)?,
                Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                None,
                None,
            )));
        }
        // 批 Q1b（ADR-Q1b-2）：VALUES 数据项走数据产式（in_data_term 置位——tt 成员
        // `[]`/嵌套 tt 主语拒，tripleterm-subject-01/02/04/05 负例锚）；恢复式置位
        let saved = self.in_data_term;
        self.in_data_term = true;
        let t = self.parse_term();
        self.in_data_term = saved;
        match t? {
            TermPat::Var(_) => Err(parse_error_on(a, format_args!("{}", "variable in VALUES"))),
            // 批 Q1b T3（ADR-Q1b-2）：VALUES 位 reified 拒（DataBlockValue 文法无
            // reified 形态；SPQ-140 fail-closed 锚——旧落 translate_term_opt `_`
            // 臂静默 UNDEF）
            TermPat::Reified(_) => Err(parse_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(
                        a,
                        "reified << >> in VALUES is not allowed (RDF 1.2 DataBlockValue grammar)"
                    )?,
                ),
            )),
            t => Ok(Some(t)),
        }
    }

    // ---- 三元组与属性路径 ----

    /// 三元组块：连续解析三元组直到组级关键字/子组（`{`，含空组 `{}`）/组结束；
    /// `.` 为可选分隔。`[`/`(` 起首的匿名 bnode 属性列表/集合可充当主语。
    fn parse_triples_block(&mut self) -> ParseResult<Vec<TriplePat>, A> {
        let a = self.admission;

        let mut pats = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                // 子组 `{`（含空组）交还组循环分派（SPARQL 语法：三元组块后可跟组元素）
                None | Some('}') | Some('{') => break,
                Some(c)
                    if c == '?'
                        || c == '$'
                        || c == '<'
                        || c == '"'
                        || c == '\''
                        || c == '_'
                        || c == ':'
                        || c == '['
                        || c == '('
                        || c.is_alphabetic() =>
                {
                    // 组级关键字出现 → 三元组块结束，交还组循环分派
                    if GROUP_KEYWORDS.iter().any(|kw| self.at_kw(kw)) {
                        break;
                    }
                    self.parse_triple_into(&mut pats)?;
                    self.skip_ws();
                    if self.peek() == Some('.') {
                        self.pos += 1;
                    }
                }
                Some(c) => {
                    return Err(parse_error_on(
                        a,
                        format_args!("unexpected '{c}' in group at {}", self.rest_preview()),
                    ))
                }
            }
        }
        Ok(pats)
    }

    /// TriplesSameSubject：主语 + 谓宾列表（生成三元组并入 pats；
    /// `;` 多谓语、`,` 多宾语为 SPARQL 基础语法——PredicateObjectList/ObjectList）。
    /// 主语为 TriplesNode（`[ po ]` 属性列表 / `()` 集合）时后续谓宾列表可空
    /// （语法 [102]：TriplesNodePath PropertyListPath，PropertyListPath 可空——
    /// `[ :p|:q|:r ?X ]` 自身即完整三元组块，test_63 覆盖）。
    fn parse_triple_into(&mut self, pats: &mut Vec<TriplePat>) -> ParseResult<(), A> {
        let a = self.admission;

        let (s, is_triples_node) = self.parse_triple_term(pats)?;
        self.skip_ws();
        let at_verb = match self.peek() {
            // `(` 起首为括号子路径（`(ex:p1/ex:p2)* ?x`，property-path 套件覆盖）
            Some('?') | Some('$') | Some('<') | Some(':') | Some('^') | Some('!') | Some('(') => {
                true
            }
            Some(c) if c.is_alphabetic() || c == '_' => {
                // 组级关键字（FILTER/OPTIONAL/...）是谓宾列表终止符而非谓语
                !GROUP_KEYWORDS.iter().any(|kw| self.at_kw(kw))
            }
            _ => false,
        };
        if !at_verb {
            // 批 Q1（ADR-Q2）：裸语句 `<< s p o >> .`（version-01 体形态）——脱糖为
            // reifies 约束项：`<<m>> rdf:reifies <<( m )>>`（匹配语义 = 匹配 reifier）
            if let TermPat::Reified(m) = &s {
                let m = m.clone_on(a)?;
                self.expand_bare_reified(&m, pats)?;
                return Ok(());
            }
            return if is_triples_node {
                Ok(())
            } else {
                Err(parse_error_on(
                    a,
                    format_args!("expected predicate at {}", self.rest_preview()),
                ))
            };
        }
        self.parse_predicate_object_list_into(pats, &s)
    }

    /// 裸 reified 语句/主语改写共享展开（批 Q1 ADR-Q2 裸语句臂 + 批 Q1b ADR-Q1b-1
    /// Reified 主语 annotation 改写复用）：trail 语义镜像数据面（ADR-P2/P4——
    /// `<< m ~ r >>` = **单约束** `r reifies <<(m)>>`，返回主 reifier 项〔首
    /// Reifier；无 trail → fresh 补约束〕；Block 挂最近 reifier，无则 fresh 补
    /// 约束——`__rena_blk_` 占位替换）。
    /// 批 Q1b T3 修复（pattern-08 锚）：显式 Reifier 时不再附加 fresh 首约束——
    /// 旧双重发射（fresh 存在性约束 + 显式约束）在多 reifies 边数据上笛卡儿过产
    ///（pattern-08 实测 5v1）。
    fn expand_bare_reified(
        &mut self,
        m: &super::admitted_ast81_candidate::ReifiedTriplePat,
        pats: &mut Vec<TriplePat>,
    ) -> ParseResult<TermPat, A> {
        let a = self.admission;

        let mk_tt = || -> ParseResult<TermPat, A> {
            Ok({
                TermPat::TripleTerm(Box::new_on(
                    a,
                    super::admitted_ast81_candidate::TripleTermPat {
                        s: m.s.clone_on(a)?,
                        p: m.p.clone_on(a)?,
                        o: m.o.clone_on(a)?,
                    },
                )?)
            })
        };
        let mut primary: Option<TermPat> = None; // 主 reifier（首 Reifier / fresh）
        let mut recent: Option<TermPat> = None; // block 挂靠点
                                                // 闭包外提 gensym 借用冲突规避：fresh 命名内联
        for t in &m.trail {
            match t {
                super::admitted_ast81_candidate::ReifiedTrail::Reifier(r) => {
                    pats.push_on(
                        a,
                        TriplePat {
                            s: r.clone_on(a)?,
                            p: PredicatePat::Iri(
                                "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                    .display_copy_on(a)?,
                            ),
                            o: mk_tt()?,
                        },
                    )?;
                    if primary.is_none() {
                        primary = Some(r.clone_on(a)?);
                    }
                    recent = Some(r.clone_on(a)?);
                }
                super::admitted_ast81_candidate::ReifiedTrail::Block(block_pats) => {
                    let host = match &recent {
                        Some(r) => r.clone_on(a)?,
                        None => {
                            let f = TermPat::Var(format_on(
                                a,
                                format_args!("__rena_preif_{}", self.gensym),
                            )?);
                            self.gensym += 1;
                            pats.push_on(
                                a,
                                TriplePat {
                                    s: f.clone_on(a)?,
                                    p: PredicatePat::Iri(
                                        "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                            .display_copy_on(a)?,
                                    ),
                                    o: mk_tt()?,
                                },
                            )?;
                            if primary.is_none() {
                                primary = Some(f.clone_on(a)?);
                            }
                            recent = Some(f.clone_on(a)?);
                            f
                        }
                    };
                    for bp in block_pats {
                        let bs = match &bp.s {
                            TermPat::Var(v) if v.starts_with("__rena_blk_") => host.clone_on(a)?,
                            other => other.clone_on(a)?,
                        };
                        pats.push_on(
                            a,
                            TriplePat {
                                s: bs,
                                p: bp.p.clone_on(a)?,
                                o: bp.o.clone_on(a)?,
                            },
                        )?;
                    }
                }
            }
        }
        Ok(match primary {
            Some(r) => r,
            None => {
                let f = TermPat::Var(format_on(a, format_args!("__rena_preif_{}", self.gensym))?);
                self.gensym += 1;
                pats.push_on(
                    a,
                    TriplePat {
                        s: f.clone_on(a)?,
                        p: PredicatePat::Iri(
                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                .display_copy_on(a)?,
                        ),
                        o: mk_tt()?,
                    },
                )?;
                f
            }
        })
    }

    /// annotation 谓语转项位（批 Q1-T5c 既有口径，批 Q1b 抽为共享助手供 `~`/`{|` 双臂）：
    /// Iri 直转；变量谓语占位（Path(Iri("?v"))）转 Var；真路径入 triple term p 位拒
    ///（annotated-reifier-path 负例锚——`?s :p/:q ?o ~ :iri` 形态拒收保持）
    fn annotation_pred_to_term_pat(a: &A, p: &PredicatePat) -> ParseResult<TermPat, A> {
        match p {
            PredicatePat::Iri(x) => Ok(TermPat::Iri(x.clone_on(a)?)),
            PredicatePat::Path(PathExpr::Iri(x)) if x.starts_with('?') => {
                Ok(TermPat::Var(x[1..].display_copy_on(a)?))
            }
            _ => Err(parse_error_on(
                a,
                format_args!(
                    "{}",
                    text_on(a, "property path in annotated triple predicate unsupported")?,
                ),
            )),
        }
    }

    /// CONSTRUCT WHERE 简写模板后处理（批 Q1b T4 / ADR-Q1b-6，construct-5 锚）：
    /// WHERE 侧 annotation 脱糖产物中，隐式持有者变量（`__rena_ahld_` 前缀）的
    /// reifies 约束三元组**原样提升**（行绑定把数据 reifier 带入输出——期望
    /// `_:reifier1 rdf:reifies <<( :a :b :c )>>`），而同持有者的**内容三元组**
    ///（谓语非 rdf:reifies）主语改写为 fresh 占位 bnode `__rena_cw_{持有者变量名}`
    /// 并补一条同占位的 reifies 约束——eval 侧按**持有者绑定值**键控 fresh 化
    ///（results.rs BlankNode 臂 `__rena_cw_` 前缀通道：同数据 reifier 的多行匹配
    /// 共享同一 fresh——Jena 6.1.0 实证锚：construct-5「内容三元组亦匹配 reifies
    /// 边」的次生行四 quad 收敛 + 双 reifier 探针七 quad）。显式 `~ ?t` 命名
    /// reifier（用户变量，无内部前缀）与 reified 主语改写锚（`__rena_preif_`）
    /// 保持原样。
    fn freshen_construct_where_annotations(
        a: &A,
        template: &mut Vec<TriplePat>,
    ) -> ParseResult<(), A> {
        const REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
        // 1) 隐式持有者 → 其 reifies 约束的 triple term 成员（首条约束为准）
        let mut holders: HashMap<String, super::admitted_ast81_candidate::TripleTermPat> =
            HashMap::new();
        for t in template.iter() {
            if let (TermPat::Var(v), PredicatePat::Iri(pv), TermPat::TripleTerm(tt)) =
                (&t.s, &t.p, &t.o)
            {
                if v.starts_with("__rena_ahld_")
                    && pv == REIFIES
                    && holders.lookup_on(a, v.as_str())?.is_none()
                {
                    holders.insert_on(a, v.clone_on(a)?, (**tt).clone_on(a)?)?;
                }
            }
        }
        if holders.is_empty() {
            return Ok(());
        }
        // 2) 内容三元组主语 fresh 占位化 + 补同占位 reifies 约束（标签直取持有者
        //    变量名——eval 以持有者绑定值键控，无需 gensym）
        let mut extra: Vec<TriplePat> = Vec::new();
        for t in template.iter_mut() {
            let v = match &t.s {
                TermPat::Var(v) if holders.lookup_on(a, v.as_str())?.is_some() => v.clone_on(a)?,
                _ => continue,
            };
            if matches!(&t.p, PredicatePat::Iri(pv) if pv == REIFIES) {
                continue; // 约束本体原样提升
            }
            let label = format_on(a, format_args!("__rena_cw_{v}"))?;
            let tt = holders
                .lookup_on(a, v.as_str())?
                .expect("holder 已查证")
                .clone_on(a)?;
            t.s = TermPat::BlankNode(label.clone_on(a)?);
            extra.push_on(
                a,
                TriplePat {
                    s: TermPat::BlankNode(label),
                    p: PredicatePat::Iri(REIFIES.display_copy_on(a)?),
                    o: TermPat::TripleTerm(Box::new_on(a, tt)?),
                },
            )?;
        }
        template.extend_on(a, extra)?;

        Ok(())
    }

    /// 谓宾列表：verb objectList (`;` (verb objectList)?)*——尾挂 `;` 合法（后继
    /// 为 `.`/`}`/`]`/组级关键字/EOF 时列表结束）
    fn parse_predicate_object_list_into(
        &mut self,
        pats: &mut Vec<TriplePat>,
        s: &TermPat,
    ) -> ParseResult<(), A> {
        let a = self.admission;

        loop {
            let p = self.parse_predicate()?;
            // 宾语列表：object (`,` object)*
            loop {
                let (o, _) = self.parse_triple_term(pats)?;
                let pushed = TriplePat {
                    s: s.clone_on(a)?,
                    p: p.clone_on(a)?,
                    o: o.clone_on(a)?,
                };
                // 批 Q1b T3 修复（pattern-06/07 锚）：语句本体下标先记——下方
                // expand_bare_reified 会再推约束项入列，`pats.last_mut()` 取到的
                // 是约束项而非语句本体（旧实现改写落空→语句 Reified 主语残留，
                // translate 二次脱糖双展开）
                pats.push_on(a, pushed)?;
                let stmt_idx = pats.len() - 1;
                self.skip_ws();
                // 批 Q1b（ADR-Q1b-1）：普通三元组后 annotation 序列全形态——
                // `(reifier | annotationBlock)*`（镜像批 P 数据面 Turtle [35] 语义：
                // block 挂**最近** reifier、无则 fresh 补 reifies、块消费后置空）；
                // `~` 三形态（iri/bnode/var/裸 fresh——annotation-reifier 族 +
                // pattern-08 `~ ?t` 锚）。模板/数据位（anon_as_var=false）保持批 Q1-T5c
                // 旧臂逐字（块内 var 脱糖形态——模板语义清偿归 T4/ADR-Q1b-6）。
                if self.anon_as_var {
                    // WHERE 模式位：reifier/块成员 = fresh var + reifies 约束
                    // 批 Q1b（annotation-reifier-05 锚）：主语为 Reified(m) 的语句带
                    // annotation 时，先做**解析期主语改写**——语句主语替换为 reifier
                    // fresh var R + 复用裸语句展开（`R rdf:reifies <<(m)>>` + trail
                    // 展开，与 parse_triple_into 裸语句臂同路），annotation 的 tt
                    // 主语位用 R（语义 = 注解的是「R p o」这条语句，R = 内层 reified
                    // 的 reifier 值——与数据面 `<<s p o>> p2 o2 ~ r` 展开同构）。
                    let mut s_ann: TermPat = s.clone_on(a)?;
                    if let TermPat::Reified(m) = s {
                        let r_term = self.expand_bare_reified(m, pats)?;
                        // 语句主语改写：语句本体（stmt_idx，先于 expand 推约束项
                        // 入列）s 位替换为 R——索引定位，不受 expand 副作用影响
                        if matches!(&pats[stmt_idx].s, TermPat::Reified(_)) {
                            pats[stmt_idx].s = r_term.clone_on(a)?;
                        }
                        s_ann = r_term;
                    }
                    let s = &s_ann;
                    let mut recent: Option<TermPat> = None;
                    loop {
                        self.skip_ws();
                        if self.peek() == Some('~') {
                            if !self.version.allows_triple_terms() {
                                return Err(parse_error_on(
                                    a,
                                    format_args!(
                                        "reifier ~ requires SPARQL 1.2 profile (active: {})",
                                        self.version.as_str()
                                    ),
                                ));
                            }
                            self.pos += 1;
                            self.skip_ws();
                            let r = match self.peek() {
                                Some('?') | Some('$') => TermPat::Var(self.parse_var()?),
                                Some('<') => TermPat::Iri(self.parse_iriref()?),
                                Some('_') => {
                                    self.pos += 1;
                                    self.expect(":")?;
                                    TermPat::BlankNode(self.parse_bnode_label()?)
                                }
                                Some(c) if c.is_alphabetic() || c == ':' => {
                                    TermPat::Iri(self.parse_prefixed()?)
                                }
                                // 裸 `~`（数据面 rt-07/08 同形态）→ fresh reifier var
                                // 批 Q1b T4：annotation 持有者独立命名空间
                                // `__rena_ahld_`（与 reified 主语改写锚的
                                // `__rena_preif_` 分离——CONSTRUCT WHERE 简写模板
                                // fresh 化只认 annotation 持有者，ADR-Q1b-6）
                                _ => TermPat::Var({
                                    let f =
                                        format_on(a, format_args!("__rena_ahld_{}", self.gensym))?;
                                    self.gensym += 1;
                                    f
                                }),
                            };
                            // `r rdf:reifies <<(s p o)>>` 约束项
                            pats.push_on(
                                a,
                                TriplePat {
                                    s: r.clone_on(a)?,
                                    p: PredicatePat::Iri(
                                        "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                            .display_copy_on(a)?,
                                    ),
                                    o: TermPat::TripleTerm(Box::new_on(
                                        a,
                                        super::admitted_ast81_candidate::TripleTermPat {
                                            s: s.clone_on(a)?,
                                            p: Self::annotation_pred_to_term_pat(a, &p)?,
                                            o: o.clone_on(a)?,
                                        },
                                    )?),
                                },
                            )?;
                            recent = Some(r);
                        } else if self.starts_with("{|") {
                            if !self.version.allows_triple_terms() {
                                return Err(parse_error_on(
                                    a,
                                    format_args!(
                                        "annotation {{| |}} requires SPARQL 1.2 profile (active: {})",
                                        self.version.as_str()
                                    ),
                                ));
                            }
                            self.pos += 2;
                            // block 挂最近 reifier；无则 fresh 并补产 reifies（块后重置）
                            let holder = match recent.take() {
                                Some(r) => r,
                                None => {
                                    let fresh =
                                        format_on(a, format_args!("__rena_ahld_{}", self.gensym))?;
                                    self.gensym += 1;
                                    pats.push_on(a,TriplePat {
                                        s: TermPat::Var(fresh.clone_on(a)?),
                                        p: PredicatePat::Iri(
                                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                                .display_copy_on(a)?,
                                        ),
                                        o: TermPat::TripleTerm(Box::new_on(a,
                                            super::admitted_ast81_candidate::TripleTermPat {
                                                s: s.clone_on(a)?,
                                                p: Self::annotation_pred_to_term_pat(a, &p)?,
                                                o: o.clone_on(a)?,
                                            },
                                        )?),
                                    })?;
                                    TermPat::Var(fresh)
                                }
                            };
                            self.parse_predicate_object_list_into(pats, &holder)?;
                            self.skip_ws();
                            if !self.starts_with("|}") {
                                return Err(parse_error_on(a, format_args!("{}", "expected |}")));
                            }
                            self.pos += 2;
                        } else {
                            break;
                        }
                        self.skip_ws();
                    }
                } else {
                    // 批 Q1b T4（ADR-Q1b-6 修订——计划稿 ②「Reified 主语位模板项组」
                    // 改道解析期 fresh **bnode** 持有者，修订由：多谓宾对 block 逐对
                    // 独立 fresh 是过产，bnode 持有者同块共享/行级重命名与数据面
                    // `{| |}` 单 bnode 语义同构，零 eval 改动）：模板/数据位
                    // annotation 序列全形态——镜像 WHERE 臂 `(reifier |
                    // annotationBlock)*`（block 挂最近 reifier、块消费后置空）。
                    // 隐式持有者 = 解析期 fresh bnode：模板位 `__rena_preif_N`
                    //（CONSTRUCT `_r{row}` / INSERT 模板 bnode_map 行级重命名——
                    // update-2 双行双 reifier 锚）；数据位 `__rena_dreif_N`
                    //（verbatim ground 落地——update-3「variable in DATA block」锚，
                    // DELETE DATA bnode 拒收既有口径天然延伸）。Reified 主语语句
                    // 带 annotation：eval 每解独立 fresh 无法共享身份 → fail-closed。
                    let mut recent: Option<TermPat> = None;
                    loop {
                        self.skip_ws();
                        if self.peek() == Some('~') {
                            if !self.version.allows_triple_terms() {
                                return Err(parse_error_on(
                                    a,
                                    format_args!(
                                        "reifier ~ requires SPARQL 1.2 profile (active: {})",
                                        self.version.as_str()
                                    ),
                                ));
                            }
                            if matches!(s, TermPat::Reified(_)) {
                                return Err(parse_error_on(a,format_args!("{}",text_on(a,"annotation on reified-subject statement in template/data unsupported")?,)));
                            }
                            self.pos += 1;
                            self.skip_ws();
                            let r = match self.peek() {
                                Some('?') | Some('$') => TermPat::Var(self.parse_var()?),
                                Some('<') => TermPat::Iri(self.parse_iriref()?),
                                Some('_') => {
                                    self.pos += 1;
                                    self.expect(":")?;
                                    TermPat::BlankNode(self.parse_bnode_label()?)
                                }
                                Some(c) if c.is_alphabetic() || c == ':' => {
                                    TermPat::Iri(self.parse_prefixed()?)
                                }
                                // 裸 `~`：模板/数据位各有 fresh bnode 命名空间
                                _ => {
                                    let prefix = if self.in_data_term {
                                        "__rena_dreif_"
                                    } else {
                                        "__rena_preif_"
                                    };
                                    let f = format_on(a, format_args!("{prefix}{}", self.gensym))?;
                                    self.gensym += 1;
                                    TermPat::BlankNode(f)
                                }
                            };
                            // `r rdf:reifies <<(s p o)>>` 约束项
                            pats.push_on(
                                a,
                                TriplePat {
                                    s: r.clone_on(a)?,
                                    p: PredicatePat::Iri(
                                        "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                            .display_copy_on(a)?,
                                    ),
                                    o: TermPat::TripleTerm(Box::new_on(
                                        a,
                                        super::admitted_ast81_candidate::TripleTermPat {
                                            s: s.clone_on(a)?,
                                            p: Self::annotation_pred_to_term_pat(a, &p)?,
                                            o: o.clone_on(a)?,
                                        },
                                    )?),
                                },
                            )?;
                            recent = Some(r);
                        } else if self.starts_with("{|") {
                            if !self.version.allows_triple_terms() {
                                return Err(parse_error_on(
                                    a,
                                    format_args!(
                                        "annotation {{| |}} requires SPARQL 1.2 profile (active: {})",
                                        self.version.as_str()
                                    ),
                                ));
                            }
                            if matches!(s, TermPat::Reified(_)) {
                                return Err(parse_error_on(a,format_args!("{}",text_on(a,"annotation on reified-subject statement in template/data unsupported")?,)));
                            }
                            self.pos += 2;
                            // block 挂最近 reifier；无则 fresh bnode 并补产 reifies（块后重置）
                            let holder = match recent.take() {
                                Some(r) => r,
                                None => {
                                    let prefix = if self.in_data_term {
                                        "__rena_dreif_"
                                    } else {
                                        "__rena_preif_"
                                    };
                                    let fresh =
                                        format_on(a, format_args!("{prefix}{}", self.gensym))?;
                                    self.gensym += 1;
                                    pats.push_on(a,TriplePat {
                                        s: TermPat::BlankNode(fresh.clone_on(a)?),
                                        p: PredicatePat::Iri(
                                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"
                                                .display_copy_on(a)?,
                                        ),
                                        o: TermPat::TripleTerm(Box::new_on(a,
                                            super::admitted_ast81_candidate::TripleTermPat {
                                                s: s.clone_on(a)?,
                                                p: Self::annotation_pred_to_term_pat(a, &p)?,
                                                o: o.clone_on(a)?,
                                            },
                                        )?),
                                    })?;
                                    TermPat::BlankNode(fresh)
                                }
                            };
                            self.parse_predicate_object_list_into(pats, &holder)?;
                            self.skip_ws();
                            if !self.starts_with("|}") {
                                return Err(parse_error_on(a, format_args!("{}", "expected |}")));
                            }
                            self.pos += 2;
                        } else {
                            break;
                        }
                        self.skip_ws();
                    }
                }
                if self.peek() == Some(',') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.skip_ws();
            if self.peek() == Some(';') {
                self.pos += 1;
                self.skip_ws();
                match self.peek() {
                    None | Some('.') | Some('}') | Some(']') => break,
                    _ if GROUP_KEYWORDS.iter().any(|kw| self.at_kw(kw)) => break,
                    _ => {}
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// 三元组主/宾语项：普通项 / 匿名 bnode 属性列表 `[ ... ]` / 集合 `( ... )`。
    /// 返回 (项, 是否 TriplesNode)——TriplesNode 后续谓宾列表可空（语法 [102]）。
    /// 生成三元组并入 pats；匿名节点形态由 anon_as_var 决定（WHERE 模式=fresh 变量，
    /// CONSTRUCT 模板=真实 bnode）。
    ///
    /// 递归加深点②（深审 C-1）：`[` bnode 属性表与 `(` 集合都递归回本函数
    /// （`[` → 谓宾列表 → 宾语项；`(` → 集合元素项），对称 inc/dec。
    fn parse_triple_term(&mut self, pats: &mut Vec<TriplePat>) -> ParseResult<(TermPat, bool), A> {
        self.depth_enter()?;
        let r = self.parse_triple_term_body(pats);
        self.depth_leave();
        r
    }

    fn parse_triple_term_body(
        &mut self,
        pats: &mut Vec<TriplePat>,
    ) -> ParseResult<(TermPat, bool), A> {
        let a = self.admission;

        self.skip_ws();
        match self.peek() {
            Some('[') => {
                self.pos += 1;
                self.skip_ws();
                let node = self.fresh_anon()?;
                if self.peek() == Some(']') {
                    self.pos += 1;
                    return Ok((node, true));
                }
                // bnode 属性列表：以匿名节点为主语的谓宾列表
                self.parse_predicate_object_list_into(pats, &node)?;
                self.expect("]")?;
                Ok((node, true))
            }
            Some('(') => {
                // 集合：(item*) → rdf:first/rdf:rest 链（空集合 → rdf:nil）
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(')') {
                    self.pos += 1;
                    return Ok((TermPat::Iri(RDF_NIL.display_copy_on(a)?), true));
                }
                let head = self.fresh_anon()?;
                let mut cur = head.clone_on(a)?;
                loop {
                    let (item, _) = self.parse_triple_term(pats)?;
                    pats.push_on(
                        a,
                        TriplePat {
                            s: cur.clone_on(a)?,
                            p: PredicatePat::Iri(RDF_FIRST.display_copy_on(a)?),
                            o: item,
                        },
                    )?;
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        pats.push_on(
                            a,
                            TriplePat {
                                s: cur,
                                p: PredicatePat::Iri(RDF_REST.display_copy_on(a)?),
                                o: TermPat::Iri(RDF_NIL.display_copy_on(a)?),
                            },
                        )?;
                        break;
                    }
                    let next = self.fresh_anon()?;
                    pats.push_on(
                        a,
                        TriplePat {
                            s: cur.clone_on(a)?,
                            p: PredicatePat::Iri(RDF_REST.display_copy_on(a)?),
                            o: next.clone_on(a)?,
                        },
                    )?;
                    cur = next;
                }
                Ok((head, true))
            }
            _ => Ok((self.parse_term()?, false)),
        }
    }

    /// 谓语位：`a` → rdf:type；`?var` → 变量谓语（Path(Iri("?name")) 占位编码）；
    /// 否则按属性路径解析，纯 IRI 路径归约为 PredicatePat::Iri
    fn parse_predicate(&mut self) -> ParseResult<PredicatePat, A> {
        let a = self.admission;

        self.skip_ws();
        if matches!(self.peek(), Some('?') | Some('$')) {
            let v = self.parse_var()?;
            // AST 无变量谓语变体（对齐 T1）：编码为 Path(Iri("?name"))，T6 执行器识别
            return Ok(PredicatePat::Path(PathExpr::Iri(format_on(
                a,
                format_args!("?{v}"),
            )?)));
        }
        let path = self.parse_path_alt()?;
        Ok(match path {
            PathExpr::Iri(s) => PredicatePat::Iri(s),
            p => PredicatePat::Path(p),
        })
    }

    /// 路径交替：seq ('|' seq)*
    fn parse_path_alt(&mut self) -> ParseResult<PathExpr, A> {
        let a = self.admission;

        let mut l = self.parse_path_seq()?;
        loop {
            self.skip_ws();
            if self.peek() == Some('|') && !self.starts_with("||") {
                self.pos += 1;
                let r = self.parse_path_seq()?;
                l = PathExpr::Alternative(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    /// 路径序列：unary ('/' unary)*
    fn parse_path_seq(&mut self) -> ParseResult<PathExpr, A> {
        let a = self.admission;

        let mut l = self.parse_path_unary()?;
        loop {
            self.skip_ws();
            if self.peek() == Some('/') {
                self.pos += 1;
                let r = self.parse_path_unary()?;
                l = PathExpr::Sequence(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    /// 路径一元：`^` 逆向前缀 + `?`/`*`/`+` 闭包后缀。
    /// 递归加深点③（深审 C-1）：`^` 前缀链直接递归本函数；`(` 括号子路径经
    /// parse_path_primary → parse_path_alt/seq 回到本函数，对称 inc/dec。
    fn parse_path_unary(&mut self) -> ParseResult<PathExpr, A> {
        self.depth_enter()?;
        let r = self.parse_path_unary_body();
        self.depth_leave();
        r
    }

    fn parse_path_unary_body(&mut self) -> ParseResult<PathExpr, A> {
        let a = self.admission;

        self.skip_ws();
        let mut p = if self.peek() == Some('^') {
            self.pos += 1;
            PathExpr::Inverse(Box::new_on(a, self.parse_path_unary()?)?)
        } else {
            self.parse_path_primary()?
        };
        // 闭包后缀紧贴路径（不跳过空白）：`?s :p ?o` 中 `?o` 是宾语变量而非 ZeroOrOne；
        // `?` 后随名字字符时必为变量（词法最长匹配），仅独立 `?` 才是 ZeroOrOne
        match self.peek() {
            Some('?')
                if !self.chars[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_') =>
            {
                self.pos += 1;
                p = PathExpr::ZeroOrOne(Box::new_on(a, p)?);
            }
            Some('*') => {
                self.pos += 1;
                p = PathExpr::ZeroOrMore(Box::new_on(a, p)?);
            }
            Some('+') => {
                self.pos += 1;
                p = PathExpr::OneOrMore(Box::new_on(a, p)?);
            }
            _ => {}
        }
        Ok(p)
    }

    /// 路径原子：IRI（`<iri>`/前缀名/`a`）、否定属性集 `!` 分支（批 J T3）或括号子路径
    fn parse_path_primary(&mut self) -> ParseResult<PathExpr, A> {
        let a = self.admission;

        self.skip_ws();
        if self.peek() == Some('(') {
            self.pos += 1;
            let p = self.parse_path_alt()?;
            self.expect(")")?;
            return Ok(p);
        }
        // 否定属性集（NegatedPropertySet，SPARQL §9.1）：`!iri`/`!^iri`/`!a` 裸形态
        // 与 `!(iri|^iri|a|...)` 括号形态；`a` 关键字展开为 rdf:type；空否定集 → Parse 拒
        if self.peek() == Some('!') {
            self.pos += 1;
            self.skip_ws();
            let mut direct: Vec<NamedNode> = Vec::new();
            let mut inverse: Vec<NamedNode> = Vec::new();
            if self.peek() == Some('(') {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        break;
                    }
                    let rev = if self.peek() == Some('^') {
                        self.pos += 1;
                        true
                    } else {
                        false
                    };
                    self.skip_ws();
                    // PathOneInPropertySet ::= iri | 'a' | '^' ( iri | 'a' )
                    let iri = if self.peek_is_a_keyword() {
                        self.pos += 1;
                        RDF_TYPE.display_copy_on(a)?
                    } else {
                        self.parse_iri()?
                    };
                    if rev {
                        inverse.push_on(a, NamedNode::new_on(a, iri)?)?;
                    } else {
                        direct.push_on(a, NamedNode::new_on(a, iri)?)?;
                    }
                    self.skip_ws();
                    if self.peek() == Some('|') && !self.starts_with("||") {
                        self.pos += 1;
                    } else if self.peek() == Some(')') {
                        self.pos += 1;
                        break;
                    } else {
                        return Err(parse_error_on(
                            a,
                            format_args!(
                                "expected | or ) in negated property set at {}",
                                self.rest_preview()
                            ),
                        ));
                    }
                }
            } else {
                let rev = if self.peek() == Some('^') {
                    self.pos += 1;
                    true
                } else {
                    false
                };
                self.skip_ws();
                let iri = if self.peek_is_a_keyword() {
                    self.pos += 1;
                    RDF_TYPE.display_copy_on(a)?
                } else {
                    self.parse_iri()?
                };
                if rev {
                    inverse.push_on(a, NamedNode::new_on(a, iri)?)?;
                } else {
                    direct.push_on(a, NamedNode::new_on(a, iri)?)?;
                }
            }
            if direct.is_empty() && inverse.is_empty() {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", "empty negated property set"),
                ));
            }
            return Ok(PathExpr::Negated { direct, inverse });
        }
        if self.peek_is_a_keyword() {
            self.pos += 1;
            return Ok(PathExpr::Iri(RDF_TYPE.display_copy_on(a)?));
        }
        Ok(PathExpr::Iri(self.parse_iri()?))
    }

    /// `a` 关键字判定：当前位置恰为裸词 "a"（后继非名字字符）
    fn peek_is_a_keyword(&self) -> bool {
        self.peek() == Some('a')
            && match self.chars[self.pos + 1..].chars().next() {
                Some(c) => !(c.is_alphanumeric() || c == '_' || c == '-' || c == ':'),
                None => true,
            }
    }

    // ---- 项与词法 ----

    /// 项：变量 / `<iri>` / 前缀名 / 字面量（字符串/数字，含负号数字）/ `_:bnode`
    fn parse_term(&mut self) -> ParseResult<TermPat, A> {
        let a = self.admission;

        self.skip_ws();
        match self.peek() {
            Some('?') | Some('$') => Ok(TermPat::Var(self.parse_var()?)),
            Some('<') if self.chars[self.pos + 1..].starts_with('<') => {
                self.parse_tt_or_reified_item()
            }
            Some('<') => Ok(TermPat::Iri(self.parse_iriref()?)),
            Some('"') | Some('\'') => {
                let (lex, dt, lang, dir) = self.parse_literal()?;
                Ok(TermPat::Literal(lex, dt, lang, dir))
            }
            Some(c) if c.is_ascii_digit() => {
                let (lex, dt) = self.parse_number()?;
                Ok(TermPat::Literal(lex, Some(dt), None, None))
            }
            // 负数字面量（`-5` / `-1.5`：词法直接带负号）
            Some('-')
                if self.chars[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit()) =>
            {
                self.pos += 1;
                let (lex, dt) = self.parse_number()?;
                Ok(TermPat::Literal(
                    format_on(a, format_args!("-{lex}"))?,
                    Some(dt),
                    None,
                    None,
                ))
            }
            // 点起首小数（`.5`：SPARQL 1.1 `DECIMAL ::= [0-9]* '.' [0-9]+`；
            // 批 J T5 评审 M-2 核查 NumericLiteral 覆盖——此前落前缀名展开 cannot expand）
            Some('.')
                if self.chars[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit()) =>
            {
                let (lex, dt) = self.parse_number()?;
                Ok(TermPat::Literal(lex, Some(dt), None, None))
            }
            Some('_') => {
                self.pos += 1;
                self.expect(":")?;
                Ok(TermPat::BlankNode(self.parse_bnode_label()?))
            }
            // BooleanLiteral（SPARQL 1.1 文法 `GraphTerm ::= iri | RDFLiteral |
            // NumericLiteral | BooleanLiteral | ...`——三元组主/宾位合法项；批 S T5
            // SPQ-181 锚：CONSTRUCT 模板 `$this ex:isSmall true .` 此前落 fallthrough
            // 前缀名展开 → `cannot expand: true`，与批 J T5 VALUES 位修复同型，
            // 上提至 GraphTerm 单点收口；at_kw 词边界保 `true:x`/`true-x` 前缀名不误判）
            Some(c) if c.is_alphabetic() && self.at_kw("TRUE") => {
                self.pos += 4;
                Ok(TermPat::Literal(
                    "true".display_copy_on(a)?,
                    Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                    None,
                    None,
                ))
            }
            Some(c) if c.is_alphabetic() && self.at_kw("FALSE") => {
                self.pos += 5;
                Ok(TermPat::Literal(
                    "false".display_copy_on(a)?,
                    Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
                    None,
                    None,
                ))
            }
            Some(_) => Ok(TermPat::Iri(self.parse_prefixed()?)),
            None => Err(parse_error_on(
                a,
                format_args!("{}", "unexpected end, expected term"),
            )),
        }
    }

    fn parse_var(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        self.skip_ws();
        // 批 N T1（Debt #14 委托通路）：VAR2 `$` 变量符纳入（SPARQL 1.1 语法
        // `VAR2 ::= '$' VARNAME`——SHACL-SPARQL 查询规范形态 `$this`/$value 等；
        // 既有 `?` 形态零影响，$this 与 ?this 归并同一变量名）
        if !matches!(self.peek(), Some('?') | Some('$')) {
            return Err(parse_error_on(
                a,
                format_args!("expected variable at {}", self.rest_preview()),
            ));
        }
        self.pos += 1;
        let name = self.read_ident()?;
        // 深审 M-1（批 J 终审闭环，红绿证据：ee270c2 后用户查询可构造 `?__g_g`
        // 等 `__` 起首变量，与物理层隐藏变量（`__g_<v>` 子查询图身份回填源、
        // `__t9having_*`/`__t9anon_*` 脱糖 fresh 名）撞名 → 静默错结果；现解析期
        // 拒绝（400，Parse 语义）——引擎内部名不经用户输入，`__` 前缀成为内部
        // 保留命名空间，碰撞不可达。与 `?x_$_b1` 不可构造（`$` 不在标识符字符集）
        // 同款收口方向；bnode 标签面批 Q1b T6 收口（parse_bnode_label——`__rena_cw_` 键控通道撞面登记后延伸）。
        if name.starts_with("__") {
            return Err(parse_error_on(a,format_args!(
                "variable names starting with '__' are reserved (engine internal namespace): ?{name}"
            )));
        }
        Ok(name)
    }

    /// 标识符：alnum + '_'（变量名/bnode 标签/lang tag 的主体）
    fn read_ident(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_alphanumeric() || c == '_' {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(parse_error_on(
                a,
                format_args!("expected identifier at {}", self.rest_preview()),
            ));
        }
        self.chars[start..self.pos].display_copy_on(a)
    }

    /// bnode 标签解析（W3C SPARQL 1.1/1.2 `BLANK_NODE_LABEL`）：
    /// 首字符 `(PN_CHARS_U | [0-9])`，后续 `((PN_CHARS | '.')* PN_CHARS)?`
    /// （放行 `-` 与中间 `.`，末尾 `.` 自动回退保留给语句终结符）；
    /// 维持 `__` 引擎保留命名空间拒绝（`__rena_cw_` 通道护栏，批 Q1b T6）。
    fn parse_bnode_label(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        let start = self.pos;
        match self.peek() {
            Some(c) if is_pn_chars_u(c) || c.is_ascii_digit() => {
                self.pos += c.len_utf8();
            }
            _ => {
                return Err(parse_error_on(
                    a,
                    format_args!("expected blank node label at {}", self.rest_preview()),
                ));
            }
        }
        while let Some(c) = self.peek() {
            if is_pn_chars(c) || c == '.' {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
        while self.pos > start + 1 && self.chars.as_bytes()[self.pos - 1] == b'.' {
            self.pos -= 1;
        }
        let label = self.chars[start..self.pos].display_copy_on(a)?;
        if label.starts_with("__") {
            return Err(parse_error_on(a,format_args!(
                "bnode labels starting with '__' are reserved (engine internal namespace): _:{label}"
            )));
        }
        Ok(label)
    }

    /// IRI：`<iri>` 直写或前缀名展开
    fn parse_iri(&mut self) -> ParseResult<String, A> {
        self.skip_ws();
        if self.peek() == Some('<') {
            self.parse_iriref()
        } else {
            self.parse_prefixed()
        }
    }

    fn parse_iriref(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        self.expect("<")?;
        let start = self.pos;
        let mut expanded: Option<String> = None; // 含 \u/\U 时走展开通道（批 P：esc-05）
        while let Some(c) = self.peek() {
            if c == '>' {
                let iri = match expanded {
                    Some(value) => value,
                    None => self.chars[start..self.pos].display_copy_on(a)?,
                };
                self.pos += 1;
                // BASE 序言存在且为相对 IRI（无 RFC 3986 scheme）→ 基址拼接
                // （v1 简化：RFC3986 严格解析留后续批次，对齐批 C base 简化拼接登记；
                //  批 J T5 基址子项：判定升级为 scheme 识别——mailto:/tel: 等无 `//`
                //  形态不再误拼 base，与 rena-rdf turtle.rs is_absolute_iri 同口径）
                if let Some(base) = &self.base {
                    if !is_absolute_iri(&iri) {
                        return format_on(a, format_args!("{base}{iri}"));
                    }
                }
                return Ok(iri);
            }
            // 批 P（v2-F 残余面）：IRIREF 内 UCHAR 展开（\uXXXX/\UXXXXXXXX）——
            // SPARQL 1.1 文法 IRIREF 即允许 UCHAR（1.1 同标，非 1.2 新增面）；
            // 孤代理对/超 U+10FFFF → Parse（surrogate-esc 族语义锚既有口径）；
            // 其余 \ 序列在 IRIREF 非法（IRIREF 字符集不含反斜杠其他用法）
            if c == '\\' {
                if let Some(buf) = &mut expanded {
                    buf.push_on(a, self.read_uchar_escape()?)?;
                } else {
                    let mut buf = self.chars[start..self.pos].display_copy_on(a)?;
                    buf.push_on(a, self.read_uchar_escape()?)?;
                    expanded = Some(buf);
                }
                continue;
            }
            if let Some(buf) = &mut expanded {
                buf.push_on(a, c)?;
            }
            self.pos += c.len_utf8();
        }
        Err(parse_error_on(a, format_args!("{}", "unterminated <iri>")))
    }

    /// IRIREF 内 UCHAR 读取（`\uXXXX`/`\UXXXXXXXX` → char；非法 → Parse）。
    /// 调用时游标位于 `\`；返回后游标落在转义序列末位之后。
    fn read_uchar_escape(&mut self) -> ParseResult<char, A> {
        let a = self.admission;

        debug_assert_eq!(self.peek(), Some('\\'));
        self.pos += 1;
        let e = match self.peek() {
            Some(e @ ('u' | 'U')) => e,
            Some(other) => {
                return Err(parse_error_on(
                    a,
                    format_args!("illegal escape \\{other} in IRIREF (only \\u/\\U allowed)"),
                ))
            }
            None => {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", "trailing \\ in IRIREF"),
                ))
            }
        };
        self.pos += 1;
        let n = if e == 'u' { 4 } else { 8 };
        let mut hex = String::new();
        for _ in 0..n {
            match self.peek() {
                Some(h) if h.is_ascii_hexdigit() => {
                    hex.push_on(a, h)?;
                    self.pos += 1;
                }
                _ => {
                    return Err(parse_error_on(
                        a,
                        format_args!("{}", "bad \\u escape (non-hex digit)"),
                    ))
                }
            }
        }
        let cp = u32::from_str_radix(&hex, 16)
            .map_err(|_| parse_error_on(a, format_args!("{}", "bad \\u escape")))?;
        char::from_u32(cp).ok_or_else(|| {
            parse_error_on(
                a,
                format_args!("invalid codepoint U+{cp:04X} (lone surrogate or out of range)"),
            )
        })
    }

    /// 前缀名读取 + 展开（token 终止于空白/语法分隔符；`.` 仅在非语句终止时纳入，
    /// 兼容 `:p.v1` 类本地名与 `?s :p :o.` 的语句结尾点；`?` 为终止符——
    /// SPARQL 本地名不含 `?`，`:p?` 的 `?` 是 ZeroOrOne 路径后缀或变量起首；
    /// 反斜杠转义 PN_LOCAL_ESC（`\?`/`\~`/`\.` 等）：`\` 与次字符整体消费，
    /// 不触发终止符判定——syn-pname-05/06 覆盖）
    fn parse_prefixed(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        let start = self.pos;
        while let Some(c) = self.peek() {
            if c == '\\' {
                // 转义字符对：连同次字符消费（次字符即使是 `?`/`.`/空白也不终止 token）。
                // 批 P（v2-F 残余面）：次字符须属 PN_LOCAL_ESC 单字符集——`\u`/`\U`
                // 码点转义在 PNAME 非法（codepoint-esc-02/03-bad 锚；SPARQL 1.2 文法
                // PN_LOCAL_ESC 无字母位）；syn-pname-05/06 的 `\?`/`\~` 不受影响
                self.pos += 1;
                match self.peek() {
                    Some(e) => {
                        if !matches!(
                            e,
                            '_' | '~'
                                | '.'
                                | '-'
                                | '!'
                                | '$'
                                | '&'
                                | '\''
                                | '('
                                | ')'
                                | '*'
                                | '+'
                                | ','
                                | ';'
                                | '='
                                | '/'
                                | '?'
                                | '#'
                                | '@'
                                | '%'
                                | ':'
                        ) {
                            return Err(parse_error_on(
                                a,
                                format_args!(
                                    "illegal escape \\{e} in prefixed name (PN_LOCAL_ESC only)"
                                ),
                            ));
                        }
                        self.pos += e.len_utf8();
                    }
                    None => {
                        return Err(parse_error_on(
                            a,
                            format_args!("{}", text_on(a, "trailing backslash in prefixed name")?,),
                        ))
                    }
                }
                continue;
            }
            if c.is_whitespace() || "{}()\"'<>|^*+,;=!/?".contains(c) {
                break;
            }
            if c == '.' {
                match self.chars[self.pos + 1..].chars().next() {
                    None => break,
                    Some(n) if n.is_whitespace() || n == '}' => break,
                    _ => {}
                }
            }
            self.pos += c.len_utf8();
        }
        if self.pos == start {
            return Err(parse_error_on(
                a,
                format_args!("expected prefixed name at {}", self.rest_preview()),
            ));
        }
        expand(
            a,
            &self.chars[start..self.pos],
            self.prefixes,
            self.strict_pname,
        )
    }

    /// 字符串字面量：引号 + 转义 + 可选 `^^datatype` / `@lang`
    /// 批 P（ADR-P1）：返回第 4 元 = RDF 1.2 base direction——`@en--ltr` 词法经
    /// split_lang_dir 归一拆分（未知方向/大写精确拒——langdir-literal-invalid 锚）；
    /// 另：^^rdf:langString / ^^rdf:dirLangString 显式书写拒收（RDF 1.2 良构性，
    /// 与 rena-rdf line.rs literal_12 同口径——1.2 查询面一致性）
    fn parse_literal(&mut self) -> ParseResult<LiteralParts, A> {
        let a = self.admission;

        self.skip_ws();
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            _ => {
                return Err(parse_error_on(
                    a,
                    format_args!("expected string literal at {}", self.rest_preview()),
                ))
            }
        };
        self.pos += 1;
        let mut lex = String::new();
        loop {
            match self.peek() {
                None => return Err(parse_error_on(a, format_args!("{}", "unterminated string"))),
                Some('\\') => {
                    self.pos += 1;
                    match self.peek() {
                        Some(e @ ('u' | 'U')) => {
                            // 码点转义：\uXXXX / \UXXXXXXXX——孤代理对（D800-DFFF）/
                            // 超 U+10FFFF / 非十六进制 → Parse（W3C NegativeSyntax 覆盖）
                            self.pos += 1;
                            let n = if e == 'u' { 4 } else { 8 };
                            let mut hex = String::new();
                            for _ in 0..n {
                                match self.peek() {
                                    Some(h) if h.is_ascii_hexdigit() => {
                                        hex.push_on(a, h)?;
                                        self.pos += 1;
                                    }
                                    _ => {
                                        return Err(parse_error_on(
                                            a,
                                            format_args!(
                                                "{}",
                                                text_on(a, "bad \\u escape (non-hex digit)")?,
                                            ),
                                        ))
                                    }
                                }
                            }
                            let cp = u32::from_str_radix(&hex, 16).map_err(|_| {
                                parse_error_on(a, format_args!("{}", "bad \\u escape"))
                            })?;
                            match char::from_u32(cp) {
                                Some(c) => lex.push_on(a, c)?,
                                None => {
                                    return Err(parse_error_on(
                                        a,
                                        format_args!(
                                    "invalid codepoint U+{cp:04X} (lone surrogate or out of range)"
                                ),
                                    ))
                                }
                            }
                        }
                        Some(e) => {
                            lex.push_on(
                                a,
                                match e {
                                    'n' => '\n',
                                    't' => '\t',
                                    'r' => '\r',
                                    other => other,
                                },
                            )?;
                            self.pos += e.len_utf8();
                        }
                        None => return Err(parse_error_on(a, format_args!("{}", "bad escape"))),
                    }
                }
                Some(c) if c == quote => {
                    self.pos += 1;
                    break;
                }
                Some(c) => {
                    lex.push_on(a, c)?;
                    self.pos += c.len_utf8();
                }
            }
        }
        if self.starts_with("^^") {
            self.pos += 2;
            let dt = self.parse_iri()?;
            // RDF 1.2 良构性（批 P）：langString/dirLangString 不得显式书写
            if dt == rena_rdf::term::RDF_LANG_STRING || dt == rena_rdf::term::RDF_DIR_LANG_STRING {
                return Err(parse_error_on(
                    a,
                    format_args!(
                        "explicit datatype <{dt}> not allowed in RDF 1.2 (use @lang/--dir form)"
                    ),
                ));
            }
            // #债36：xsd:string 查询侧归一为 simple literal（RDF 1.1 §3.3 plain ≡
            // xsd:string）——与摄入侧同一 canonical，derived 判等直接成立
            Ok((
                lex,
                normalize_datatype(Some(NamedNode::new_on(a, dt)?)),
                None,
                None,
            ))
        } else if self.peek() == Some('@') {
            self.pos += 1;
            // lang 标签主体 + `--dir` 后缀（RDF 1.2 LANG_DIR：`'--' [a-zA-Z]+` 终段）——
            // 子标签循环吃 `-` 单连字符；`--` 起首进 dir 后缀臂
            let mut lang = self.read_ident()?;
            let mut dir = None;
            loop {
                if self.starts_with("--") {
                    if !self.version.allows_dir_lang() {
                        return Err(parse_error_on(
                            a,
                            format_args!(
                                "directional language tags require SPARQL 1.2 / 1.2-basic profile (active: {})",
                                self.version.as_str()
                            ),
                        ));
                    }
                    // dir 后缀：-- 后必须小写字母词（ltr/rtl 校验归 split_lang_dir）
                    self.pos += 2;
                    let d = self.read_ident()?;
                    let tag = format_on(a, format_args!("{lang}--{d}"))?;
                    let (base, parsed) = split_lang_dir_on(a, &tag)?;
                    lang = base;
                    dir = parsed;
                    break;
                } else if self.peek() == Some('-') {
                    self.pos += 1;
                    lang.push_on(a, '-')?;
                    lang.push_str_on(a, &self.read_ident()?)?;
                } else {
                    break;
                }
            }
            Ok((lex, None, Some(lang), dir))
        } else {
            Ok((lex, None, None, None))
        }
    }

    /// 数字字面量：整数 → xsd:integer；含小数点 → xsd:decimal
    fn parse_number(&mut self) -> ParseResult<(String, NamedNode), A> {
        let a = self.admission;

        self.skip_ws();
        let start = self.pos;
        let mut decimal = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.pos += 1;
            } else if c == '.'
                && self.chars[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|n| n.is_ascii_digit())
            {
                decimal = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(parse_error_on(
                a,
                format_args!("expected number at {}", self.rest_preview()),
            ));
        }
        // 指数（SPARQL 1.1 `DOUBLE ::= [0-9]+ EXPONENT | [0-9]+ '.' [0-9]* EXPONENT`，
        // `EXPONENT ::= [eE] [+-]? [0-9]+`；批 J T5 评审 M-2 核查 NumericLiteral
        // 覆盖：`1e3`/`1.5E-2` 形态此前止于数字段、残余 `e3` 落入前缀名展开报
        // cannot expand）。无指数数字（`1e`/`1e+` 非合法 DOUBLE）回退指数前位置。
        let mut double = false;
        if matches!(self.peek(), Some('e') | Some('E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some('+') | Some('-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                self.pos = save;
            } else {
                double = true;
            }
        }
        let dt = if double {
            XSD_DOUBLE
        } else if decimal {
            XSD_DECIMAL
        } else {
            XSD_INTEGER
        };
        Ok((
            self.chars[start..self.pos].display_copy_on(a)?,
            NamedNode::new_on(a, dt)?,
        ))
    }

    fn parse_uint(&mut self) -> ParseResult<usize, A> {
        let a = self.admission;

        self.skip_ws();
        let mut n = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                n.push_on(a, c)?;
                self.pos += 1;
            } else {
                break;
            }
        }
        n.parse()
            .map_err(|_| parse_error_on(a, format_args!("expected uint: {n}")))
    }

    // ---- 表达式（优先级阶梯） ----

    /// 表达式入口：Or > And > 比较 > 加减 > 乘除 > 一元 Not > 原子
    fn parse_expr(&mut self) -> ParseResult<Expr, A> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        let mut l = self.parse_and()?;
        loop {
            self.skip_ws();
            if self.consume("||") {
                let r = self.parse_and()?;
                l = Expr::Or(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    fn parse_and(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        let mut l = self.parse_cmp()?;
        loop {
            self.skip_ws();
            if self.consume("&&") {
                let r = self.parse_cmp()?;
                l = Expr::And(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    /// 比较（非结合，单级）：注意 `<=`/`>=`/`!=` 须先于 `<`/`>` 判定
    fn parse_cmp(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        let l = self.parse_addsub()?;
        self.skip_ws();
        let op = if self.consume("!=") {
            Some("!=")
        } else if self.consume("=") {
            Some("=")
        } else if self.consume("<=") {
            Some("<=")
        } else if self.consume(">=") {
            Some(">=")
        } else if self.consume("<") {
            Some("<")
        } else if self.consume(">") {
            Some(">")
        } else {
            None
        };
        match op {
            Some(op) => {
                let r = self.parse_addsub()?;
                let (l, r) = (Box::new_on(a, l)?, Box::new_on(a, r)?);
                Ok(match op {
                    "!=" => Expr::Ne(l, r),
                    "=" => Expr::Eq(l, r),
                    "<=" => Expr::Le(l, r),
                    ">=" => Expr::Ge(l, r),
                    "<" => Expr::Lt(l, r),
                    _ => Expr::Gt(l, r),
                })
            }
            None => {
                // IN / NOT IN 列表成员判定（脱糖为函数调用，执行器按成员相等求值）
                self.skip_ws();
                if self.consume_kw("IN") {
                    let args = self.parse_in_args(l)?;
                    Ok(Expr::FunctionCall {
                        iri: text_on(a, "IN")?,
                        args,
                    })
                } else if self.consume_kw("NOT") {
                    self.expect_kw("IN")?;
                    let args = self.parse_in_args(l)?;
                    Ok(Expr::FunctionCall {
                        iri: text_on(a, "NOT_IN")?,
                        args,
                    })
                } else {
                    Ok(l)
                }
            }
        }
    }

    /// IN 参数列表：`(' expr (',' expr)* ')'`，首参为左操作数
    fn parse_in_args(&mut self, l: Expr) -> ParseResult<Vec<Expr>, A> {
        let a = self.admission;

        self.expect("(")?;
        let mut args = collect_on(a, [l])?;
        loop {
            self.skip_ws();
            if self.peek() == Some(')') {
                self.pos += 1;
                break;
            }
            args.push_on(a, self.parse_expr()?)?;
            self.skip_ws();
            if self.peek() == Some(',') {
                self.pos += 1;
            }
        }
        Ok(args)
    }

    fn parse_addsub(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        let mut l = self.parse_muldiv()?;
        loop {
            self.skip_ws();
            if self.consume("+") {
                let r = self.parse_muldiv()?;
                l = Expr::Add(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else if self.consume("-") {
                let r = self.parse_muldiv()?;
                l = Expr::Sub(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    fn parse_muldiv(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        let mut l = self.parse_unary()?;
        loop {
            self.skip_ws();
            if self.consume("*") {
                let r = self.parse_unary()?;
                l = Expr::Mul(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else if self.consume("/") {
                let r = self.parse_unary()?;
                l = Expr::Div(Box::new_on(a, l)?, Box::new_on(a, r)?);
            } else {
                break;
            }
        }
        Ok(l)
    }

    /// 一元：逻辑非 / 负号 / 正号前缀。
    /// 递归加深点④（深审 C-1）：`!`/`-`/`+` 前缀链直接递归本函数（`!`×N 输入
    /// 每级一个栈帧），对称 inc/dec。
    fn parse_unary(&mut self) -> ParseResult<Expr, A> {
        self.depth_enter()?;
        let r = self.parse_unary_body();
        self.depth_leave();
        r
    }

    fn parse_unary_body(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        self.skip_ws();
        if self.peek() == Some('!') && !self.starts_with("!=") {
            self.pos += 1;
            return Ok(Expr::Not(Box::new_on(a, self.parse_unary()?)?));
        }
        // 一元负号：`-(expr)` / `-?v` → 0 - expr 脱糖（SPARQL 1.1 运算符映射）
        if self.peek() == Some('-') && !self.starts_with("->") {
            self.pos += 1;
            let e = self.parse_unary()?;
            return Ok(Expr::Sub(
                Box::new_on(a, int_expr(a, 0)?)?,
                Box::new_on(a, e)?,
            ));
        }
        // 一元正号：直接透传
        if self.peek() == Some('+') {
            self.pos += 1;
            return self.parse_unary();
        }
        self.parse_primary()
    }

    /// 原子：括号 / 变量 / 字面量 / 数字 / IRI / EXISTS / NOT EXISTS / true|false / 函数调用。
    /// HAVING 上下文（allow_agg 置位）额外允许聚合调用——脱糖为 fresh 变量 +
    /// 隐式聚合（并入 Group 节点，having_aggs 收集）。
    ///
    /// 递归加深点⑤（深审 C-1）：`(...)` 括号表达式与函数调用参数列表都经
    /// parse_expr 优先级阶梯回到本函数（EXISTS/NOT EXISTS 走组模式加深点①），
    /// 对称 inc/dec。
    fn parse_primary(&mut self) -> ParseResult<Expr, A> {
        self.depth_enter()?;
        let r = self.parse_primary_body();
        self.depth_leave();
        r
    }

    fn parse_primary_body(&mut self) -> ParseResult<Expr, A> {
        let a = self.admission;

        self.skip_ws();
        if self.allow_agg && self.at_agg() {
            let agg = self.parse_agg()?;
            let v = format_on(a, format_args!("__t9having_{}", self.gensym))?;
            self.gensym += 1;
            self.having_aggs.push_on(a, (v.clone_on(a)?, agg))?;
            return Ok(Expr::Variable(v));
        }
        match self.peek() {
            // 批 Q1（ADR-Q2）：表达式位 `<<( expr, expr, expr )>>` = TRIPLE() 构造语法糖
            //（expr-01 BIND 形态锚；SPARQL 1.2 文法 TripleTermExpression）
            Some('<') if self.chars[self.pos..].starts_with("<<(") => {
                if !self.version.allows_triple_terms() {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "triple term expression requires SPARQL 1.2 profile (active: {})",
                            self.version.as_str()
                        ),
                    ));
                }
                self.pos += 3;
                // 成员间空格分隔（`<<( s p o )>>` 数据面同形；TRIPLE() 函数才用逗号）。
                // 谓语位窄解析：仅 IRI/变量（quoted-path-bind-tripleterm 负例锚——
                // 属性路径/复杂表达式入 p 位非法；s/o 位任意表达式）
                // s 位窄解析（tripleterm-subject-03/06 负例锚）：iri/bnode/var——
                // 字面量/tripleTerm/reified/复杂表达式拒（文法 [33] ttSubject）
                self.skip_ws();
                let s = if matches!(self.peek(), Some('?') | Some('$')) {
                    Expr::Variable(self.parse_var()?)
                } else if self.peek() == Some('<') && !self.chars[self.pos + 1..].starts_with('<') {
                    Expr::Term(Term::NamedNode(NamedNode::new_on(a, self.parse_iriref()?)?))
                } else if self.peek().is_some_and(|c| c.is_alphabetic() || c == ':') {
                    let iri = self.parse_prefixed()?;
                    Expr::Term(Term::NamedNode(NamedNode::new_on(a, iri)?))
                } else {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "{}",
                            text_on(a, "triple term subject must be IRI, bnode or variable")?,
                        ),
                    ));
                };
                self.skip_ws();
                let p = if matches!(self.peek(), Some('?') | Some('$')) {
                    Expr::Variable(self.parse_var()?)
                } else if self.peek() == Some('<') && !self.chars[self.pos + 1..].starts_with('<') {
                    Expr::Term(Term::NamedNode(NamedNode::new_on(a, self.parse_iriref()?)?))
                } else if self.peek().is_some_and(|c| c.is_alphabetic() || c == ':') {
                    let iri = self.parse_prefixed()?;
                    Expr::Term(Term::NamedNode(NamedNode::new_on(a, iri)?))
                } else {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "{}",
                            text_on(a, "triple term predicate must be IRI or variable")?,
                        ),
                    ));
                };
                let o = self.parse_expr()?;
                self.skip_ws();
                self.expect(")>>")?;
                Ok(Expr::FunctionCall {
                    iri: "TRIPLE".display_copy_on(a)?,
                    args: collect_on(a, [s, p, o])?,
                })
            }
            Some('(') => {
                self.pos += 1;
                let e = self.parse_expr()?;
                self.expect(")")?;
                Ok(e)
            }
            Some('?') | Some('$') => Ok(Expr::Variable(self.parse_var()?)),
            Some('"') | Some('\'') => {
                let (lex, dt, lang, dir) = self.parse_literal()?;
                Ok(Expr::Term(Term::Literal(Literal {
                    lexical: lex,
                    datatype: dt,
                    lang,
                    dir,
                })))
            }
            Some(c) if c.is_ascii_digit() => {
                let (lex, dt) = self.parse_number()?;
                Ok(Expr::Term(Term::Literal(Literal {
                    lexical: lex,
                    datatype: Some(dt),
                    lang: None,

                    dir: None,
                })))
            }
            Some('<') => Ok(Expr::Term(Term::NamedNode(NamedNode::new_on(
                a,
                self.parse_iriref()?,
            )?))),
            Some(c) if c.is_alphabetic() || c == '_' || c == ':' => {
                if self.consume_kw("EXISTS") {
                    let g = self.parse_group_pattern()?;
                    return Ok(Expr::Exists(Box::new_on(a, g)?));
                }
                if self.consume_kw("NOT") {
                    self.expect_kw("EXISTS")?;
                    let g = self.parse_group_pattern()?;
                    return Ok(Expr::NotExists(Box::new_on(a, g)?));
                }
                if self.consume_kw("TRUE") {
                    return bool_term(a, true);
                }
                if self.consume_kw("FALSE") {
                    return bool_term(a, false);
                }
                // 函数调用（裸标识符或前缀名 + `(`，如 `STR(?x)` / `xsd:boolean(?v)` /
                // `:function(?x)`）或前缀名常量
                let tok = self.read_pn_token()?;
                self.skip_ws();
                if self.peek() == Some('(') {
                    self.pos += 1;
                    let mut args = Vec::new();
                    loop {
                        self.skip_ws();
                        if self.peek() == Some(')') {
                            self.pos += 1;
                            break;
                        }
                        if self.peek().is_none() {
                            return Err(parse_error_on(
                                a,
                                format_args!("{}", "unterminated function call"),
                            ));
                        }
                        args.push_on(a, self.parse_expr()?)?;
                        self.skip_ws();
                        if self.peek() == Some(',') {
                            self.pos += 1;
                        }
                    }
                    // 裸名函数暂存大写原名（T5 执行器映射标准 XPath/SPARQL 函数 IRI）；
                    // 前缀名函数展开为完整 IRI（如 xsd:boolean → XML Schema IRI）
                    let iri = if tok.contains(':') {
                        expand(a, &tok, self.prefixes, self.strict_pname)?
                    } else {
                        let up = unicode_upper_on(a, &tok)?;
                        if !self.version.allows_triple_terms()
                            && matches!(
                                up.as_str(),
                                "TRIPLE" | "ISTRIPLE" | "SUBJECT" | "PREDICATE" | "OBJECT"
                            )
                        {
                            return Err(parse_error_on(
                                a,
                                format_args!(
                                    "triple term function {up}() requires SPARQL 1.2 profile (active: {})",
                                    self.version.as_str()
                                ),
                            ));
                        }
                        if !self.version.allows_dir_lang()
                            && matches!(
                                up.as_str(),
                                "LANGDIR" | "HASLANG" | "HASLANGDIR" | "STRLANGDIR"
                            )
                        {
                            return Err(parse_error_on(
                                a,
                                format_args!(
                                    "dir-lang function {up}() requires SPARQL 1.2 / 1.2-basic profile (active: {})",
                                    self.version.as_str()
                                ),
                            ));
                        }
                        up
                    };
                    Ok(Expr::FunctionCall { iri, args })
                } else {
                    Ok(Expr::Term(Term::NamedNode(NamedNode::new_on(
                        a,
                        expand(a, &tok, self.prefixes, self.strict_pname)?,
                    )?)))
                }
            }
            _ => Err(parse_error_on(
                a,
                format_args!("expected expression at {}", self.rest_preview()),
            )),
        }
    }

    /// 表达式上下文的前缀名/函数名 token（`.` 恒为终止符：表达式中无裸小数点名字；
    /// `?` 为终止符：表达式中 `?` 是变量起首，函数名/前缀名本身不含 `?`；
    /// 变量名由 parse_var→read_ident 读取，不经此函数）
    fn read_pn_token(&mut self) -> ParseResult<String, A> {
        let a = self.admission;

        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_whitespace() || "{}()\"'<>|^*+,;=!/?".contains(c) || c == '.' {
                break;
            }
            self.pos += c.len_utf8();
        }
        if self.pos == start {
            return Err(parse_error_on(
                a,
                format_args!("expected name at {}", self.rest_preview()),
            ));
        }
        self.chars[start..self.pos].display_copy_on(a)
    }

    // ---- 聚合 ----

    fn at_agg(&self) -> bool {
        AGG_KEYWORDS.iter().any(|kw| self.at_kw(kw))
    }

    /// 聚合：COUNT/SUM/MIN/MAX/AVG/SAMPLE/GROUP_CONCAT，可选 DISTINCT、
    /// COUNT(*)、GROUP_CONCAT 的 `; SEPARATOR="..."`
    fn parse_agg(&mut self) -> ParseResult<AggExpr, A> {
        let a = self.admission;

        let kind = if self.consume_kw("COUNT") {
            "COUNT"
        } else if self.consume_kw("SUM") {
            "SUM"
        } else if self.consume_kw("MIN") {
            "MIN"
        } else if self.consume_kw("MAX") {
            "MAX"
        } else if self.consume_kw("AVG") {
            "AVG"
        } else if self.consume_kw("SAMPLE") {
            "SAMPLE"
        } else if self.consume_kw("GROUP_CONCAT") {
            "GROUP_CONCAT"
        } else {
            return Err(parse_error_on(
                a,
                format_args!("expected aggregate at {}", self.rest_preview()),
            ));
        };
        self.expect("(")?;
        let distinct = self.consume_kw("DISTINCT");
        self.skip_ws();
        if kind == "COUNT" && self.peek() == Some('*') {
            self.pos += 1;
            self.expect(")")?;
            return Ok(AggExpr::Count {
                distinct,
                expr: None,
            });
        }
        let e = self.parse_expr()?;
        let mut separator = None;
        if kind == "GROUP_CONCAT" {
            self.skip_ws();
            if self.peek() == Some(';') {
                self.pos += 1;
                self.expect_kw("SEPARATOR")?;
                self.expect("=")?;
                let (sep, _, _, _) = self.parse_literal()?;
                separator = Some(sep);
            }
        }
        self.expect(")")?;
        let expr = Box::new_on(a, e)?;
        Ok(match kind {
            "COUNT" => AggExpr::Count {
                distinct,
                expr: Some(expr),
            },
            "SUM" => AggExpr::Sum { distinct, expr },
            "MIN" => AggExpr::Min { distinct, expr },
            "MAX" => AggExpr::Max { distinct, expr },
            "AVG" => AggExpr::Avg { distinct, expr },
            "SAMPLE" => AggExpr::Sample { distinct, expr },
            "GROUP_CONCAT" => AggExpr::GroupConcat {
                distinct,
                expr,
                separator,
            },
            _ => unreachable!("kind 已在上文穷尽"),
        })
    }

    // ---- Update 文法（批 E T1；复用本 impl 词法原语） ----

    /// Update 请求：[29] Update ::= Prologue ( Update1 ( ';' Update )? )?——
    /// 操作序列整体可选：仅序言（或全空）的请求为合法 no-op
    /// （W3C syntax-update-38/39/40 正语法背书，批 E T5 修复「empty update request」误拒）；
    /// 操作间 `;` 必需（I1），仅末尾可省/可带单个 `;`；
    /// 连续 `;;` 或操作间缺 `;` → Parse 错误（W3C syntax-update-bad-07/08/09 负语法背书）
    fn parse_update_request(&mut self) -> ParseResult<Update, A> {
        let a = self.admission;

        let mut operations = Vec::new();
        loop {
            self.skip_ws();
            if self.peek().is_none() {
                break;
            }
            operations.push_on(a, self.parse_update_operation()?)?;
            self.update_op_seq += 1;
            self.skip_ws();
            match self.peek() {
                None => break, // 末尾无 `;`（可省）
                Some(';') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(';') {
                        return Err(parse_error_on(
                            a,
                            format_args!("{}", text_on(a, "empty operation (consecutive ';')")?,),
                        ));
                    }
                    if self.peek().is_none() {
                        break; // 单个尾部 `;` 合法
                    }
                }
                Some(_) => {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "expected ';' between update operations at {}",
                            self.rest_preview()
                        ),
                    ));
                }
            }
        }
        // 空操作序列合法（文法 [29] 操作部分可选）：仅序言/全空请求 = no-op，
        // execute_update 零次循环天然满足（syntax-update-38/39/40）
        Ok(Update { operations })
    }

    /// 单操作分派：INSERT DATA / INSERT..WHERE / DELETE DATA / DELETE WHERE /
    /// DELETE..[INSERT..]..WHERE / WITH / LOAD / CLEAR / DROP / CREATE / COPY / MOVE / ADD
    fn parse_update_operation(&mut self) -> ParseResult<UpdateOperation, A> {
        let a = self.admission;

        self.skip_ws();
        if self.consume_kw("INSERT") {
            self.skip_ws();
            if self.consume_kw("DATA") {
                let quads = self.parse_quad_data_block(true)?;
                return Ok(UpdateOperation::InsertData { quads });
            }
            let insert = self.parse_quad_template_block(TemplateSide::Insert)?;
            return self.finish_modify(None, collect_on(a, [])?, insert);
        }
        if self.consume_kw("DELETE") {
            self.skip_ws();
            if self.consume_kw("DATA") {
                let quads = self.parse_quad_data_block(false)?;
                return Ok(UpdateOperation::DeleteData { quads });
            }
            if self.consume_kw("WHERE") {
                let quads = self.parse_quad_template_block(TemplateSide::DeleteWhere)?;
                return Ok(UpdateOperation::DeleteWhere { quads });
            }
            let delete = self.parse_quad_template_block(TemplateSide::Delete)?;
            self.skip_ws();
            let insert = if self.consume_kw("INSERT") {
                self.parse_quad_template_block(TemplateSide::Insert)?
            } else {
                collect_on(a, [])?
            };
            return self.finish_modify(None, delete, insert);
        }
        if self.consume_kw("WITH") {
            let with = self.parse_iri()?;
            // WITH g (DELETE {..} [INSERT {..}] | INSERT {..}) WHERE {..}——至少一个模板块
            let mut delete = collect_on(a, [])?;
            let mut insert = collect_on(a, [])?;
            self.skip_ws();
            if self.consume_kw("DELETE") {
                delete = self.parse_quad_template_block(TemplateSide::Delete)?;
                self.skip_ws();
                if self.consume_kw("INSERT") {
                    insert = self.parse_quad_template_block(TemplateSide::Insert)?;
                }
            } else {
                self.expect_kw("INSERT")?;
                insert = self.parse_quad_template_block(TemplateSide::Insert)?;
            }
            // 文法 [32] Modify 允许 WITH 与 UsingClause* 共存（I2，syntax-update-32 正语法背书）
            return self.finish_modify(Some(with), delete, insert);
        }
        if self.consume_kw("LOAD") {
            let silent = self.consume_kw("SILENT");
            let source = self.parse_iri()?;
            let mut dest = None;
            self.skip_ws();
            if self.consume_kw("INTO") {
                self.consume_kw("GRAPH");
                dest = Some(self.parse_iri()?);
            }
            return Ok(UpdateOperation::Load {
                silent,
                source,
                dest,
            });
        }
        if self.consume_kw("CLEAR") {
            let silent = self.consume_kw("SILENT");
            let target = self.parse_graph_target()?;
            return Ok(UpdateOperation::Clear { silent, target });
        }
        if self.consume_kw("DROP") {
            let silent = self.consume_kw("SILENT");
            let target = self.parse_graph_target()?;
            return Ok(UpdateOperation::Drop { silent, target });
        }
        if self.consume_kw("CREATE") {
            let silent = self.consume_kw("SILENT");
            self.expect_kw("GRAPH")?;
            let graph = self.parse_iri()?;
            return Ok(UpdateOperation::Create { silent, graph });
        }
        if self.consume_kw("COPY") {
            let silent = self.consume_kw("SILENT");
            let source = self.parse_graph_ref_lit()?;
            self.expect_kw("TO")?;
            let dest = self.parse_graph_ref_lit()?;
            return Ok(UpdateOperation::Copy {
                silent,
                source,
                dest,
            });
        }
        if self.consume_kw("MOVE") {
            let silent = self.consume_kw("SILENT");
            let source = self.parse_graph_ref_lit()?;
            self.expect_kw("TO")?;
            let dest = self.parse_graph_ref_lit()?;
            return Ok(UpdateOperation::Move {
                silent,
                source,
                dest,
            });
        }
        if self.consume_kw("ADD") {
            let silent = self.consume_kw("SILENT");
            let source = self.parse_graph_ref_lit()?;
            self.expect_kw("TO")?;
            let dest = self.parse_graph_ref_lit()?;
            return Ok(UpdateOperation::Add {
                silent,
                source,
                dest,
            });
        }
        Err(parse_error_on(
            a,
            format_args!("expected update operation at {}", self.rest_preview()),
        ))
    }

    /// Modify 尾部公共段：USING 子句 + WHERE 组模式 + 组装 UpdateOperation::Modify。
    /// 三个 Modify 臂（INSERT 起/DELETE 起/WITH 起）共享，行为零变化
    /// （批 E T1 质量评审 Minor1 抽提）。
    fn finish_modify(
        &mut self,
        with: Option<String>,
        delete: Vec<QuadPat>,
        insert: Vec<QuadPat>,
    ) -> ParseResult<UpdateOperation, A> {
        let (using, using_named) = self.parse_using_clauses()?;
        self.expect_kw("WHERE")?;
        let where_pattern = self.parse_group_pattern()?;
        Ok(UpdateOperation::Modify {
            with,
            delete,
            insert,
            using,
            using_named,
            where_pattern,
        })
    }

    /// GraphRefAll：GRAPH <iri> | DEFAULT | NAMED | ALL（CLEAR/DROP 图目标）
    fn parse_graph_target(&mut self) -> ParseResult<GraphTarget, A> {
        let a = self.admission;

        self.skip_ws();
        if self.consume_kw("DEFAULT") {
            return Ok(GraphTarget::Default);
        }
        if self.consume_kw("NAMED") {
            return Ok(GraphTarget::Named);
        }
        if self.consume_kw("ALL") {
            return Ok(GraphTarget::All);
        }
        if self.consume_kw("GRAPH") {
            return Ok(GraphTarget::Graph(self.parse_iri()?));
        }
        Err(parse_error_on(
            a,
            format_args!(
                "expected GRAPH/DEFAULT/NAMED/ALL at {}",
                self.rest_preview()
            ),
        ))
    }

    /// GraphOrDefault：DEFAULT | GRAPH? iri（COPY/MOVE/ADD 图源与目标）
    fn parse_graph_ref_lit(&mut self) -> ParseResult<GraphRefLit, A> {
        self.skip_ws();
        if self.consume_kw("DEFAULT") {
            return Ok(GraphRefLit::Default);
        }
        self.consume_kw("GRAPH");
        Ok(GraphRefLit::Graph(self.parse_iri()?))
    }

    /// USING 子句序列：(USING <iri> | USING NAMED <iri>)*（可零个）
    fn parse_using_clauses(&mut self) -> ParseResult<(Vec<String>, Vec<String>), A> {
        let a = self.admission;

        let mut using = Vec::new();
        let mut using_named = Vec::new();
        loop {
            self.skip_ws();
            if !self.consume_kw("USING") {
                break;
            }
            self.skip_ws();
            if self.consume_kw("NAMED") {
                using_named.push_on(a, self.parse_iri()?)?;
            } else {
                using.push_on(a, self.parse_iri()?)?;
            }
        }
        Ok((using, using_named))
    }

    /// quad 模板块（INSERT/DELETE/DELETE WHERE 的 QuadPattern）：允许变量与 GRAPH ?v。
    /// 谓语为真属性路径 → Parse 拒绝（M5：QuadPattern 的 Verb 仅 VarOrIri；
    /// 变量谓语占位 Path(Iri("?v")) 合法，批 D 词法先例）；
    /// DELETE 侧（Delete/DeleteWhere）bnode（含匿名 `[]` 形态）→ Parse 拒绝（C2）。
    fn parse_quad_template_block(&mut self, side: TemplateSide) -> ParseResult<Vec<QuadPat>, A> {
        let a = self.admission;

        let quads = self.parse_quads_block(false)?;
        for q in &quads {
            if let PredicatePat::Path(pe) = &q.triple.p {
                let is_var_placeholder = matches!(pe, PathExpr::Iri(s) if s.starts_with('?'));
                if !is_var_placeholder {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "{}",
                            text_on(a, "property path predicate in update template")?,
                        ),
                    ));
                }
            }
        }
        if matches!(side, TemplateSide::Delete | TemplateSide::DeleteWhere) {
            if let Some(b) = block_bnode_labels(a, &quads)?.first() {
                return Err(parse_error_on(
                    a,
                    format_args!(
                        "bnode _:{b} in DELETE-side template (SPARQL 1.1 语法错误, bad-10/11)"
                    ),
                ));
            }
        }
        Ok(quads)
    }

    /// quad 数据块（INSERT DATA/DELETE DATA 的 QuadData）：解析后校验全 ground——
    /// 无变量、无 GRAPH ?v、谓语为 IRI（SPARQL 1.1 [41]/[42] QuadData 禁变量）。
    /// is_insert=false（DELETE DATA）：bnode 一律 Parse 拒绝（C2，bad-12 负语法背书）；
    /// is_insert=true（INSERT DATA）：bnode 标签入全请求级台账——单操作内同标签共享
    /// 同一 bnode（insert-data-same-bnode 语义保留），跨操作复用 → Parse 拒绝
    /// （syntax-update-54 负语法背书）。
    fn parse_quad_data_block(&mut self, is_insert: bool) -> ParseResult<Vec<QuadPat>, A> {
        let a = self.admission;

        // 批 Q1b（ADR-Q1b-2）：DATA 块解析期置 in_data_term——tt 成员走数据产式
        //（`[]`/嵌套 tt 主语拒），恢复式置位
        let saved = self.in_data_term;
        self.in_data_term = true;
        let quads = self.parse_quads_block(true);
        self.in_data_term = saved;
        let quads = quads?;
        for q in &quads {
            if matches!(&q.g, Some(TermPat::Var(_))) {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", text_on(a, "variable graph name in DATA block")?,),
                ));
            }
            if matches!(&q.triple.s, TermPat::Var(_)) || matches!(&q.triple.o, TermPat::Var(_)) {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", "variable in DATA block"),
                ));
            }
            if !matches!(q.triple.p, PredicatePat::Iri(_)) {
                return Err(parse_error_on(
                    a,
                    format_args!("{}", "non-IRI predicate in DATA block"),
                ));
            }
        }
        let labels = block_bnode_labels(a, &quads)?;
        if !is_insert {
            if let Some(b) = labels.first() {
                return Err(parse_error_on(
                    a,
                    format_args!("bnode _:{b} in DELETE DATA (SPARQL 1.1 语法错误, bad-12)"),
                ));
            }
        } else if let Some(ctx) = &mut self.update_bnode_ctx {
            let op = self.update_op_seq;
            for b in labels {
                match ctx.lookup_on(a, b)? {
                    Some(&first) if first != op => {
                        return Err(parse_error_on(
                            a,
                            format_args!(
                            "bnode label _:{b} reused across update operations (syntax-update-54)"
                        ),
                        ));
                    }
                    _ => {
                        ctx.insert_on(a, b.display_copy_on(a)?, op)?;
                    }
                }
            }
        }
        Ok(quads)
    }

    /// quads 块：`{ (三元组块 | GRAPH <g|?v> { 三元组块 })* }`。
    /// in_data=true 时 GRAPH 图名限 IRI（QuadData）；false 时允许 GRAPH ?v（QuadPattern）。
    /// 模板/数据块内匿名 bnode 与集合为真实 bnode（anon_as_var=false）：
    /// INSERT 模板 bnode 行级 fresh（ADR-E3）；INSERT DATA bnode 执行期按操作级标签映射
    /// fresh 化（同操作内同标签共享，insert-data-same-bnode）；DELETE 侧 bnode 由
    /// parse_quad_template_block/parse_quad_data_block Parse 拒绝（C2）。
    fn parse_quads_block(&mut self, in_data: bool) -> ParseResult<Vec<QuadPat>, A> {
        let a = self.admission;

        self.expect("{")?;
        let mut out = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => {
                    return Err(parse_error_on(
                        a,
                        format_args!("{}", "unterminated quads block"),
                    ))
                }
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            if self.consume_kw("GRAPH") {
                self.skip_ws();
                let g = if matches!(self.peek(), Some('?') | Some('$')) {
                    if in_data {
                        return Err(parse_error_on(
                            a,
                            format_args!("{}", "variable graph in DATA block"),
                        ));
                    }
                    TermPat::Var(self.parse_var()?)
                } else {
                    TermPat::Iri(self.parse_iri()?)
                };
                self.expect("{")?;
                self.anon_as_var = false;
                let pats = self.parse_triples_block()?;
                self.anon_as_var = true;
                self.expect("}")?;
                for triple in pats {
                    out.push_on(
                        a,
                        QuadPat {
                            g: Some(g.clone_on(a)?),
                            triple,
                        },
                    )?;
                }
            } else {
                self.anon_as_var = false;
                let pats = self.parse_triples_block()?;
                self.anon_as_var = true;
                if pats.is_empty() {
                    // 防死循环：块内遇到非三元组、非 GRAPH 的组级关键字（如 FILTER）
                    // 时 parse_triples_block 立即返回空——Quads 文法不允许此类元素，
                    // 显式 Parse 拒绝（不变量 8：错误返回非 panic/挂起）
                    return Err(parse_error_on(
                        a,
                        format_args!("expected triples in quads block at {}", self.rest_preview()),
                    ));
                }
                for triple in pats {
                    out.push_on(a, QuadPat { g: None, triple })?;
                }
            }
            self.skip_ws();
            if self.peek() == Some('.') {
                self.pos += 1;
            }
        }
        Ok(out)
    }
}

/// 布尔字面量项
fn bool_term<A: ParseAdmission>(a: &A, v: bool) -> ParseResult<Expr, A> {
    Ok({
        Expr::Term(Term::Literal(Literal {
            lexical: v.display_copy_on(a)?,
            datatype: Some(NamedNode::new_on(a, XSD_BOOLEAN)?),
            lang: None,

            dir: None,
        }))
    })
}

/// 整数字面量表达式项（一元负号脱糖 `0 - expr` 的左操作数）
fn int_expr<A: ParseAdmission>(a: &A, n: i64) -> ParseResult<Expr, A> {
    Ok({
        Expr::Term(Term::Literal(Literal {
            lexical: n.display_copy_on(a)?,
            datatype: Some(NamedNode::new_on(a, XSD_INTEGER)?),
            lang: None,

            dir: None,
        }))
    })
}

/// 组循环辅助：取走已累积部分并折叠（OPTIONAL/MINUS/BIND 的左操作数）
fn take_parts<A: ParseAdmission>(
    a: &A,
    parts: &mut Vec<GroupGraphPattern>,
) -> ParseResult<GroupGraphPattern, A> {
    collapse_parts(a, std::mem::take(parts))
}

/// 部分列表折叠：空 → 空 BGP；单元素 → 自身；多元素 → Sequence
fn collapse_parts<A: ParseAdmission>(
    a: &A,
    mut parts: Vec<GroupGraphPattern>,
) -> ParseResult<GroupGraphPattern, A> {
    Ok({
        match parts.len() {
            0 => GroupGraphPattern::Bgp(collect_on(a, [])?),
            1 => parts.pop().expect("len == 1"),
            _ => GroupGraphPattern::Sequence(parts),
        }
    })
}

/// 收集行首序言（PREFIX 声明 + BASE 声明），返回前缀表、可选基址与剩余文本。
/// SPARQL 关键字大小写不敏感（PREFIX/prefix/BASE/base 等变体均识别，词边界防
/// "PREFIXFOO:x" 类前缀名误判）；PREFIX 声明缺空白分隔（如 `PREFIX ex:<iri>`）→
/// Parse 错误（不静默丢弃导致后续前缀名静默按字面保留）。
///
/// 同行体尾（#债37，P1-I T3 补丁轮）：声明 IRI 闭合 `>` 之后的同行剩余内容视为
/// 查询体起始（或多声明同行连写的下一声明）——典型客户端实际线格式即
/// `{PREFIX} SELECT ...` 同行形态（lib.rs L1275 等）。每行循环消费声明直至
/// 非声明开头，剩余保序入 rest_lines；逐行 anywhere 收集的宽松存量行为不变
/// （序言行夹在中间仍生效）。
#[allow(clippy::type_complexity)]
fn collect_prologue_with_version<A: ParseAdmission>(
    a: &A,
    input: &str,
    protocol: SparqlVersionProfile,
) -> ParseResult<
    (
        HashMap<String, String>,
        Option<String>,
        SparqlVersionProfile,
        String,
    ),
    A,
> {
    let mut prefixes = HashMap::new();
    let mut base = None;
    let mut declared: Option<SparqlVersionProfile> = None;
    let mut rest_lines = Vec::new();
    for line in input.lines() {
        let mut t = line.trim_start();
        // 循环消费同行连续声明（`PREFIX a: <x> PREFIX b: <y> SELECT ...` 亦合法；
        // 批 P：VERSION 声明同法逐行消费——`VERSION "1.2" PREFIX : <x>` 同行形态亦收）
        while !t.is_empty() {
            // 大小写不敏感识别 PREFIX（eq_ignore_ascii_case 只折叠 ASCII；
            // get(..6) 防多字节字符行（如中文注释行）在字节 6 处非字符边界切片 panic）
            // + 词边界（后继须为空白，防 "PREFIXFOO:x" 类前缀名误判）
            let is_prefix_decl = t.get(..6).is_some_and(|h| h.eq_ignore_ascii_case("PREFIX"))
                && t[6..].chars().next().is_some_and(|c| c.is_whitespace());
            let is_base_decl = t.get(..4).is_some_and(|h| h.eq_ignore_ascii_case("BASE"))
                && t[4..].chars().next().is_some_and(|c| c.is_whitespace());
            // 批 P（v2-F）：SPARQL 1.2 VERSION 声明（大小写不敏感 + 词边界）——
            // 值仅收短串两式（长串/数字拒：version-bad-01~03 锚）；任意位/可多次
            //（version-02/06 锚）；经 parse_version_label 校验并与协议版本协同约束
            let is_version_decl = t
                .get(..7)
                .is_some_and(|h| h.eq_ignore_ascii_case("VERSION"))
                && t[7..].chars().next().is_some_and(|c| c.is_whitespace());
            if is_prefix_decl {
                let decl = t[6..].trim_start();
                let Some((pfx, iri_part)) = decl.split_once(char::is_whitespace) else {
                    return Err(parse_error_on(
                        a,
                        format_args!(
                            "malformed PREFIX declaration (missing whitespace separator): {t}"
                        ),
                    ));
                };
                // PREFIX 标签词法校验（PN_PREFIX：至多一个尾冒号、标签内无冒号、
                // 不以数字起首——W3C NegativeSyntax syn-bad-pname 套件覆盖）
                let label = pfx.strip_suffix(':').unwrap_or(pfx);
                if label.contains(':')
                    || pfx.strip_suffix(':').is_none()
                    || label.chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    return Err(parse_error_on(
                        a,
                        format_args!("malformed PREFIX label: {t}"),
                    ));
                }
                let Some((iri, tail)) = take_bracketed_iri(iri_part.trim_start()) else {
                    return Err(parse_error_on(
                        a,
                        format_args!("malformed PREFIX declaration (expected <iri>): {t}"),
                    ));
                };
                prefixes.insert_on(a, label.display_copy_on(a)?, iri.display_copy_on(a)?)?;
                t = tail.trim_start();
            } else if is_version_decl {
                let decl = t[7..].trim_start();
                let Some((val, tail)) = take_short_quoted(a, decl) else {
                    return Err(parse_error_on(
                        a,
                        format_args!("malformed VERSION declaration (expected short string): {t}"),
                    ));
                };
                let v = match parse_version_label(val) {
                    Ok(v) => v,
                    Err(err) => return Err(parse_error_on(a, format_args!("{err}"))),
                };
                declared = Some(v);
                t = tail.trim_start();
            } else if is_base_decl {
                // BASE <iri>：单 IRI 校验（缺尖括号/空 IRI/未闭合 → Parse），
                // 闭合 > 之后的同行剩余按查询体起始处理（与 PREFIX 同款 #债37 口径）
                let Some((iri, tail)) = take_bracketed_iri(t[4..].trim_start()) else {
                    return Err(parse_error_on(
                        a,
                        format_args!("malformed BASE declaration (expected single <iri>): {t}"),
                    ));
                };
                base = Some(iri.display_copy_on(a)?);
                t = tail.trim_start();
            } else {
                // 非声明开头：本行剩余为查询体（保序入 rest_lines）
                rest_lines.push_on(a, t)?;
                break;
            }
        }
    }
    let effective = match declared {
        Some(v) => {
            if !protocol.supports(v) {
                return Err(parse_error_on(
                    a,
                    format_args!(
                        "SPARQL VERSION \"{}\" conflicts with protocol profile \"{}\"",
                        v.as_str(),
                        protocol.as_str()
                    ),
                ));
            }
            v
        }
        None => protocol,
    };
    Ok((prefixes, base, effective, join_on(a, &rest_lines, "\n")?))
}

/// 取短串字面量段（VERSION 声明值用）：`"..."` 或 `'...'`（转义感知）；长串
/// 三引号形态/未闭合/非引号起首 → None（version-bad-01/02/03 锚）。
fn take_short_quoted<'i, A: ParseAdmission>(_a: &A, input: &'i str) -> Option<(&'i str, &'i str)> {
    let q = input.chars().next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    if input[1..].starts_with(q) && input[2..].starts_with(q) {
        return None;
    }
    let mut i = q.len_utf8();
    loop {
        let c = input[i..].chars().next()?;
        if c == '\\' {
            let e = input[i + 1..].chars().next()?;
            i += 1 + e.len_utf8();
            continue;
        }
        if c == q {
            return Some((&input[q.len_utf8()..i], &input[i + q.len_utf8()..]));
        }
        i += c.len_utf8();
    }
}

/// 取 `<...>` 闭合 IRI 段：返回（IRI 内容, 闭合 `>` 之后的同行剩余）。
/// 未以 `<` 起首 / 未闭合 / 空 IRI（`<>`）→ None（PREFIX/BASE 声明校验共用）。
/// IRIREF 词法校验（评审 B M-4）：内容含 ASCII 空白或控制字符（0x00-0x20、0x7F）
/// → None——SPARQL 1.1 语法 `IRIREF ::= '<' ([^<>"{}|^`\\]-[#x00-#x20])* '>'`
/// 禁空白/控制字符（Jena 同款拒绝）；非 ASCII 合法字符放行（不误伤中文 IRI）。
/// 校验仅限本 prologue 路径，不扩大到 expand(a, )（存量宽松行为不动）。
fn take_bracketed_iri(s: &str) -> Option<(&str, &str)> {
    let body = s.strip_prefix('<')?;
    let close = body.find('>')?;
    if close == 0 {
        return None;
    }
    let iri = &body[..close];
    // is_ascii_control = 0x00-0x1F + 0x7F；is_ascii_whitespace 补 0x20 空格
    // （\t/\r/\n/0x0C 已含于控制字符集）——合并即 [#x00-#x20] + 0x7F 全拒
    if iri
        .chars()
        .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
    {
        return None;
    }
    Some((iri, &body[close + 1..]))
}

/// 静态校验：分组查询（GROUP BY/聚合/HAVING 存在）的投影变量须在 GROUP BY 变量、
/// 聚合目标或投影表达式 `(expr AS ?v)` 目标内（SPARQL 1.1 §18.2.4.1 语法级约束；
/// `SELECT *` 不参与校验）。
fn check_projection_grouping<A: ParseAdmission>(
    a: &A,
    form: &QueryForm,
    group_vars: &[String],
    agg_targets: &[String],
    proj_extends: &[(String, Expr)],
    trailing_values_vars: &[String],
) -> ParseResult<(), A> {
    for v in agg_targets
        .iter()
        .chain(proj_extends.iter().map(|(t, _)| t))
    {
        if trailing_values_vars.contains(v) {
            return Err(parse_error_on(
                a,
                format_args!(
                    "SELECT assignment target ?{v} already in-scope from trailing VALUES (SPARQL 1.1 §18.2.1)"
                ),
            ));
        }
    }
    let QueryForm::Select { projection, .. } = form else {
        return Ok(());
    };
    let grouped = !group_vars.is_empty() || !agg_targets.is_empty();
    if !grouped {
        return Ok(());
    }
    // `SELECT *` 与 GROUP BY/聚合投影互斥（SPARQL 1.1 §18.2.4.1，syn-bad-01 覆盖）
    if projection.iter().any(|v| v == "*") {
        return Err(parse_error_on(
            a,
            format_args!(
                "{}",
                text_on(
                    a,
                    "SELECT * not allowed with GROUP BY / aggregate projection"
                )?,
            ),
        ));
    }
    for v in projection {
        if group_vars.contains(v)
            || agg_targets.contains(v)
            || proj_extends.iter().any(|(t, _)| t == v)
            || trailing_values_vars.contains(v)
        {
            continue;
        }
        return Err(parse_error_on(
            a,
            format_args!("projection variable ?{v} not in GROUP BY (SPARQL 1.1 §18.2.4.1)"),
        ));
    }
    Ok(())
}

/// `<iri>` 直写或 `pfx:local` 前缀展开。
/// 宽松策略（保留 P0）：未声明的前缀原样保留（冒烟链路容忍省略 PREFIX 的查询）。
fn expand<A: ParseAdmission>(
    a: &A,
    tok: &str,
    prefixes: &HashMap<String, String>,
    strict: bool,
) -> ParseResult<String, A> {
    if tok.starts_with('<') && tok.ends_with('>') && tok.len() > 2 {
        return tok[1..tok.len() - 1].display_copy_on(a);
    }
    if let Some((pfx, local)) = tok.split_once(':') {
        if let Some(base) = prefixes.lookup_on(a, pfx)? {
            return format_on(a, format_args!("{base}{local}"));
        }
        if strict {
            return Err(parse_error_on(
                a,
                format_args!(
                "未声明的前缀 `{pfx}:`（严格模式——PName 须有 PREFIX 声明或改用尖括号全 IRI）: {tok}"
            ),
            ));
        }
        return tok.display_copy_on(a);
    }
    Err(parse_error_on(a, format_args!("cannot expand: {tok}")))
}

/// P0 兼容：从组模式抽取纯 BGP；含非 BGP 结构 → Unsupported（保持 P0 语义门禁）
fn collect_bgp<A: ParseAdmission>(a: &A, p: &GroupGraphPattern) -> ParseResult<Vec<TriplePat>, A> {
    match p {
        GroupGraphPattern::Bgp(pats) => Ok(pats.clone_on(a)?),
        GroupGraphPattern::Sequence(parts) => {
            let mut out = Vec::new();
            for part in parts {
                out.extend_on(a, collect_bgp(a, part)?)?;
            }
            Ok(out)
        }
        _ => Err(unsupported_error_on(
            a,
            format_args!("{}", text_on(a, "non-BGP construct not supported in P0")?,),
        )),
    }
}

/// 自由函数版词边界关键字判定（供 ahead_subquery / parse_select 预检用，
/// 输入应为已 trim_start 的串）
fn str_starts_kw(s: &str, kw: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < kw.len() || !b[..kw.len()].eq_ignore_ascii_case(kw.as_bytes()) {
        return false;
    }
    match s[kw.len()..].chars().next() {
        Some(c) => !(c.is_alphanumeric() || c == '_' || c == '-' || c == ':'),
        None => true,
    }
}

/// Update 模板侧别（C2：DELETE 侧 bnode 一律 Parse 拒绝，bad-10/11 负语法背书）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateSide {
    Insert,
    Delete,
    DeleteWhere,
}

/// 模板/数据块 bnode 标签扫描（s/o 两位；GRAPH 图名位解析期已限 Iri/Var，不产 bnode）
fn block_bnode_labels<'i, A: ParseAdmission>(
    a: &A,
    quads: &'i [QuadPat],
) -> ParseResult<Vec<&'i str>, A> {
    let mut out = Vec::new();
    for q in quads {
        for t in [&q.triple.s, &q.triple.o] {
            if let TermPat::BlankNode(b) = t {
                out.push_on(a, b.as_str())?;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "admitted_parser81_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "admitted_parser81_lang_dir_tests.rs"]
mod lang_dir_tests;

#[cfg(test)]
#[path = "admitted_parser81_stack_boundary_tests.rs"]
mod stack_boundary_tests;

#[cfg(test)]
#[path = "admitted_parser81_deep_drop_tests.rs"]
mod deep_drop_tests;
