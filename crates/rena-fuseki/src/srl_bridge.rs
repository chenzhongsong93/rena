//! SRL 生产桥（批 S2 T6，ADR-S2-2）：rena-sparql `eval_srl_fn` 单源承载
//! `rena_owl::srl::SrlFnEvaluator`——`DatalogEngine::set_srl_fn_evaluator` 注入后
//! SRL 规则集（`RulesetSpec::SrlText`）表达式函数（55 内建/运算符族/cast 六件）
//! 在物化面生效。rena-owl 红线保持（lib 仅依 rena-rdf/rena-storage）——本桥即
//! 计划书「生产桥归 rena-fuseki」落点（批 N sparql_bridge.rs 先例同构）。
//!
//! 口径（与 rena-owl tests 桥双桥同构）：
//! - 静态错误（UnknownFunction/控制形式误调度）→ Err 穿透 = 物化 fail-closed；
//! - 值错误 → `Ok(None)` = SRL 解剔除（eval_srl_fn 单源既有语义，不重复实现）。

use rena_owl::ec::vocab;
use rena_owl::ec::{parse_time_literal, EventCalculus, TimeKey};
use rena_owl::error::ReasonerError;
use rena_owl::srl::SrlFnEvaluator;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::Graph;
use std::sync::Arc;

/// 生产桥。持有图仅为 `eval_srl_fn` 上下文签名承载——SRL 内建族为纯函数
/// （不含 GRAPH 访问），图不参与求值语义；调用方传数据图或空图结果恒同。
pub struct FusekiSrlBridge<G: Graph>(pub G);

impl<G: Graph + Send + Sync> SrlFnEvaluator for FusekiSrlBridge<G> {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args)
            .map_err(|e| ReasonerError::Unsupported(format!("SRL 函数委托静态错穿透: {e}")))
    }
}

/// 具备 Event Calculus 时态函数感知的只读快照 SRL 求值桥（Issue #95）。
///
/// 拦截 `https://rena.dev/fn#{holdsAt, happenedBefore, intervalOverlap}` 三项 EC
/// 时态内置函数，基于本轮只读快照上即时构建的 `EventCalculus` 索引求值；
/// 其余所有标准 SRL/SPARQL 运算符、内建函数与 XSD 类型转换直接委托给 `eval_srl_fn`。
pub struct EcAwareSrlBridge<G: Graph> {
    graph: G,
    ec: Option<Arc<EventCalculus>>,
}

impl<G: Graph> EcAwareSrlBridge<G> {
    pub fn new(graph: G, ec: Option<Arc<EventCalculus>>) -> Self {
        Self { graph, ec }
    }
}

fn ec_bool_term(b: bool) -> Term {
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

impl<G: Graph + Send + Sync> SrlFnEvaluator for EcAwareSrlBridge<G> {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        match name {
            vocab::FN_HOLDS_AT => {
                if args.len() != 4 {
                    return Err(ReasonerError::Unsupported(format!(
                        "rena:holdsAt 须四参 (s, p, v, t)，得 {} 参",
                        args.len()
                    )));
                }
                let [Some(s), Some(p), Some(v), Some(t_term)] =
                    [&args[0], &args[1], &args[2], &args[3]]
                else {
                    return Ok(None);
                };
                let Ok((t, _)) = parse_time_literal(t_term) else {
                    return Ok(None);
                };
                let holds = match &self.ec {
                    Some(ec) => ec.holds_at(&(s.clone(), p.clone(), v.clone()), t),
                    None => false,
                };
                Ok(Some(ec_bool_term(holds)))
            }
            vocab::FN_HAPPENED_BEFORE => {
                if args.len() != 2 {
                    return Err(ReasonerError::Unsupported(format!(
                        "rena:happenedBefore 须两参 (e1, e2)，得 {} 参",
                        args.len()
                    )));
                }
                let [Some(e1), Some(e2)] = [&args[0], &args[1]] else {
                    return Ok(None);
                };
                let Some(ec) = &self.ec else {
                    return Ok(None);
                };
                let (Some(t1), Some(t2)) = (ec.event_time(e1), ec.event_time(e2)) else {
                    return Ok(None);
                };
                Ok(Some(ec_bool_term(t1 < t2)))
            }
            vocab::FN_INTERVAL_OVERLAP => {
                if args.len() != 4 {
                    return Err(ReasonerError::Unsupported(format!(
                        "rena:intervalOverlap 须四参 (s1, e1, s2, e2)，得 {} 参",
                        args.len()
                    )));
                }
                let [Some(s1), Some(e1), Some(s2), Some(e2)] =
                    [&args[0], &args[1], &args[2], &args[3]]
                else {
                    return Ok(None);
                };
                let parse =
                    |t: &Term| -> Option<TimeKey> { parse_time_literal(t).ok().map(|(k, _)| k) };
                let (Some(s1), Some(e1), Some(s2), Some(e2)) =
                    (parse(s1), parse(e1), parse(s2), parse(e2))
                else {
                    return Ok(None);
                };
                Ok(Some(ec_bool_term(s1 < e2 && s2 < e1)))
            }
            _ => rena_sparql::exec::eval_srl_fn(&self.graph, name, args)
                .map_err(|e| ReasonerError::Unsupported(format!("SRL 函数委托静态错穿透: {e}"))),
        }
    }
}
