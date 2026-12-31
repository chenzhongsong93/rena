//! 批 R T6-A3：ExecConfig.custom_fn 自定义函数钩（SPQ-180，ADR-R10）
//!
//! SHACL 1.2 sh:ListParameterExpressionFunction 宿主函数的 rena-sparql 侧机制锁：
//! 钩经 ExecConfig 注入（Arc dyn CustomFnResolver），预检（precheck）与运行时
//! 分发表（eval_function catch-all 前）双入口同查 `knows`——名单一致性不变式
//! 与 is_known_builtin 同则（钩放行集 = 钩可解析集）。
//!
//! 覆盖:测试设计§2.2 SPQ-180（① 钩放行+求值值；② knows=false 恒拒——预检
//! 与运行时双锚；③ Ok(None) 空结果 → BIND 不绑行保留）

use rena_rdf::term::{Literal, NamedNode, Term};
use rena_sparql::algebra;
use rena_sparql::error::ExprError;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, CustomFnResolver, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Graph, MemoryDataset};
use std::sync::Arc;

/// 探针解析器：放行 ex:f（返 "ok" 字面量）/ ex:empty（返 None）；其余不知
struct ProbeResolver;

impl CustomFnResolver for ProbeResolver {
    fn knows(&self, iri: &str) -> bool {
        iri == "http://ex.org/f" || iri == "http://ex.org/empty"
    }
    fn call(&self, _g: &dyn Graph, iri: &str, args: &[Term]) -> Result<Option<Term>, ExprError> {
        match iri {
            "http://ex.org/f" => {
                // 实参严格求值锚：args[0] 应已求值为字面量
                assert!(
                    matches!(args.first(), Some(Term::Literal(_))),
                    "实参须先求值: {args:?}"
                );
                Ok(Some(Term::Literal(Literal {
                    lexical: "ok".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                })))
            }
            "http://ex.org/empty" => Ok(None),
            _ => Err(ExprError::UnknownFunction(iri.to_string())),
        }
    }
}

fn run(cfg: ExecConfig, query: &str) -> Result<Vec<Bindings>, rena_sparql::error::QueryError> {
    let ds = MemoryDataset::new(1);
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_algebra_with_config(&ds, &alg, &cfg)
}

fn cfg_with_hook() -> ExecConfig {
    ExecConfig {
        union_default: false,
        prebound: None,
        custom_fn: Some(Arc::new(ProbeResolver)),
        embedding_index: None,
        score_registry: None,
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    }
}

// 覆盖:测试设计§2.2 SPQ-180（① 钩放行 + 求值值——BIND 绑定钩返回项）
#[test]
fn spq_180_custom_fn_dispatch() {
    let rows = run(
        cfg_with_hook(),
        "PREFIX ex: <http://ex.org/> SELECT ?v WHERE { BIND (ex:f('x') AS ?v) }",
    )
    .expect("钩放行应执行");
    assert_eq!(rows.len(), 1);
    let Some(Term::Literal(l)) = rows[0].get("v") else {
        panic!("?v 应为字面量: {:?}", rows[0])
    };
    assert_eq!(l.lexical, "ok");
}

// 覆盖:测试设计§2.2 SPQ-180（② knows=false 恒拒——装钩后未知 IRI 仍
// UnknownFunction 静态错误〔预检面〕；无钩时对 knows=true 的 IRI 同拒〔钩未装面〕）
#[test]
fn spq_180_unknown_still_rejected() {
    // 预检面：钩在但 knows=false
    let err = run(
        cfg_with_hook(),
        "PREFIX ex: <http://ex.org/> SELECT ?v WHERE { BIND (ex:g('x') AS ?v) }",
    )
    .expect_err("knows=false 应拒");
    assert!(
        matches!(err, rena_sparql::error::QueryError::UnknownFunction(_)),
        "{err:?}"
    );
    // 钩未装面：knows=true 的 IRI 在无钩配置下仍拒（现状铁线）
    let err2 = run(
        ExecConfig::default(),
        "PREFIX ex: <http://ex.org/> SELECT ?v WHERE { BIND (ex:f('x') AS ?v) }",
    )
    .expect_err("无钩应拒");
    assert!(
        matches!(err2, rena_sparql::error::QueryError::UnknownFunction(_)),
        "{err2:?}"
    );
}

// 覆盖:测试设计§2.2 SPQ-180（③ Ok(None) 空结果 → 值错误回落——BIND 不绑定、
// 行保留〔?v 缺席〕；运行时面锚）
#[test]
fn spq_180_empty_result_unbound() {
    let rows = run(
        cfg_with_hook(),
        "PREFIX ex: <http://ex.org/> SELECT ?v WHERE { BIND (ex:empty('x') AS ?v) }",
    )
    .expect("空结果非查询级错误");
    assert_eq!(rows.len(), 1, "行保留（BIND 值错误不滤行）");
    assert!(!rows[0].contains_key("v"), "?v 应未绑定: {:?}", rows[0]);
}

/// 具名实参标记（防 clippy dead_code 误报 NamedNode import 面）
#[allow(dead_code)]
fn _marker() -> NamedNode {
    NamedNode::new("http://ex.org/marker")
}
