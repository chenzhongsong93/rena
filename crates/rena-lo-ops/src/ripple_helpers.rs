//! Living Ontology v2 风洞、唤醒与规则求值纯确定性辅助函数。

use crate::awaken_dtos::{AwakenRequest, ConvergenceItemDto, RippleCandidateOutcomeDto};
use crate::LO_RDF_TYPE;
use rena_lo_spi::{
    basis_objective_score, lo_bad_req, pareto_dominates, AblateParam, AblationSpec, JsonTerm,
    JsonTripleTerm, LoResult, MetaBindings, ParetoEvaluationMode, ParetoObjective,
    ParetoPreferenceSpec, RippleQuadJson, ScopedShaclViolationDto, LO_REDACTED_IRI,
    LO_REDACTED_SHAPE_IRI, LO_SH_VIOLATION,
};
use rena_rdf::parser::trig::TriGStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

/// SHACL 违规去重键 `(shape_iri, focus_node_json, path)`。
pub type ViolationKey = (String, String, Option<String>);

/// 计算字节切片的小写十六进制 SHA-256 摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// 递归收集 `JsonTerm` 中引用的所有 IRI 字符串。
pub fn collect_json_term_iris(term: &JsonTerm, out: &mut BTreeSet<String>) {
    match term {
        JsonTerm::Iri { value } => {
            out.insert(value.clone());
        }
        JsonTerm::Triple { triple_term } => {
            collect_json_term_iris(&triple_term.s, out);
            collect_json_term_iris(&triple_term.o, out);
        }
        _ => {}
    }
}

/// 构造用于去重对比的 SHACL 违规规范键。
pub fn violation_key(v: ScopedShaclViolationDto) -> ViolationKey {
    (
        v.shape_iri,
        serde_json::to_string(&v.focus_node).unwrap_or_default(),
        v.path,
    )
}

/// 生成受限调用者命中隐藏世界硬约束时的脱敏违规回执。
pub fn redacted_hidden_violation() -> ScopedShaclViolationDto {
    ScopedShaclViolationDto {
        shape_iri: LO_REDACTED_SHAPE_IRI.into(),
        focus_node: JsonTerm::Iri {
            value: LO_REDACTED_IRI.into(),
        },
        path: None,
        message:
            "Candidate violates a hidden world hard constraint (details redacted for scoped caller)"
                .into(),
        severity: LO_SH_VIOLATION.into(),
        perspectival: false,
    }
}

/// 解析风洞候选 JSON 四元组与可选 TriG*/Turtle* 文本增量。
pub fn parse_ripple_quads(
    json_quads: &[RippleQuadJson],
    rdf_text: Option<&str>,
    ptr: &str,
) -> LoResult<Vec<Quad>> {
    let mut out = Vec::with_capacity(json_quads.len());
    for (i, jq) in json_quads.iter().enumerate() {
        out.push(jq.to_quad(&format!("{ptr}/{i}"))?);
    }
    if let Some(raw) = rdf_text.filter(|s| !s.trim().is_empty()) {
        for q in TriGStarParser.parse(raw.as_bytes()) {
            out.push(q.map_err(|e| {
                lo_bad_req(
                    ptr,
                    "invalid_rdf_payload",
                    format!("RDF parse error: {e}"),
                    "valid Turtle*/TriG*",
                )
            })?);
        }
    }
    Ok(out)
}

/// 计算候选与基线各信号维度的显著度差值。
pub fn diff_facets(
    cand: &BTreeMap<String, f64>,
    base: &BTreeMap<String, f64>,
) -> BTreeMap<String, f64> {
    let mut out = cand.clone();
    for (d, v) in base {
        *out.entry(d.clone()).or_insert(0.0) -= *v;
    }
    out
}

/// 计算风洞候选的结构等价聚类指纹与量化分面摘要。
pub fn structural_fingerprint<'a, I>(
    conforms: bool,
    sig_preds: &BTreeSet<String>,
    convergence_entities: I,
    facet_totals: &BTreeMap<String, f64>,
    gap_count: usize,
) -> (String, BTreeSet<String>, BTreeMap<String, f64>)
where
    I: IntoIterator<Item = &'a str>,
{
    let convs: BTreeSet<&str> = convergence_entities
        .into_iter()
        .filter(|e| !e.starts_with("_:"))
        .collect();
    let (mut qb, mut qf) = (BTreeMap::new(), BTreeMap::new());
    for (d, v) in facet_totals {
        let k = (*v / 0.05).round() as i64;
        qb.insert(d.clone(), k);
        qf.insert(d.clone(), (k as f64) * 0.05);
    }
    let mut buf = vec![u8::from(conforms)];
    for p in sig_preds {
        buf.extend_from_slice(b"P:");
        buf.extend_from_slice(p.as_bytes());
    }
    for e in &convs {
        buf.extend_from_slice(b"C:");
        buf.extend_from_slice(e.as_bytes());
    }
    for (d, b) in &qb {
        buf.extend_from_slice(b"F:");
        buf.extend_from_slice(d.as_bytes());
        buf.extend_from_slice(&b.to_le_bytes());
    }
    buf.extend_from_slice(&(gap_count as u64).to_le_bytes());
    (sha256_hex(&buf), sig_preds.clone(), qf)
}

/// 将请求消融开关参数解析为标准 `AblationSpec`。
pub fn resolve_ablation(param: Option<&AblateParam>) -> AblationSpec {
    match param {
        None | Some(AblateParam::Bool(false)) => AblationSpec::default(),
        Some(AblateParam::Bool(true)) => AblationSpec {
            disable_srl_rules: true,
            disable_ppr_awaken: true,
            disable_open_collapse: true,
            ..Default::default()
        },
        Some(AblateParam::Spec(spec)) => spec.clone(),
    }
}

/// 从 `focus` 集合按 `MetaBindings` 视角类推理需要投影的视角 IRI 列表。
pub fn infer_perspectives_from_focus(
    quads: &[Quad],
    bindings: &MetaBindings,
    focus: &[String],
) -> Vec<String> {
    let focus_set: BTreeSet<&str> = focus.iter().map(String::as_str).collect();
    let mut found = BTreeSet::new();
    for q in quads {
        if q.p.0 == LO_RDF_TYPE {
            if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                if focus_set.contains(sn.0.as_str()) && bindings.perspective_classes.contains(&on.0)
                {
                    found.insert(sn.0.clone());
                }
            }
        }
    }
    found.into_iter().collect()
}

/// 判断给定规则是否在 `cursor` 有效时间窗 `[validFrom, validUntil)` 内。
pub fn is_rule_valid_at_cursor(bindings: &MetaBindings, rule_iri: &str, cursor: u64) -> bool {
    let Some(&(valid_from, valid_until)) = bindings.validity_windows.get(rule_iri) else {
        return true;
    };
    cursor >= valid_from && valid_until.is_none_or(|u| cursor < u)
}

/// 判断信号谓词及其顶层分面维度是否满足 include/exclude/消融过滤条件。
pub fn facet_allowed(
    pred_iri: &str,
    top_dim: &str,
    include: &BTreeSet<String>,
    exclude: &BTreeSet<String>,
    ablation_excluded: &BTreeSet<String>,
) -> bool {
    if !include.is_empty() && !include.contains(pred_iri) && !include.contains(top_dim) {
        return false;
    }
    if exclude.contains(pred_iri) || exclude.contains(top_dim) {
        return false;
    }
    if ablation_excluded.contains(pred_iri) || ablation_excluded.contains(top_dim) {
        return false;
    }
    true
}

/// 计算跨算子（`OP1`/`OP2`/`OP5`）命中 `>= 2` 次的交叉收敛实体列表。
pub fn compute_convergences(
    op1: &BTreeSet<String>,
    op2: &BTreeSet<String>,
    op5: &BTreeSet<String>,
) -> Vec<ConvergenceItemDto> {
    let all: BTreeSet<&String> = op1.iter().chain(op2).collect();
    all.into_iter()
        .filter_map(|iri| {
            let ops: Vec<String> = [(op1, "OP1_epistemic"), (op2, "OP2_srl"), (op5, "OP5_ppr")]
                .into_iter()
                .filter(|(set, _)| set.contains(iri))
                .map(|(_, name)| name.to_string())
                .collect();
            (ops.len() >= 2).then(|| ConvergenceItemDto {
                entity_iri: iri.clone(),
                operators: ops,
            })
        })
        .collect()
}

/// 计算唤醒请求规范化参数摘要（供只读缓存键区分消融掩码与请求载荷）。
pub fn compute_request_digest(req: &AwakenRequest, ablation_bits: u16) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(&(req, ablation_bits)).unwrap_or_default()).into()
}

/// 基于基线四元组切片应用风洞候选增量/删除并去重（小增量走借用线性扫描，大增量走 HashSet）。
pub fn build_candidate_quads(base_quads: &[Quad], adds: &[Quad], deletes: &[Quad]) -> Vec<Quad> {
    const LINEAR_THRESHOLD: usize = 32;
    let mut norm_adds: Vec<Quad> = Vec::with_capacity(adds.len());
    let add_set = if adds.len() > LINEAR_THRESHOLD {
        let mut set = HashSet::with_capacity(adds.len());
        for q in adds {
            if set.insert((&q.s, &q.p, &q.o)) {
                norm_adds.push(Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()));
            }
        }
        Some(set)
    } else {
        for q in adds {
            if !norm_adds
                .iter()
                .any(|a| a.s == q.s && a.p == q.p && a.o == q.o)
            {
                norm_adds.push(Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()));
            }
        }
        None
    };
    let del_set = (deletes.len() > LINEAR_THRESHOLD).then(|| {
        deletes
            .iter()
            .map(|d| (&d.s, &d.p, &d.o))
            .collect::<HashSet<_>>()
    });
    let mut out = Vec::with_capacity(base_quads.len() + norm_adds.len());
    for q in base_quads {
        let deleted = match &del_set {
            Some(set) => set.contains(&(&q.s, &q.p, &q.o)),
            None => deletes
                .iter()
                .any(|d| d.s == q.s && d.p == q.p && d.o == q.o),
        };
        if deleted {
            continue;
        }
        let overridden = match &add_set {
            Some(set) => set.contains(&(&q.s, &q.p, &q.o)),
            None => norm_adds
                .iter()
                .any(|a| a.s == q.s && a.p == q.p && a.o == q.o),
        };
        if !overridden {
            out.push(q.clone());
        }
    }
    out.extend(norm_adds);
    out
}

/// 将 `JsonTripleTerm` 编码为紧凑、无碰撞的长度前缀规范键（供 `OP2`/`OP6` 集合差比对）。
pub fn format_json_triple_key(jt: &JsonTripleTerm) -> String {
    let mut out = String::with_capacity(128);
    write_term_key(&mut out, &jt.s);
    write_lp(&mut out, 'P', &jt.p);
    write_term_key(&mut out, &jt.o);
    out
}

fn write_lp(out: &mut String, tag: char, val: &str) {
    let _ = write!(out, "{tag}{}:{val}", val.len());
}

fn write_term_key(out: &mut String, t: &JsonTerm) {
    match t {
        JsonTerm::Iri { value } => write_lp(out, 'I', value),
        JsonTerm::Bnode { id } => write_lp(out, 'B', id),
        JsonTerm::Literal {
            lexical,
            datatype,
            lang,
            dir,
        } => {
            write_lp(out, 'L', lexical);
            if let Some(d) = datatype {
                write_lp(out, 'D', d);
            }
            if let Some(l) = lang {
                write_lp(out, 'G', l);
            }
            if let Some(r) = dir {
                write_lp(out, 'R', r);
            }
            out.push(';');
        }
        JsonTerm::Triple { triple_term } => {
            out.push('(');
            write_term_key(out, &triple_term.s);
            write_lp(out, 'P', &triple_term.p);
            write_term_key(out, &triple_term.o);
            out.push(')');
        }
    }
}

/// 提取候选结果在指定信号维度下的偏好目标得分（缺省取增量差值）。
pub fn outcome_dim_score(
    o: &RippleCandidateOutcomeDto,
    dim: &str,
    obj: Option<&ParetoObjective>,
) -> f64 {
    let total = o.facet_totals.get(dim).copied().unwrap_or(0.0);
    let delta = o.facet_deltas.get(dim).copied().unwrap_or(0.0);
    obj.map(|p| basis_objective_score(total, delta, p))
        .unwrap_or(delta)
}

/// 按可选偏好规格计算可行候选的帕累托前沿 ID 集合。
pub fn compute_pareto_frontier(
    outcomes: &[RippleCandidateOutcomeDto],
    prefs: Option<&ParetoPreferenceSpec>,
    base_gaps: usize,
) -> (ParetoEvaluationMode, Vec<String>) {
    let feasible: Vec<_> = outcomes
        .iter()
        .filter(|o| o.conforms && o.hard_violation_count == 0)
        .collect();
    let Some(pref) = prefs.filter(|p| !p.is_empty()) else {
        return (
            ParetoEvaluationMode::UnrankedFeasible,
            feasible.into_iter().map(|o| o.id.clone()).collect(),
        );
    };
    let score_vec = |o: &RippleCandidateOutcomeDto| -> Vec<f64> {
        let mut v: Vec<f64> = pref
            .dimensions
            .iter()
            .map(|(d, obj)| outcome_dim_score(o, d, Some(obj)))
            .collect();
        if let Some(obj) = &pref.epistemic_gap {
            v.push(basis_objective_score(
                (base_gaps as isize + o.epistemic_gap_delta) as f64,
                o.epistemic_gap_delta as f64,
                obj,
            ));
        }
        if let Some(obj) = &pref.convergence {
            v.push(basis_objective_score(
                o.convergences.len() as f64,
                o.convergence_delta as f64,
                obj,
            ));
        }
        v
    };
    let vecs: Vec<Vec<f64>> = feasible.iter().map(|o| score_vec(o)).collect();
    let frontier = feasible
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            !vecs
                .iter()
                .enumerate()
                .any(|(j, vb)| *i != j && pareto_dominates(vb, &vecs[*i]))
        })
        .map(|(_, o)| o.id.clone())
        .collect();
    (ParetoEvaluationMode::PreferenceGuided, frontier)
}
