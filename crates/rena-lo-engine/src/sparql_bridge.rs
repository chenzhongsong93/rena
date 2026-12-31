//! 独立于 `rena-fuseki` 的 Living Ontology v2 SPARQL 求值桥（`T-01` / Trap-9 根治）。
//!
//! 直接委托 `rena-sparql` 为 `rena-shacl::SparqlEvaluator` 与 `rena-owl::srl::SrlFnEvaluator`
//! 提供生产求值，确保 `--compat-fuseki=false` 时 `rmeta-shapes.ttl` 的 `sh:SPARQLConstraint`
//! 与 SRL 1.2 函数求值 100% 通电。

use rena_owl::error::ReasonerError;
use rena_owl::srl::SrlFnEvaluator;
use rena_rdf::term::{Quad, Term};
use rena_shacl::error::ShaclError;
use rena_shacl::sparql_eval::{SnapshotDataset, SparqlEvaluator};
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::exec::{execute_algebra_with_config, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, ReadOnlySnapshot};
use std::collections::HashMap;
use std::sync::Arc;

/// 纯同步 Living Ontology SPARQL 求值桥（零 `rena-fuseki` / 零 `tokio` 依赖）
#[derive(Clone)]
pub struct LoSparqlBridge {
    empty_ds: Arc<MemoryDataset>,
}

impl std::fmt::Debug for LoSparqlBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoSparqlBridge").finish()
    }
}

impl Default for LoSparqlBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl LoSparqlBridge {
    pub fn new() -> Self {
        Self {
            empty_ds: Arc::new(MemoryDataset::new(1)),
        }
    }

    fn run_query(
        query: &str,
        data: &dyn ReadOnlySnapshot,
        prebound: &HashMap<String, Term>,
        want_form: &str,
    ) -> Result<Vec<HashMap<String, Term>>, ShaclError> {
        let ds = SnapshotDataset::new(data, 1);
        let parsed =
            parse_query(query).map_err(|e| ShaclError::EvalError(format!("SPARQL parse: {e}")))?;
        let alg = algebra::translate(&parsed)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL translate: {e}")))?;
        let form_ok = matches!(
            (&alg.form, want_form),
            (QueryForm::Select { .. }, "select")
                | (QueryForm::Ask, "ask")
                | (QueryForm::Construct { .. }, "construct")
        );
        if !form_ok {
            return Err(ShaclError::EvalError(format!(
                "SPARQL query form mismatch (expected {want_form})"
            )));
        }
        let cfg = ExecConfig {
            union_default: false,
            prebound: if prebound.is_empty() {
                None
            } else {
                Some(prebound.clone())
            },
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            stats: None,
            score_stats_sink: None,
            score_cache_probe: None,
            service_executor: None,
            disable_wcoj: false,
        };
        execute_algebra_with_config(&ds, &alg, &cfg)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL exec: {e}")))
    }
}

impl SparqlEvaluator for LoSparqlBridge {
    fn select(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<HashMap<String, Term>>, ShaclError> {
        Self::run_query(query, data, prebound, "select")
    }

    fn ask(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<bool, ShaclError> {
        let rows = Self::run_query(query, data, prebound, "ask")?;
        Ok(!rows.is_empty())
    }

    fn construct(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<Quad>, ShaclError> {
        let ds = SnapshotDataset::new(data, 1);
        let parsed =
            parse_query(query).map_err(|e| ShaclError::EvalError(format!("SPARQL parse: {e}")))?;
        let alg = algebra::translate(&parsed)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL translate: {e}")))?;
        if !matches!(&alg.form, QueryForm::Construct { .. }) {
            return Err(ShaclError::EvalError(
                "SPARQL query form mismatch (expected construct)".into(),
            ));
        }
        let cfg = ExecConfig {
            union_default: false,
            prebound: if prebound.is_empty() {
                None
            } else {
                Some(prebound.clone())
            },
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            stats: None,
            score_stats_sink: None,
            score_cache_probe: None,
            service_executor: None,
            disable_wcoj: false,
        };
        let rows = execute_algebra_with_config(&ds, &alg, &cfg)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL exec: {e}")))?;
        Ok(rena_sparql::results::construct_to_quads(&alg, &rows))
    }

    fn eval_fn(
        &self,
        data: &dyn ReadOnlySnapshot,
        fn_local: &str,
        args: &[Option<Term>],
    ) -> Result<Option<Term>, ShaclError> {
        let ds = SnapshotDataset::new(data, 1);
        let g = ds
            .default_graph()
            .map_err(|e| ShaclError::EvalError(format!("dataset snapshot: {e}")))?;
        rena_sparql::exec::eval_shnex_sparql_fn(&g, fn_local, args.to_vec())
            .map_err(|e| ShaclError::EvalError(format!("sparql:{fn_local}: {e}")))
    }
}

const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";
const XSD_INTEGER_IRI: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// 仅对算术与值比较运算符按 W3C XSD 派生整数子类型替换规则提升至 `xsd:integer`；
/// `DATATYPE` / `sameTerm` 等保持原类型不变，非法或越界词法原样透传（Fail-Closed）。
fn promote_derived_xsd_int_arg(term: Term) -> Term {
    let Term::Literal(mut lit) = term else {
        return term;
    };
    let Some(dt_iri) = lit.datatype.as_ref().map(|d| d.0.as_str()) else {
        return Term::Literal(lit);
    };
    let Some(local) = dt_iri.strip_prefix(XSD_NS) else {
        return Term::Literal(lit);
    };
    let lex = lit.lexical.trim();
    let in_range = match local {
        "nonNegativeInteger" => lex.parse::<i128>().map_or_else(
            |_| {
                let d = lex.strip_prefix('+').unwrap_or(lex);
                !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
            },
            |v| v >= 0,
        ),
        "positiveInteger" => lex.parse::<i128>().map_or_else(
            |_| {
                let d = lex.strip_prefix('+').unwrap_or(lex);
                !d.is_empty()
                    && d.bytes().all(|b| b.is_ascii_digit())
                    && d.bytes().any(|b| b != b'0')
            },
            |v| v > 0,
        ),
        "nonPositiveInteger" => lex.parse::<i128>().is_ok_and(|v| v <= 0),
        "negativeInteger" => lex.parse::<i128>().is_ok_and(|v| v < 0),
        "unsignedLong" => lex.parse::<u64>().is_ok(),
        "unsignedInt" => lex.parse::<u32>().is_ok(),
        "unsignedShort" => lex.parse::<u16>().is_ok(),
        "unsignedByte" => lex.parse::<u8>().is_ok(),
        "long" => lex.parse::<i64>().is_ok(),
        "int" => lex.parse::<i32>().is_ok(),
        "short" => lex.parse::<i16>().is_ok(),
        "byte" => lex.parse::<i8>().is_ok(),
        _ => false,
    };
    if in_range {
        lit.datatype = Some(rena_rdf::term::NamedNode::new(XSD_INTEGER_IRI));
    }
    Term::Literal(lit)
}

fn is_numeric_arith_or_cmp_op(name: &str) -> bool {
    matches!(
        name,
        "plus"
            | "subtract"
            | "multiply"
            | "divide"
            | "unary-minus"
            | "unary-plus"
            | "equals"
            | "not-equals"
            | "less-than"
            | "less-than-or-equal"
            | "greater-than"
            | "greater-than-or-equal"
    )
}

impl SrlFnEvaluator for LoSparqlBridge {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        let g = self
            .empty_ds
            .default_graph()
            .map_err(|e| ReasonerError::Unsupported(format!("empty snapshot: {e}")))?;
        let args = if is_numeric_arith_or_cmp_op(name) {
            args.into_iter()
                .map(|a| a.map(promote_derived_xsd_int_arg))
                .collect()
        } else {
            args
        };
        rena_sparql::exec::eval_srl_fn(&g, name, args)
            .map_err(|e| ReasonerError::Unsupported(format!("SRL fn '{name}': {e}")))
    }
}

/// 在隔离临时内存库上针对只读视图运行 W3C SPARQL Update 并计算精确 `(adds, deletes)` 差集
pub fn diff_sparql_update_on_view(
    view: &dyn rena_lo_spi::LoSnapshotView,
    sparql_update: &str,
) -> rena_lo_spi::LoResult<(Vec<Quad>, Vec<Quad>)> {
    use crate::CanonicalSnapshotView;
    use rena_lo_spi::lo_bad_req;
    use rena_storage::{Graph, WriteTx};
    use std::collections::{BTreeMap, BTreeSet};

    let bad_upd = |prefix: &str, e: &dyn std::fmt::Display| {
        lo_bad_req(
            "/update",
            "invalid_sparql_update",
            format!("{prefix}: {e}"),
            "valid W3C SPARQL Update statement",
        )
    };
    let parsed = rena_sparql::parse_update(sparql_update)
        .map_err(|e| bad_upd("SPARQL Update parse failed", &e))?;
    let temp = MemoryDataset::new(1);
    let mut before_set = BTreeSet::new();
    {
        let mut tx = temp
            .begin_write()
            .map_err(|e| rena_lo_spi::LoError::Storage(e.to_string()))?;
        view.visit_merged_quads(None, None, None, false, &mut |q| {
            let clean = Quad::triple(q.s.clone(), q.p.clone(), q.o.clone());
            before_set.insert(CanonicalSnapshotView::quad_key_str(&clean));
            let _ = tx.insert(&clean);
            true
        });
        tx.commit()
            .map_err(|e| rena_lo_spi::LoError::Storage(e.to_string()))?;
    }
    rena_sparql::execute_update(&temp, &parsed).map_err(|e| bad_upd("SPARQL Update failed", &e))?;
    let after_snap = temp
        .default_graph()
        .map_err(|e| rena_lo_spi::LoError::Storage(e.to_string()))?;
    let after_quads: BTreeMap<_, _> = after_snap
        .quads(None, None, None)
        .map(|q| {
            let clean = Quad::triple(q.s, q.p, q.o);
            (CanonicalSnapshotView::quad_key_str(&clean), clean)
        })
        .collect();
    let adds = after_quads
        .iter()
        .filter(|(k, _)| !before_set.contains(*k))
        .map(|(_, q)| q.clone())
        .collect();
    let mut deletes = Vec::new();
    view.visit_merged_quads(None, None, None, false, &mut |q| {
        if !after_quads.contains_key(&CanonicalSnapshotView::quad_key_str(q)) {
            deletes.push(Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()));
        }
        true
    });
    Ok((adds, deletes))
}
