//! 批 BS（ADR-BS3 / spec §2.3）：Event Calculus HTTP 装配——
//! `EcFnResolver`（rena:holdsAt/happenedBefore/intervalOverlap 三函数，
//! rena-sparql CustomFnResolver 注入——查询路径零改核心）+
//! `GET /dataset/{ds}/ec/intervals` 端点（JSON 区间数组，ADR-BS4 区间列举通道）。
//!
//! ## 函数语义（fail-closed，红线）
//!
//! - `rena:holdsAt(s, p, v, t)` 四参 → xsd:boolean：命题键 (s,p,v) 在 t 时刻
//!   成立判定（半开区间二分）；未声明/无区间 fluent = false（恒不成立，非错误）；
//!   t 形态错/时间类型不支持 → Err（不是返回 false）；
//! - `rena:happenedBefore(e1, e2)` 两参 → xsd:boolean：事件时序严格先于
//!   （`t1 < t2`，等值 = false）；任一事件无 happensAt → Err fail-closed；
//! - `rena:intervalOverlap(s1, e1, s2, e2)` 四时间参 → xsd:boolean：纯比较
//!   `s1 < e2 && s2 < e1`（半开区间相交）；参数形态错 → Err；
//! - 未注册函数 knows=false（既有 UnknownFunction 静态拒绝不变）；
//! - 错误传播面：resolver 的 Err（ExprError::Value 求值错误）经 rena-sparql
//!   既有分层——FILTER 语境按 SPARQL 标准错误语义行过滤（false）、BIND 语境
//!   变量 unbound（与合法 "true"/"false" 可区分，INT-196/199 锁）；resolver
//!   绝不吞错返回假值（Ok(Some(false))）——错误信号保留给求值层。
//!
//! 索引源 = 默认图（resolver 捕获 AppState + 数据集名自取；call 传入的
//! graph 参数为查询执行视图——union 视图下 EC 数据面仍绑定默认图，
//! spec 未覆盖 union EC 面，如实标注）。缓存世代对齐 = state.rs resolve_ec。

use crate::state::AppState;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_owl::ec::engine::{parse_time_literal, TimeKey};
use rena_owl::ec::vocab;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_sparql::algebra::GraphName;
use rena_sparql::error::ExprError;
use rena_sparql::exec::physical::CustomFnResolver;
use rena_storage::{Dataset, Graph};
use serde_json::Value;
use std::sync::Arc;

/// EC 三函数解析器（build_exec_config 注入——rena-sparql 零改动，ADR-BS3）。
/// 泛型捕获 AppState 克隆 + 数据集名（HNSW embedding_index 闭包同型）；
/// 未启用 EC 数据时行为 = knows 仅对三函数 true、其余 false（零行为变化）
pub struct EcFnResolver<D: Dataset> {
    pub state: Arc<AppState<D>>,
    pub ds: String,
}

/// xsd:boolean 字面量（三函数统一返回形态）
fn bool_term(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: if b {
            "true".to_string()
        } else {
            "false".to_string()
        },
        datatype: Some(NamedNode::new(vocab::XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

/// fail-closed 值错误（ExprError::Value → 求值错误 500 面）
fn ec_err(msg: String) -> ExprError {
    ExprError::Value(msg)
}

impl<D> CustomFnResolver for EcFnResolver<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    fn knows(&self, iri: &str) -> bool {
        matches!(
            iri,
            vocab::FN_HOLDS_AT | vocab::FN_HAPPENED_BEFORE | vocab::FN_INTERVAL_OVERLAP
        )
    }

    fn call(
        &self,
        _graph: &dyn Graph,
        iri: &str,
        args: &[Term],
    ) -> Result<Option<Term>, ExprError> {
        // 索引统一解析（默认图；构建失败 fail-closed 传播）
        let ec = self
            .state
            .resolve_ec(&self.ds, &GraphName::Default)
            .map_err(|e| ec_err(format!("EC 索引构建失败: {e}")))?;
        match iri {
            vocab::FN_HOLDS_AT => {
                if args.len() != 4 {
                    return Err(ec_err(format!(
                        "rena:holdsAt 须四参 (s, p, v, t)，得 {} 参",
                        args.len()
                    )));
                }
                let (t, _) = parse_time_literal(&args[3])
                    .map_err(|e| ec_err(format!("rena:holdsAt 时间参数非法: {e}")))?;
                let key = (args[0].clone(), args[1].clone(), args[2].clone());
                Ok(Some(bool_term(ec.holds_at(&key, t))))
            }
            vocab::FN_HAPPENED_BEFORE => {
                if args.len() != 2 {
                    return Err(ec_err(format!(
                        "rena:happenedBefore 须两参 (e1, e2)，得 {} 参",
                        args.len()
                    )));
                }
                let t1 = ec.event_time(&args[0]).ok_or_else(|| {
                    ec_err(format!(
                        "rena:happenedBefore 事件缺 ec:happensAt: {:?}",
                        args[0]
                    ))
                })?;
                let t2 = ec.event_time(&args[1]).ok_or_else(|| {
                    ec_err(format!(
                        "rena:happenedBefore 事件缺 ec:happensAt: {:?}",
                        args[1]
                    ))
                })?;
                Ok(Some(bool_term(t1 < t2)))
            }
            vocab::FN_INTERVAL_OVERLAP => {
                if args.len() != 4 {
                    return Err(ec_err(format!(
                        "rena:intervalOverlap 须四参 (s1, e1, s2, e2)，得 {} 参",
                        args.len()
                    )));
                }
                let parse = |t: &Term| -> Result<TimeKey, ExprError> {
                    parse_time_literal(t)
                        .map(|(k, _)| k)
                        .map_err(|e| ec_err(format!("rena:intervalOverlap 时间参数非法: {e}")))
                };
                let (s1, e1, s2, e2) = (
                    parse(&args[0])?,
                    parse(&args[1])?,
                    parse(&args[2])?,
                    parse(&args[3])?,
                );
                // 半开区间相交：[s1,e1) ∩ [s2,e2) ≠ ∅ ⇔ s1 < e2 && s2 < e1
                Ok(Some(bool_term(s1 < e2 && s2 < e1)))
            }
            // knows=false 的 IRI 不达此处（预检/运行时分发双入口同查名单）——
            // 防御性 UnknownFunction（名单一致性不变式）
            _ => Err(ExprError::UnknownFunction(iri.to_string())),
        }
    }
}

/// fluent 分量的轻量 JSON 呈现（IRI 裸串 / bnode `_:label` / 字面量词法 /
/// quoted triple Debug 串——富 term 呈现形态归后续需求驱动）
fn term_json(t: &Term) -> Value {
    match t {
        Term::NamedNode(n) => Value::String(n.0.clone()),
        Term::BlankNode(b) => Value::String(format!("_:{b}")),
        Term::Literal(l) => Value::String(l.lexical.clone()),
        Term::Triple(tt) => serde_json::json!({
            "type": "triple",
            "subject": term_json(tt.s()),
            "predicate": term_json(&Term::NamedNode(NamedNode::new(tt.p.0.as_str()))),
            "object": term_json(tt.o()),
        }),
    }
}

/// GET /dataset/{ds}/ec/intervals（ADR-BS4 区间列举通道）
///
/// - query 参数：`s`/`p`/`v`（可选，IRI 形态——按命题分量精确过滤）、
///   `graph`（可选命名图 IRI，缺省默认图）；
/// - 200 JSON：`{"fluents":[{"s":..,"p":..,"v":..,"intervals":[[from,to?],..]}]}`
///   （时间 = 词法串（to_quads 同源序列化）；to 省略/null = 开区间 +∞；
///   from 省略不出现于 JSON——initially 起点以 `null` 呈现与 to 对称）；
/// - 构建 fail-closed：数据病态 → 500 带指认；无 EC 数据 → 200 空 fluents；
/// - auth/ACL Read 档（既有中间件覆盖——与 /query 同数据面分类）。
pub async fn ec_intervals_get<D>(
    State(st): State<AppState<D>>,
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 参数解析（s/p/v/graph——RawQuery 手动分词，urldecode 同 explain 端点形态）
    let query = raw.unwrap_or_default();
    let mut f_s: Option<String> = None;
    let mut f_p: Option<String> = None;
    let mut f_v: Option<String> = None;
    let mut graph: Option<String> = None;
    // 批 CE（P3 #11）：scenario 叠加读参数
    let mut scenario: Option<String> = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = urldecode(v);
        match k {
            "s" => f_s = Some(v),
            "p" => f_p = Some(v),
            "v" => f_v = Some(v),
            "graph" => graph = Some(v),
            "scenario" => scenario = Some(v),
            _ => {}
        }
    }
    if scenario.is_some() && graph.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            "graph and scenario cannot be supplied together",
        )
            .into_response();
    }
    let graph_name = match graph {
        None => GraphName::Default,
        Some(g) if g.is_empty() => GraphName::Default,
        Some(g) => GraphName::Named(NamedNode::new(g)),
    };
    // dataset 存在性（404 先于索引构建）
    {
        let datasets = match st.datasets.read() {
            Ok(g) => g,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "dataset registry lock poisoned",
                )
                    .into_response()
            }
        };
        if !datasets.contains_key(&ds) {
            return (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")).into_response();
        }
    }
    // 批 CE（P3 #11）：scenario 叠加读——fork 钉扎基线 ∪ scenario 图
    // quads 直接物化 EC（不经共享缓存；scenario 组合面每查询物化）
    if let Some(sc) = scenario {
        return match crate::scenario_http::run_scenario_blocking(st.max_query_ms, move || {
            let quads = crate::scenario_http::scenario_overlay_quads(&st, &ds, &sc)?;
            let ec = rena_owl::ec::EventCalculus::from_quads_checked(&quads, &mut || {
                crate::scenario_http::checkpoint()
                    .map_err(|(_, message)| rena_owl::error::ReasonerError::EcBuild(message))
            })
            .map_err(|error| {
                crate::scenario_http::checkpoint().err().unwrap_or((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("EC scenario 叠加构建失败: {error}"),
                ))
            })?;
            render_intervals_checked(&ec, &f_s, &f_p, &f_v, &mut crate::scenario_http::checkpoint)
        })
        .await
        {
            Ok(response) => response,
            Err((code, message)) => (code, message).into_response(),
        };
    }
    // 索引解析（世代惰性对齐；构建失败 500 带指认——fail-closed 不静默）
    let ec = match st.resolve_ec(&ds, &graph_name) {
        Ok(ec) => ec,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("EC 索引构建失败: {e}"),
            )
                .into_response()
        }
    };
    render_intervals(&ec, &f_s, &f_p, &f_v)
}

/// JSON 组装共享尾（scenario 叠加臂与缓存索引臂同源——批 CE 抽取）
fn render_intervals(
    ec: &rena_owl::ec::EventCalculus,
    f_s: &Option<String>,
    f_p: &Option<String>,
    f_v: &Option<String>,
) -> Response {
    match intervals_json(ec, f_s, f_p, f_v, &mut || Ok(())) {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err((code, message)) => (code, message).into_response(),
    }
}

fn intervals_json(
    ec: &rena_owl::ec::EventCalculus,
    f_s: &Option<String>,
    f_p: &Option<String>,
    f_v: &Option<String>,
    checkpoint: &mut impl FnMut() -> Result<(), (StatusCode, String)>,
) -> Result<Value, (StatusCode, String)> {
    // JSON 组装（过滤 = 命题分量 IRI 精确匹配；无 EC 数据 → 空 fluents）
    let match_filter = |t: &Term, f: &Option<String>| -> bool {
        match f {
            None => true,
            Some(iri) => matches!(t, Term::NamedNode(n) if n.0 == *iri),
        }
    };
    let mut fluents = Vec::with_capacity(ec.fluents().len());
    for (i, (s, p, v)) in ec.fluents().iter().enumerate() {
        checkpoint()?;
        if !(match_filter(s, f_s) && match_filter(p, f_p) && match_filter(v, f_v)) {
            continue;
        }
        let mut intervals = Vec::with_capacity(ec.intervals_of(i).len());
        for (start, end) in ec.intervals_of(i) {
            checkpoint()?;
            let from = if *start == rena_owl::ec::TIME_MIN {
                Value::Null
            } else {
                Value::String(ec.time_lexical(i, *start))
            };
            let to = end
                .map(|e| Value::String(ec.time_lexical(i, e)))
                .unwrap_or(Value::Null);
            intervals.push(Value::Array(vec![from, to]));
        }
        let mut fluent = serde_json::Map::new();
        fluent.insert("s".into(), term_json(s));
        fluent.insert("p".into(), term_json(p));
        fluent.insert("v".into(), term_json(v));
        fluent.insert("intervals".into(), Value::Array(intervals));
        fluents.push(Value::Object(fluent));
    }
    checkpoint()?;
    let mut response = serde_json::Map::new();
    response.insert("fluents".into(), Value::Array(fluents));
    Ok(Value::Object(response))
}

struct CheckedJsonWriter<'a, F> {
    bytes: Vec<u8>,
    checkpoint: &'a mut F,
    failure: Option<(StatusCode, String)>,
}

impl<F: FnMut() -> Result<(), (StatusCode, String)>> std::io::Write for CheckedJsonWriter<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Err(failure) = (self.checkpoint)() {
            self.failure = Some(failure);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "EC response cancelled",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn render_intervals_checked(
    ec: &rena_owl::ec::EventCalculus,
    f_s: &Option<String>,
    f_p: &Option<String>,
    f_v: &Option<String>,
    checkpoint: &mut impl FnMut() -> Result<(), (StatusCode, String)>,
) -> Result<Response, (StatusCode, String)> {
    let value = intervals_json(ec, f_s, f_p, f_v, checkpoint)?;
    let bytes = {
        let mut writer = CheckedJsonWriter {
            bytes: Vec::new(),
            checkpoint,
            failure: None,
        };
        if let Err(error) = serde_json::to_writer(&mut writer, &value) {
            return Err(writer
                .failure
                .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())));
        }
        writer.bytes
    };
    checkpoint()?;
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response())
}

/// 极简 percent-decode（explain 端点同型——`<http://...>` 的 `:`/`/` 无需解码，
/// 仅 `%XX` 与 `+`；reasoning_http 同款内聚副本）
fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi << 4 | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod cg_tests {
    use super::*;
    use rena_rdf::parser::{turtle::TurtleParser, RdfParser};

    #[tokio::test]
    async fn cg_ec_real_json_serialization_is_cancellable_and_equivalent() {
        let quads = TurtleParser
            .parse(
                br#"
            @prefix ec: <https://rena.dev/ec#> .
            <urn:e> ec:happensAt 1 ; ec:initiates <urn:f> .
            <urn:f> ec:fluentOf <urn:s> ; ec:prop <urn:p> ; ec:value <urn:o> .
        "#,
            )
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let ec = rena_owl::ec::EventCalculus::from_quads(&quads).unwrap();
        let mut total = 0;
        let checked = render_intervals_checked(&ec, &None, &None, &None, &mut || {
            total += 1;
            Ok(())
        })
        .unwrap();
        assert!(total > 20, "JSON writer must consume the budget too");
        let normal = render_intervals(&ec, &None, &None, &None);
        let a = axum::body::to_bytes(checked.into_body(), usize::MAX)
            .await
            .unwrap();
        let b = axum::body::to_bytes(normal.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&a).unwrap(),
            serde_json::from_slice::<Value>(&b).unwrap()
        );
        let mut calls = 0;
        let error = render_intervals_checked(&ec, &None, &None, &None, &mut || {
            calls += 1;
            if calls >= total - 2 {
                Err((
                    StatusCode::BAD_REQUEST,
                    "cancel during serialization".into(),
                ))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(error.1, "cancel during serialization");
    }
}
