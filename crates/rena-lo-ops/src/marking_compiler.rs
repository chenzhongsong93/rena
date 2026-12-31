//! 纯 RDF Mandatory Marking / RLS 策略编译器（零 `rena-storage` 依赖）。
//!
//! 职责：
//! - 将 `urn:rena:lo:control` 与 `urn:rena:lo:markings` 四元组编译为紧凑 `CompiledMarkingPolicyData`；
//! - 提供 `markings_policy_to_quads` 与 `extract_marking_policy_dto` 支撑 `GET/PUT/PATCH /lo/admin/markings`；
//! - 提供稳定 RDF 1.2 三元组规范键 `canonical_triple_key`（含类型/语言/方向与嵌套 `TripleTerm`）。

use crate::ripple_helpers::sha256_hex;
use rena_lo_spi::rls::{
    CompiledBitRequirement, CompiledMarkingPolicyData, MarkingRuleDto, MarkingTargetDto,
    MarkingsPolicyResponseDto,
};
use rena_lo_spi::{
    lo_bad_req, lo_branch_graph_iri, JsonTerm, LoError, LoResult, LO_MARKINGS_GRAPH,
    LO_SYS_DEFAULT_REQUIRED_MARKING, LO_SYS_DENIED_MARKING, LO_SYS_MARKINGS_GENERATION,
    LO_SYS_MARKING_POLICY_ENABLED, LO_SYS_MARKING_REIFIER_IRI, LO_SYS_MARKING_RULE,
    LO_SYS_MARKING_TARGET_IRI, LO_SYS_MARKING_TARGET_KIND, LO_SYS_MARKING_TRIPLE_TERM,
    LO_SYS_REQUIRED_MARKING,
};
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
const CONTROL_SUBJECT: &str = "urn:rena:lo:dataset";

/// 规范化任意 RDF 1.2 词项键（保真区分 IRI / BlankNode / Literal(lex,dt,lang,dir) / TripleTerm）。
pub fn canonical_term_key(term: &Term) -> String {
    match term {
        Term::NamedNode(n) => format!("I:{}", n.0),
        Term::BlankNode(b) => format!("B:{b}"),
        Term::Literal(l) => {
            let dir = match l.dir {
                Some(BaseDir::Ltr) => "ltr",
                Some(BaseDir::Rtl) => "rtl",
                None => "",
            };
            format!(
                "L:{}|{}|{}|{}|{}",
                l.lexical.len(),
                l.lexical,
                l.datatype
                    .as_ref()
                    .map(|d| d.0.as_str())
                    .filter(|&d| d != XSD_STRING)
                    .unwrap_or(""),
                l.lang.as_deref().unwrap_or(""),
                dir
            )
        }
        Term::Triple(tt) => format!(
            "T:({})|({})|({})",
            canonical_term_key(&tt.s),
            tt.p.0,
            canonical_term_key(&tt.o)
        ),
    }
}

/// 规范化三元组 `(s, p, o)` 键（供三元组级 Marking 规则精确匹配）。
pub fn canonical_triple_key(s: &Term, p: &NamedNode, o: &Term) -> String {
    format!(
        "{}|{}|{}",
        canonical_term_key(s),
        p.0,
        canonical_term_key(o)
    )
}

/// 校验单个 Marking 标签名称语法（防控制字符与空串）。
pub fn validate_marking_token(tok: &str, ptr: &str) -> LoResult<()> {
    let valid = !tok.is_empty()
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'));
    if !valid {
        return Err(lo_bad_req(
            ptr,
            "invalid_marking_token",
            format!("invalid marking token '{tok}'"),
            "non-empty ASCII token matching [A-Za-z0-9:_.-]+",
        ));
    }
    Ok(())
}

/// 校验整组 Marking 规则合法性（目标 IRI/分支非空，标签合法，三元组完整）。
pub fn validate_marking_rules(default_req: Option<&str>, rules: &[MarkingRuleDto]) -> LoResult<()> {
    if let Some(d) = default_req {
        validate_marking_token(d, "/default_required_marking")?;
    }
    for (idx, r) in rules.iter().enumerate() {
        for m in &r.required_markings {
            validate_marking_token(m, &format!("/rules/{idx}/required_markings"))?;
        }
        for m in &r.denied_markings {
            validate_marking_token(m, &format!("/rules/{idx}/denied_markings"))?;
        }
        match &r.target {
            MarkingTargetDto::NamedGraph { graph_iri } if graph_iri.trim().is_empty() => {
                return Err(lo_bad_req(
                    format!("/rules/{idx}/target/graph_iri"),
                    "invalid_marking_target",
                    "graph_iri must not be empty",
                    "non-empty graph IRI",
                ));
            }
            MarkingTargetDto::Entity { entity_iri } if entity_iri.trim().is_empty() => {
                return Err(lo_bad_req(
                    format!("/rules/{idx}/target/entity_iri"),
                    "invalid_marking_target",
                    "entity_iri must not be empty",
                    "non-empty entity IRI",
                ));
            }
            MarkingTargetDto::Predicate { predicate_iri } if predicate_iri.trim().is_empty() => {
                return Err(lo_bad_req(
                    format!("/rules/{idx}/target/predicate_iri"),
                    "invalid_marking_target",
                    "predicate_iri must not be empty",
                    "non-empty predicate IRI",
                ));
            }
            MarkingTargetDto::Branch { branch_name } if branch_name.trim().is_empty() => {
                return Err(lo_bad_req(
                    format!("/rules/{idx}/target/branch_name"),
                    "invalid_marking_target",
                    "branch_name must not be empty",
                    "non-empty branch name",
                ));
            }
            MarkingTargetDto::Triple { .. } if r.target.as_triple_parts().is_none() => {
                return Err(lo_bad_req(
                    format!("/rules/{idx}/target"),
                    "invalid_marking_target",
                    "triple target must provide triple_term or (s, p, o)",
                    "triple_term or complete s/p/o fields",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// 将 `JsonTerm` 转为 `Term`（用于三元组规则规范化匹配键）。
pub fn json_term_to_rdf(jt: &JsonTerm) -> LoResult<Term> {
    let mut t = jt.to_rdf_term().map_err(|e| {
        lo_bad_req(
            "/rules/target",
            "invalid_marking_triple_term",
            format!("invalid RDF term in marking rule: {e}"),
            "valid JsonTerm",
        )
    })?;
    if let Term::Literal(ref mut l) = t {
        l.canonicalize();
    }
    Ok(t)
}

/// 从 `urn:rena:lo:control` 与 `urn:rena:lo:markings` 四元组编译位掩码策略（损坏则 Fail-Closed）。
pub fn compile_marking_policy(
    control_quads: &[Quad],
    markings_quads: &[Quad],
    _epoch_quads: &[Quad],
) -> LoResult<CompiledMarkingPolicyData> {
    let mut enabled = false;
    let mut default_req: Option<String> = None;
    let mut generation: u64 = 0;

    for q in control_quads {
        let Term::NamedNode(ref s) = q.s else {
            continue;
        };
        if s.0 != CONTROL_SUBJECT {
            continue;
        }
        match q.p.0.as_str() {
            LO_SYS_MARKING_POLICY_ENABLED => {
                let Term::Literal(ref l) = q.o else {
                    return Err(LoError::Storage(
                        "corrupt markingPolicyEnabled value".into(),
                    ));
                };
                enabled = match l.lexical.as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => {
                        return Err(LoError::Storage(format!(
                            "corrupt markingPolicyEnabled literal '{other}'"
                        )));
                    }
                };
            }
            LO_SYS_DEFAULT_REQUIRED_MARKING => {
                let Term::Literal(ref l) = q.o else {
                    return Err(LoError::Storage("corrupt defaultRequiredMarking".into()));
                };
                if !l.lexical.is_empty() {
                    default_req = Some(l.lexical.clone());
                }
            }
            LO_SYS_MARKINGS_GENERATION => {
                let Term::Literal(ref l) = q.o else {
                    return Err(LoError::Storage("corrupt markingsGeneration".into()));
                };
                generation = l.lexical.parse::<u64>().map_err(|_| {
                    LoError::Storage(format!("corrupt markingsGeneration '{}'", l.lexical))
                })?;
            }
            _ => {}
        }
    }

    let mut rule_subjects: BTreeSet<String> = BTreeSet::new();
    let mut kinds: BTreeMap<String, String> = BTreeMap::new();
    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    let mut reifiers: BTreeMap<String, String> = BTreeMap::new();
    let mut triples_json: BTreeMap<String, String> = BTreeMap::new();
    let mut req_marks: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut deny_marks: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for q in markings_quads {
        let subj = match &q.s {
            Term::NamedNode(n) => n.0.clone(),
            Term::BlankNode(b) => format!("_:{b}"),
            _ => continue,
        };
        match (q.p.0.as_str(), &q.o) {
            (RDF_TYPE, Term::NamedNode(n)) if n.0 == LO_SYS_MARKING_RULE => {
                rule_subjects.insert(subj);
            }
            (LO_SYS_MARKING_TARGET_KIND, Term::Literal(l)) => {
                kinds.insert(subj, l.lexical.clone());
            }
            (LO_SYS_MARKING_TARGET_IRI, Term::Literal(l)) => {
                targets.insert(subj, l.lexical.clone());
            }
            (LO_SYS_MARKING_TARGET_IRI, Term::NamedNode(n)) => {
                targets.insert(subj, n.0.clone());
            }
            (LO_SYS_MARKING_REIFIER_IRI, Term::NamedNode(n)) => {
                reifiers.insert(subj, n.0.clone());
            }
            (LO_SYS_MARKING_REIFIER_IRI, Term::Literal(l)) => {
                reifiers.insert(subj, l.lexical.clone());
            }
            (LO_SYS_MARKING_TRIPLE_TERM, Term::Literal(l)) => {
                triples_json.insert(subj, l.lexical.clone());
            }
            (LO_SYS_REQUIRED_MARKING, Term::Literal(l)) => {
                req_marks.entry(subj).or_default().insert(l.lexical.clone());
            }
            (LO_SYS_DENIED_MARKING, Term::Literal(l)) => {
                deny_marks
                    .entry(subj)
                    .or_default()
                    .insert(l.lexical.clone());
            }
            _ => {}
        }
    }

    let mut rules = Vec::with_capacity(rule_subjects.len());
    for subj in rule_subjects {
        let kind = kinds.get(&subj).ok_or_else(|| {
            LoError::Storage(format!("marking rule '{subj}' missing markingTargetKind"))
        })?;
        let target = match kind.as_str() {
            "named_graph" => MarkingTargetDto::NamedGraph {
                graph_iri: targets.remove(&subj).ok_or_else(|| {
                    LoError::Storage(format!("marking rule '{subj}' missing graph_iri"))
                })?,
            },
            "entity" => MarkingTargetDto::Entity {
                entity_iri: targets.remove(&subj).ok_or_else(|| {
                    LoError::Storage(format!("marking rule '{subj}' missing entity_iri"))
                })?,
            },
            "predicate" => MarkingTargetDto::Predicate {
                predicate_iri: targets.remove(&subj).ok_or_else(|| {
                    LoError::Storage(format!("marking rule '{subj}' missing predicate_iri"))
                })?,
            },
            "branch" => MarkingTargetDto::Branch {
                branch_name: targets.remove(&subj).ok_or_else(|| {
                    LoError::Storage(format!("marking rule '{subj}' missing branch_name"))
                })?,
            },
            "triple" => {
                let raw = triples_json.remove(&subj).ok_or_else(|| {
                    LoError::Storage(format!("marking rule '{subj}' missing triple_term"))
                })?;
                let mut dto: MarkingTargetDto = serde_json::from_str(&raw).map_err(|e| {
                    LoError::Storage(format!("corrupt marking rule '{subj}' triple json: {e}"))
                })?;
                if let MarkingTargetDto::Triple {
                    ref mut reifier_iri,
                    ..
                } = dto
                {
                    if reifier_iri.is_none() {
                        *reifier_iri = reifiers.remove(&subj);
                    }
                }
                dto
            }
            other => {
                return Err(LoError::Storage(format!(
                    "unknown markingTargetKind '{other}' in rule '{subj}'"
                )));
            }
        };
        rules.push(MarkingRuleDto {
            target,
            required_markings: req_marks.remove(&subj).unwrap_or_default(),
            denied_markings: deny_marks.remove(&subj).unwrap_or_default(),
        });
    }

    validate_marking_rules(default_req.as_deref(), &rules)?;

    // 字典序稳定分配位编号 0..N
    let mut all_tags: BTreeSet<String> = BTreeSet::new();
    if let Some(ref d) = default_req {
        all_tags.insert(d.clone());
    }
    for r in &rules {
        all_tags.extend(r.required_markings.iter().cloned());
        all_tags.extend(r.denied_markings.iter().cloned());
    }
    let mut tag_to_bit = BTreeMap::new();
    for (idx, tag) in all_tags.into_iter().enumerate() {
        let bit = u16::try_from(idx).map_err(|_| {
            LoError::QuotaExceeded("too many distinct marking tags (>65535)".into())
        })?;
        tag_to_bit.insert(tag, bit);
    }

    let mut default_requirement = CompiledBitRequirement::default();
    if let Some(ref d) = default_req {
        if let Some(&b) = tag_to_bit.get(d) {
            default_requirement.required_allow.insert_bit(b);
        }
    }

    let mut compiled = CompiledMarkingPolicyData {
        marking_policy_enabled: enabled,
        markings_generation: generation,
        default_required_marking: default_req,
        default_requirement,
        tag_to_bit,
        named_graph_reqs: BTreeMap::new(),
        branch_reqs: BTreeMap::new(),
        entity_reqs: BTreeMap::new(),
        predicate_reqs: BTreeMap::new(),
        triple_reqs: BTreeMap::new(),
        reifier_reqs: BTreeMap::new(),
        rules: rules.clone(),
    };

    for r in &rules {
        let req = build_bit_req(
            &compiled.tag_to_bit,
            &r.required_markings,
            &r.denied_markings,
        );
        match &r.target {
            MarkingTargetDto::NamedGraph { graph_iri } => {
                compiled
                    .named_graph_reqs
                    .entry(graph_iri.clone())
                    .or_default()
                    .merge_from(&req);
            }
            MarkingTargetDto::Branch { branch_name } => {
                compiled
                    .branch_reqs
                    .entry(branch_name.clone())
                    .or_default()
                    .merge_from(&req);
                compiled
                    .named_graph_reqs
                    .entry(lo_branch_graph_iri(branch_name))
                    .or_default()
                    .merge_from(&req);
            }
            MarkingTargetDto::Entity { entity_iri } => {
                compiled
                    .entity_reqs
                    .entry(entity_iri.clone())
                    .or_default()
                    .merge_from(&req);
            }
            MarkingTargetDto::Predicate { predicate_iri } => {
                compiled
                    .predicate_reqs
                    .entry(predicate_iri.clone())
                    .or_default()
                    .merge_from(&req);
            }
            MarkingTargetDto::Triple { .. } => {
                if let Some((reifier_opt, s_j, p_iri, o_j)) = r.target.as_triple_parts() {
                    let s_t = json_term_to_rdf(s_j)?;
                    let o_t = json_term_to_rdf(o_j)?;
                    let p_nn = NamedNode::new(p_iri);
                    let tkey = canonical_triple_key(&s_t, &p_nn, &o_t);
                    compiled
                        .triple_reqs
                        .entry(tkey)
                        .or_default()
                        .merge_from(&req);
                    if let Some(reif_iri) = reifier_opt.filter(|s| !s.is_empty()) {
                        compiled
                            .reifier_reqs
                            .entry(reif_iri.to_string())
                            .or_default()
                            .merge_from(&req);
                    }
                }
            }
        }
    }
    Ok(compiled)
}

fn build_bit_req(
    tag_to_bit: &BTreeMap<String, u16>,
    req_s: &BTreeSet<String>,
    deny_s: &BTreeSet<String>,
) -> CompiledBitRequirement {
    let mut r = CompiledBitRequirement::default();
    for t in req_s {
        if let Some(&b) = tag_to_bit.get(t) {
            r.required_allow.insert_bit(b);
        }
    }
    for t in deny_s {
        if let Some(&b) = tag_to_bit.get(t) {
            r.explicit_deny.insert_bit(b);
        }
    }
    r
}

fn typed_lit(lex: impl Into<String>, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: rena_rdf::term::normalize_datatype(Some(NamedNode::new(dt))),
        lang: None,
        dir: None,
    })
}

/// 将策略序列化为 `urn:rena:lo:markings` 四元组列表。
pub fn markings_rules_to_quads(rules: &[MarkingRuleDto]) -> LoResult<Vec<Quad>> {
    let g = NamedNode::new(LO_MARKINGS_GRAPH);
    let mut out = Vec::new();
    for rule in rules {
        let key = rule.target.canonical_key();
        let digest = &sha256_hex(key.as_bytes())[..24];
        let subj = Term::NamedNode(NamedNode::new(format!("urn:rena:lo:marking-rule:{digest}")));
        out.push(Quad {
            g: Some(g.clone()),
            s: subj.clone(),
            p: NamedNode::new(RDF_TYPE),
            o: Term::NamedNode(NamedNode::new(LO_SYS_MARKING_RULE)),
        });
        let (kind_str, iri_opt) = match &rule.target {
            MarkingTargetDto::NamedGraph { graph_iri } => ("named_graph", Some(graph_iri.as_str())),
            MarkingTargetDto::Entity { entity_iri } => ("entity", Some(entity_iri.as_str())),
            MarkingTargetDto::Predicate { predicate_iri } => {
                ("predicate", Some(predicate_iri.as_str()))
            }
            MarkingTargetDto::Branch { branch_name } => ("branch", Some(branch_name.as_str())),
            MarkingTargetDto::Triple { reifier_iri, .. } => ("triple", reifier_iri.as_deref()),
        };
        out.push(Quad {
            g: Some(g.clone()),
            s: subj.clone(),
            p: NamedNode::new(LO_SYS_MARKING_TARGET_KIND),
            o: typed_lit(kind_str, XSD_STRING),
        });
        if matches!(rule.target, MarkingTargetDto::Triple { .. }) {
            let raw = serde_json::to_string(&rule.target)
                .map_err(|e| LoError::Internal(format!("serialize triple rule: {e}")))?;
            out.push(Quad {
                g: Some(g.clone()),
                s: subj.clone(),
                p: NamedNode::new(LO_SYS_MARKING_TRIPLE_TERM),
                o: typed_lit(raw, XSD_STRING),
            });
            if let Some(reif) = iri_opt.filter(|s| !s.is_empty()) {
                out.push(Quad {
                    g: Some(g.clone()),
                    s: subj.clone(),
                    p: NamedNode::new(LO_SYS_MARKING_REIFIER_IRI),
                    o: Term::NamedNode(NamedNode::new(reif)),
                });
            }
        } else if let Some(target_val) = iri_opt {
            out.push(Quad {
                g: Some(g.clone()),
                s: subj.clone(),
                p: NamedNode::new(LO_SYS_MARKING_TARGET_IRI),
                o: typed_lit(target_val, XSD_STRING),
            });
        }
        for m in &rule.required_markings {
            out.push(Quad {
                g: Some(g.clone()),
                s: subj.clone(),
                p: NamedNode::new(LO_SYS_REQUIRED_MARKING),
                o: typed_lit(m, XSD_STRING),
            });
        }
        for m in &rule.denied_markings {
            out.push(Quad {
                g: Some(g.clone()),
                s: subj.clone(),
                p: NamedNode::new(LO_SYS_DENIED_MARKING),
                o: typed_lit(m, XSD_STRING),
            });
        }
    }
    Ok(out)
}

/// 构造更新控制图中 Marking 开关、默认必选与世代的 `(predicate, value_term)`。
pub fn markings_control_entries(
    enabled: bool,
    default_req: Option<&str>,
    generation: u64,
) -> Vec<(String, Option<Term>)> {
    vec![
        (
            LO_SYS_MARKING_POLICY_ENABLED.to_string(),
            Some(typed_lit(
                if enabled { "true" } else { "false" },
                XSD_BOOLEAN,
            )),
        ),
        (
            LO_SYS_DEFAULT_REQUIRED_MARKING.to_string(),
            default_req
                .filter(|s| !s.is_empty())
                .map(|s| typed_lit(s, XSD_STRING)),
        ),
        (
            LO_SYS_MARKINGS_GENERATION.to_string(),
            Some(typed_lit(generation.to_string(), XSD_NON_NEG_INT)),
        ),
    ]
}

/// 从编译态构造 HTTP/MCP 响应 DTO。
pub fn extract_marking_policy_dto(
    dataset_name: &str,
    compiled: &CompiledMarkingPolicyData,
) -> MarkingsPolicyResponseDto {
    MarkingsPolicyResponseDto {
        dataset: dataset_name.to_string(),
        marking_policy_enabled: compiled.marking_policy_enabled,
        default_required_marking: compiled.default_required_marking.clone(),
        active_rule_count: compiled.rules.len(),
        markings_generation: compiled.markings_generation,
        etag: format!("\"markings:{}\"", compiled.markings_generation),
        rules: compiled.rules.clone(),
    }
}
