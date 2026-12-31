//! SPARQL 1.2 Service Description（W3C `sparql12-service-description` WD 2026-11-18）
//!
//! - `GET /dataset/{ds}/service-description`（Read 档只读端点）
//! - `GET /dataset/{ds}/sparql` 与 `GET /dataset/{ds}/query` 在完全未携带 `query`
//!   查询参数时返回同源 Service Description（按 `Accept` 协商六格式 + `; version=`，默认 `text/turtle`）

use crate::routes::{rdf_response, run_blocking};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};

const SD_NS: &str = "http://www.w3.org/ns/sparql-service-description#";
const FMT_NS: &str = "http://www.w3.org/ns/formats/";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const MAX_SD_NAMED_GRAPHS: usize = 10_000;

fn sd(local: &str) -> NamedNode {
    NamedNode::new(format!("{SD_NS}{local}"))
}

fn fmt(local: &str) -> NamedNode {
    NamedNode::new(format!("{FMT_NS}{local}"))
}

fn triple(s: Term, p: NamedNode, o: Term) -> Quad {
    Quad { g: None, s, p, o }
}

fn endpoint_iri(headers: &HeaderMap, ds: &str) -> NamedNode {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let candidate = format!("{scheme}://{host}/dataset/{ds}/sparql");
        if oxiri::Iri::parse(candidate.as_str()).is_ok() {
            return NamedNode::new(candidate);
        }
    }
    let fallback = format!("http://localhost/dataset/{ds}/sparql");
    if oxiri::Iri::parse(fallback.as_str()).is_ok() {
        NamedNode::new(fallback)
    } else {
        NamedNode::new("http://localhost/sparql")
    }
}

/// 生成指定数据集的 W3C SPARQL 1.2 Service Description RDF 图并按 `Accept` 协商输出
pub(crate) async fn service_description_response<D>(
    st: AppState<D>,
    ds: String,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let endpoint = endpoint_iri(&headers, &ds);
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let union_default = st
            .union_default_graphs
            .read()
            .map(|u| u.contains(&ds))
            .unwrap_or(false);
        let federated = st.service_executor.is_some();

        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut named_graphs: Vec<NamedNode> =
            if g.has_named_graph_registry() && g.inventory_complete() {
                g.complete_named_graphs(MAX_SD_NAMED_GRAPHS)
                    .unwrap_or_else(|_| g.named_graphs().take(MAX_SD_NAMED_GRAPHS).collect())
            } else {
                // 非完备或无目录后端仅列真实非空具名图，绝不虚构不存在图
                g.named_graphs()
                    .filter(|nn| g.graph_nonempty(nn).unwrap_or(true))
                    .take(MAX_SD_NAMED_GRAPHS)
                    .collect()
            };
        named_graphs.sort_by(|a, b| a.0.cmp(&b.0));
        named_graphs.dedup();

        let service = Term::BlankNode("service".to_string());
        let default_ds = Term::BlankNode("defaultDataset".to_string());
        let default_graph = Term::BlankNode("defaultGraph".to_string());
        let rdf_type = NamedNode::new(RDF_TYPE);

        let mut quads = vec![
            triple(
                service.clone(),
                rdf_type.clone(),
                Term::NamedNode(sd("Service")),
            ),
            triple(service.clone(), sd("endpoint"), Term::NamedNode(endpoint)),
            triple(service.clone(), sd("defaultDataset"), default_ds.clone()),
            triple(
                default_ds.clone(),
                rdf_type.clone(),
                Term::NamedNode(sd("Dataset")),
            ),
            triple(
                default_ds.clone(),
                sd("defaultGraph"),
                default_graph.clone(),
            ),
            triple(
                default_graph,
                rdf_type.clone(),
                Term::NamedNode(sd("Graph")),
            ),
        ];

        for lang in [
            "SPARQL11Query",
            "SPARQL12Query",
            "SPARQL11Update",
            "SPARQL12Update",
        ] {
            quads.push(triple(
                service.clone(),
                sd("supportedLanguage"),
                Term::NamedNode(sd(lang)),
            ));
        }

        quads.push(triple(
            service.clone(),
            sd("feature"),
            Term::NamedNode(sd("EmptyGraphs")),
        ));
        if union_default {
            quads.push(triple(
                service.clone(),
                sd("feature"),
                Term::NamedNode(sd("UnionDefaultGraph")),
            ));
        }
        if federated {
            quads.push(triple(
                service.clone(),
                sd("feature"),
                Term::NamedNode(sd("BasicFederatedQuery")),
            ));
        }

        for rfmt in [
            "SPARQL_Results_JSON",
            "SPARQL_Results_XML",
            "SPARQL_Results_CSV",
            "SPARQL_Results_TSV",
            "Turtle",
            "N-Triples",
            "RDF_XML",
            "JSON-LD",
            "TriG",
            "N-Quads",
        ] {
            quads.push(triple(
                service.clone(),
                sd("resultFormat"),
                Term::NamedNode(fmt(rfmt)),
            ));
        }

        for ifmt in [
            "Turtle",
            "N-Triples",
            "RDF_XML",
            "JSON-LD",
            "TriG",
            "N-Quads",
            "RDFa",
        ] {
            quads.push(triple(
                service.clone(),
                sd("inputFormat"),
                Term::NamedNode(fmt(ifmt)),
            ));
        }

        for (idx, ng_iri) in named_graphs.into_iter().enumerate() {
            let ng_desc = Term::BlankNode(format!("namedGraph{idx}"));
            let ng_graph = Term::BlankNode(format!("namedGraphBody{idx}"));
            quads.push(triple(
                default_ds.clone(),
                sd("namedGraph"),
                ng_desc.clone(),
            ));
            quads.push(triple(
                ng_desc.clone(),
                rdf_type.clone(),
                Term::NamedNode(sd("NamedGraph")),
            ));
            quads.push(triple(ng_desc.clone(), sd("name"), Term::NamedNode(ng_iri)));
            quads.push(triple(ng_desc, sd("graph"), ng_graph.clone()));
            quads.push(triple(
                ng_graph,
                rdf_type.clone(),
                Term::NamedNode(sd("Graph")),
            ));
        }

        rdf_response(&quads, accept.as_deref())
    })
    .await
}

/// `GET /dataset/{ds}/service-description`
pub async fn service_description_get<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    service_description_response(st, ds, headers).await
}
