//! 批 BZ（ADR-BZ3）：本体版本注册表 HTTP 面——在线 schema 演化的版本坐标管理
//! （机制面：版本图约定 + 血统注册图 + current 指针；「该升哪个版/兼容性断言的
//! 业务含义」归应用，spec §2 机制/语义切分钉版）。
//!
//! 设计圣经：`specs/2026-09-04-batchbz-versioned-upgrade-design/spec.md`
//! §3 ADR-BZ3。
//!
//! ## 约定
//!
//! - **本体版本图 IRI = 应用自选**（注册时 `?graph=` 声明）——一版本一命名图；
//! - **registry 图 = `urn:rena:sys:ontology:{ds}`**（sys 命名空间同族——批 AN
//!   audit / 批 BY stream 先例），随 dataset 自包含（集群不变量 S1）；
//! - **注册记录词汇**：标准 OWL 复用 `owl:versionInfo`（字面量）/
//!   `owl:priorVersion`（IRI）/`owl:backwardCompatibleWith`（IRI）+ rena 扩展
//!   最小集 `rena:ontologyStatus`（current|deprecated 个体；缺席 = 已注册未
//!   提升）/ `rena:loadedAt`（epoch millis，xsd:integer）。
//!
//! ## 端点
//!
//! | 方法+路径 | 功能 | auth 档 |
//! |---|---|---|
//! | POST `/dataset/{ds}/ontology/versions?graph=&versionInfo=[&priorVersion=][&backwardCompatibleWith=][&makeCurrent=true]` | 注册：Content-Type 七格式分派（GSP 分派面复用）装载本体 quads 到声明的命名图 + registry 同事务登记 | Write |
//! | GET `/dataset/{ds}/ontology/versions` | 版本列表 + current 指针 | Read |
//!
//! 参数走 query string（GSP `?graph=` 先例——body 是 RDF 载荷本体，与 JSON
//! 参数面互斥；action/oag 的 JSON body 先例不适用于 RDF 载荷端点）。
//!
//! ## 语义要点
//!
//! - **载荷图覆写**：一切解析产出 quads 的图名覆写为声明的 `graph`（与 GSP
//!   quad 格式保留原图名的口径**有意不同**——本端点契约 = 「该本体版本 =
//!   该命名图」，版本坐标的单图载体保证）；
//! - **单事务**：begin_write 一次承载「本体 quads 装载 + registry 登记 +
//!   current 翻转」全写集——失败 abort 零残留（MVCC drop 不 commit，批 A）；
//! - **current 翻转**（makeCurrent=true）：持写门后读 registry（DiskDataset
//!   `default_graph()` 与写门两锁不相干——批 AV 推理 hook 事务内读图先例），
//!   旧 current 集合（排除本图）逐条 status current→deprecated 翻转后写入
//!   新记录；多旧 current（脏数据形态）全翻——fail-safe 收敛单 current；
//! - **makeCurrent 缺省 false**：注册为候选（不写 status）；
//! - 重注册同 graph = upsert（versionInfo/prior 等元数据覆写事实；status
//!   不动——仅 makeCurrent=true 提升）；
//! - 推理 hook 不挂（写面全为命名图——批 AX 过滤口径下 GSP 命名图写同型
//!   零物化；默认图物化由批 AV/AX update 写路径承担，漂移哨兵自愈）；
//! - 错误映射：dataset 404 先于参数校验 / 缺参·非法 IRI·非法布尔 400 /
//!   Content-Type 不识别 415 / RDF 解析失败 400 / 存储错 500。

use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use serde_json::{json, Value};

/// 本体 body 上限（8MB——shacl 同口径：TBox 文档与 shapes 图同量级；
/// 路由层须显式挂 DefaultBodyLimit::max，否则 axum 默认 2MiB 先拦截，
/// 评审 I-3 先例）
pub(crate) const ONTOLOGY_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// registry 图 IRI（sys 命名空间同族——批 AN audit/批 BY stream 先例）
pub(crate) fn registry_graph_iri(ds: &str) -> NamedNode {
    NamedNode::new(format!("urn:rena:sys:ontology:{ds}"))
}

/// 标准 OWL 血统词汇（复用——机制面不造私有血统词）
pub(crate) const OWL_VERSION_INFO: &str = "http://www.w3.org/2002/07/owl#versionInfo";
const OWL_PRIOR_VERSION: &str = "http://www.w3.org/2002/07/owl#priorVersion";
const OWL_BACKWARD_COMPAT: &str = "http://www.w3.org/2002/07/owl#backwardCompatibleWith";
/// rena 扩展最小集命名空间（https://rena.dev/ 族——oag#/agent#/ec# 同型）
const RENA_ONT_NS: &str = "https://rena.dev/ontology#";
/// xsd:integer（loadedAt epoch millis 词法类型）
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

pub(crate) fn rena_ont(local: &str) -> NamedNode {
    NamedNode::new(format!("{RENA_ONT_NS}{local}"))
}

pub(crate) fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

pub(crate) fn int_lit(n: u64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

/// epoch millis（rena-storage dataset::epoch_millis 同公式——pub(crate)
/// 不可跨 crate，仓内 DateTime 单源复用）
pub(crate) fn epoch_millis() -> u64 {
    (rena_rdf::datetime::DateTime::now_utc().to_epoch_micros() / 1000).max(0) as u64
}

/// current 翻转编辑集（**单源**——ontology_post 与 migration_http 终写臂同消费，
/// 翻转语义漂移防线）：旧 current 集合（排除 target）逐条 status current→
/// deprecated（多旧 current = 脏数据 fail-safe 全翻，收敛单 current）+ target
/// status=current 插入 quad。返回 (removes, inserts, previous_current)。
/// **持写门后调用**（registry 读须见最新已提交态——批 AV 事务内读图先例，
/// DiskDataset default_graph() 与写门两锁不相干）。
pub(crate) fn current_flip_edits<G: Graph>(
    g: &G,
    registry: &NamedNode,
    target: &Term,
) -> (Vec<Quad>, Vec<Quad>, Vec<Term>) {
    let status_p = rena_ont("ontologyStatus");
    let current_ind = Term::NamedNode(rena_ont("current"));
    let deprecated_ind = Term::NamedNode(rena_ont("deprecated"));
    let previous_current: Vec<Term> = g
        .quads_in_graph(registry, None, Some(&status_p), Some(&current_ind))
        .map(|q| q.s)
        .filter(|s| s != target)
        .collect();
    let mut removes = Vec::with_capacity(previous_current.len());
    let mut inserts = Vec::with_capacity(previous_current.len() + 1);
    for old in &previous_current {
        removes.push(Quad {
            g: Some(registry.clone()),
            s: old.clone(),
            p: status_p.clone(),
            o: current_ind.clone(),
        });
        inserts.push(Quad {
            g: Some(registry.clone()),
            s: old.clone(),
            p: status_p.clone(),
            o: deprecated_ind.clone(),
        });
    }
    inserts.push(Quad {
        g: Some(registry.clone()),
        s: target.clone(),
        p: status_p,
        o: current_ind,
    });
    (removes, inserts, previous_current)
}

/// POST /dataset/{ds}/ontology/versions——注册本体版本（Write 档）。
/// 成功 201 `{graph, versionInfo, status, previousCurrent}`（status =
/// "current"|"registered"；previousCurrent = 被翻转的旧 current 列表）。
pub async fn ontology_post<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // ①dataset 查找（404）先于参数校验——错误优先级与 query/update/GSP 同序
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    // ②参数面（query string——body 是 RDF 载荷，GSP ?graph= 先例）
    let raw_q = raw.unwrap_or_default();
    let param = |k: &str| crate::routes::query_param(&raw_q, k);
    let graph_s = param("graph").filter(|s| !s.is_empty()).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "缺 graph 参数（本体版本图 IRI）".to_string(),
        )
    })?;
    if !crate::gsp::is_absolute_iri(&graph_s) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("graph 非绝对 IRI: {graph_s}"),
        ));
    }
    let graph = NamedNode::new(graph_s.clone());
    let version_info = param("versionInfo")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "缺 versionInfo 参数".to_string()))?;
    let opt_iri = |k: &str| -> Result<Option<NamedNode>, (StatusCode, String)> {
        match param(k) {
            None => Ok(None),
            Some(v) if crate::gsp::is_absolute_iri(&v) => Ok(Some(NamedNode::new(v))),
            Some(v) => Err((StatusCode::BAD_REQUEST, format!("{k} 非绝对 IRI: {v}"))),
        }
    };
    let prior = opt_iri("priorVersion")?;
    let back_compat = opt_iri("backwardCompatibleWith")?;
    let make_current = match param("makeCurrent").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(v) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("makeCurrent 非法（仅 true|false）：{v}"),
            ))
        }
    };
    // ③Content-Type → parser（GSP 七格式分派面复用，不识别 → 415）
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parser = crate::gsp::parser_for_content_type(ct)?;
    // ④body → quads（解析失败 400）→ 图名覆写为声明 graph（单图载体契约，
    //   见模块注释「载荷图覆写」）
    let quads: Vec<Quad> = parser
        .parse(&body)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("RDF parse: {e}")))?
        .into_iter()
        .map(|q| Quad {
            g: Some(graph.clone()),
            ..q
        })
        .collect();
    // ⑤单事务：本体装载 + registry 登记 + current 翻转（abort = drop 不
    //   commit，零残留）
    let registry = registry_graph_iri(&ds);
    let graph_term = Term::NamedNode(graph.clone());
    let mut tx = dataset.begin_write().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("迁移事务开启失败: {e}"),
        )
    })?;
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // current 翻转编辑集（单源 current_flip_edits——持写门读 registry，
    // 事务内读图先例 = 批 AV 推理 hook；两锁不相干；多旧 current fail-safe 全翻）
    let (flip_rm, flip_ins, previous_current) = if make_current {
        current_flip_edits(&g, &registry, &graph_term)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    for q in &flip_rm {
        tx.remove(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("registry 翻转失败: {e}"),
            )
        })?;
    }
    for q in &flip_ins {
        tx.insert(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("registry 翻转失败: {e}"),
            )
        })?;
    }
    // upsert 覆写（INT-234 捕获修复——insert 幂等假覆盖是多值谓词累积：
    // versionInfo 1.0 旁挂 1.1 双值）：写入前摘除同谓词旧值。versionInfo/
    // loadedAt 恒覆写；priorVersion/backwardCompatibleWith 提供才覆写（缺席
    // 保持既有值 = 非破坏性部分更新）；status 不动——仅 makeCurrent 提升
    let mut upsert_preds = vec![NamedNode::new(OWL_VERSION_INFO), rena_ont("loadedAt")];
    if prior.is_some() {
        upsert_preds.push(NamedNode::new(OWL_PRIOR_VERSION));
    }
    if back_compat.is_some() {
        upsert_preds.push(NamedNode::new(OWL_BACKWARD_COMPAT));
    }
    for p in &upsert_preds {
        let olds: Vec<Quad> = g
            .quads_in_graph(&registry, Some(&graph_term), Some(p), None)
            .collect();
        for q in &olds {
            tx.remove(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("registry upsert 摘旧失败: {e}"),
                )
            })?;
        }
    }
    // registry 登记（loadedAt 每次重注册刷新；status 仅 makeCurrent 提升——
    // current_flip_edits 的 inserts 末条即 target status=current）
    let mut record = vec![
        Quad {
            g: Some(registry.clone()),
            s: graph_term.clone(),
            p: NamedNode::new(OWL_VERSION_INFO),
            o: str_lit(&version_info),
        },
        Quad {
            g: Some(registry.clone()),
            s: graph_term.clone(),
            p: rena_ont("loadedAt"),
            o: int_lit(epoch_millis()),
        },
    ];
    if let Some(p) = &prior {
        record.push(Quad {
            g: Some(registry.clone()),
            s: graph_term.clone(),
            p: NamedNode::new(OWL_PRIOR_VERSION),
            o: Term::NamedNode(p.clone()),
        });
    }
    if let Some(b) = &back_compat {
        record.push(Quad {
            g: Some(registry.clone()),
            s: graph_term.clone(),
            p: NamedNode::new(OWL_BACKWARD_COMPAT),
            o: Term::NamedNode(b.clone()),
        });
    }
    // 写集应用：registry 记录 + 本体载荷（同事务）
    for q in record.iter().chain(quads.iter()) {
        tx.insert(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("注册写入失败: {e}"),
            )
        })?;
    }
    tx.commit().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("注册提交失败: {e}"),
        )
    })?;
    // 批 BP 写 handler 尾部口径：WAL 阈值 checkpoint + 统计世代 touch
    dataset.maybe_checkpoint().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("WAL 阈值 checkpoint 失败: {e}"),
        )
    })?;
    st.touch_data_version();
    let prev: Vec<Value> = previous_current
        .iter()
        .map(|t| match t {
            Term::NamedNode(n) => json!(n.0),
            other => json!(crate::agent_http::term_to_nt(other)),
        })
        .collect();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "graph": graph_s,
            "versionInfo": version_info,
            "status": if make_current { "current" } else { "registered" },
            "previousCurrent": prev,
            "registryGraph": registry.0,
        })),
    )
        .into_response())
}

/// GET /dataset/{ds}/ontology/versions——版本列表 + current 指针（Read 档）。
/// 200 `{versions: [{graph, versionInfo, priorVersion, backwardCompatibleWith,
/// status, loadedAt}], current}`（current = status=current 的图 IRI 或 null）
pub async fn ontology_list<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let registry = registry_graph_iri(&ds);
    let status_p = rena_ont("ontologyStatus");
    let loaded_at_p = rena_ont("loadedAt");
    // 版本主体集 = registry 内持 owl:versionInfo 者
    let mut subjects: Vec<Term> = g
        .quads_in_graph(
            &registry,
            None,
            Some(&NamedNode::new(OWL_VERSION_INFO)),
            None,
        )
        .map(|q| q.s)
        .collect();
    subjects.sort_by_key(crate::agent_http::term_to_nt);
    subjects.dedup();
    let prop_val = |s: &Term, p: &NamedNode| -> Option<Term> {
        g.quads_in_graph(&registry, Some(s), Some(p), None)
            .next()
            .map(|q| q.o)
    };
    fn term_json(t: &Term) -> Value {
        match t {
            Term::NamedNode(n) => json!(n.0),
            Term::Literal(l) => json!(l.lexical),
            other => json!(crate::agent_http::term_to_nt(other)),
        }
    }
    let mut versions: Vec<Value> = Vec::new();
    let mut current: Value = Value::Null;
    for s in &subjects {
        let version_info = prop_val(s, &NamedNode::new(OWL_VERSION_INFO));
        let prior = prop_val(s, &NamedNode::new(OWL_PRIOR_VERSION));
        let back_compat = prop_val(s, &NamedNode::new(OWL_BACKWARD_COMPAT));
        let status = prop_val(s, &status_p).map(|t| match t {
            Term::NamedNode(n) => n.0.strip_prefix(RENA_ONT_NS).unwrap_or(&n.0).to_string(),
            other => crate::agent_http::term_to_nt(&other),
        });
        let loaded_at = prop_val(s, &loaded_at_p).and_then(|t| match t {
            Term::Literal(l) => l.lexical.parse::<u64>().ok().map(Value::from),
            _ => None,
        });
        if status.as_deref() == Some("current") {
            current = term_json(s);
        }
        versions.push(json!({
            "graph": term_json(s),
            "versionInfo": version_info.as_ref().map(term_json),
            "priorVersion": prior.as_ref().map(term_json),
            "backwardCompatibleWith": back_compat.as_ref().map(term_json),
            "status": status,
            "loadedAt": loaded_at,
        }));
    }
    Ok(Json(json!({
        "versions": versions,
        "current": current,
        "registryGraph": registry.0,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    //! 批 BZ 单元：词汇/registry IRI 纯函数面（HTTP 行为锁在 tests/int_bz_version.rs）

    use super::*;

    #[test]
    fn bz_registry_graph_iri_sys_family() {
        let g = registry_graph_iri("demo");
        assert_eq!(g.0, "urn:rena:sys:ontology:demo");
    }

    #[test]
    fn bz_vocab_family_alignment() {
        // rena 扩展词汇 = https://rena.dev/ 族（oag#/agent#/ec# 同型先例）
        assert_eq!(
            rena_ont("ontologyStatus").0,
            "https://rena.dev/ontology#ontologyStatus"
        );
        assert_eq!(rena_ont("current").0, "https://rena.dev/ontology#current");
        assert_eq!(
            int_lit(42),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(NamedNode::new(XSD_INTEGER)),
                lang: None,
                dir: None,
            })
        );
    }
}
