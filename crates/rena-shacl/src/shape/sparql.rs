//! SHACL-SPARQL 解析面（批 N T2，Debt #14，F-SHC-2）：sh:sparql 约束 +
//! sh:prefixes（owl:imports 传递）+ 自定义 ConstraintComponent 声明 +
//! 形状上组件参数调用解析。
//!
//! 形态锚（22 条套件实读）：
//! - sh:sparql 值为引用 IRI（sparql-001）或内联 bnode（pre-binding-001 等）；
//! - sh:prefixes 目标节点携带 sh:declare 列表（sh:prefix/sh:namespace），
//!   并沿 owl:imports 传递收集（prefixes-001：不可达远程 imports 静默跳过）；
//! - 组件识别经 rdf:type + rdfs:subClassOf* 传递闭包（validator-001「various
//!   subclasses of the system classes」实证）；
//! - validator 三形态：sh:validator 通用 / sh:nodeValidator 仅 node 形状 /
//!   sh:propertyValidator 仅 property 形状（propertyValidator-select-001 实证）；
//! - 参数变量名 = 参数 sh:path IRI local name（$test1/$requiredParam 实证）；
//!   sh:optional true 参数缺席 → 变量不预绑；非 optional 参数缺席 → 组件整体跳过。

use super::{expect_iri, objects, sh, term_key};
use crate::constraint::{Constraint, ValidatorKind};
use crate::error::ShaclError;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};

use super::{ComponentDecl, ParamDecl, ValidatorDecl, ValidatorScope};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";

fn rdf(p: &str) -> NamedNode {
    NamedNode::new(format!("{RDF}{p}"))
}
fn rdfs(p: &str) -> NamedNode {
    NamedNode::new(format!("{RDFS}{p}"))
}
fn owl(p: &str) -> NamedNode {
    NamedNode::new(format!("http://www.w3.org/2002/07/owl#{p}"))
}

fn literal_string(t: &Term) -> Option<String> {
    match t {
        Term::Literal(l) => Some(l.lexical.clone()),
        _ => None,
    }
}

fn is_ncname_start_char(c: char) -> bool {
    matches!(
        c,
        'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{02FF}'
            | '\u{0370}'..='\u{037D}'
            | '\u{037F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

fn is_ncname_char(c: char) -> bool {
    is_ncname_start_char(c)
        || matches!(
            c,
            '-' | '.' | '0'..='9' | '\u{00B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
        )
}

fn is_sparql_varname_tail_char(c: char) -> bool {
    is_ncname_start_char(c)
        || c.is_ascii_digit()
        || matches!(c, '\u{00B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}')
}

/// W3C SHACL §6.2.1 参数本地名提取与校验：
/// "The local name of an IRI is defined as the longest NCNAME at the end of the IRI,
/// not immediately preceded by the first colon in the IRI."
/// 同时校验结果可作为合法非保留 SPARQL `VARNAME` 绑定使用，违规 fail-closed 返回 `MalformedShape`。
pub(crate) fn extract_parameter_local_name(iri: &str) -> Result<String, ShaclError> {
    let mut suffix_start = iri.len();
    for (idx, c) in iri.char_indices().rev() {
        if is_ncname_char(c) {
            suffix_start = idx;
        } else {
            break;
        }
    }
    let tail = &iri[suffix_start..];
    let Some((rel_start, _)) = tail.char_indices().find(|(_, c)| is_ncname_start_char(*c)) else {
        return Err(ShaclError::MalformedShape(format!(
            "SHACL 参数 sh:path IRI 末尾缺少合法 NCName: <{iri}>"
        )));
    };
    let ncname_start = suffix_start + rel_start;
    if let Some(first_colon) = iri.find(':') {
        if ncname_start == first_colon + 1 {
            return Err(ShaclError::MalformedShape(format!(
                "SHACL 参数 sh:path IRI 本地名不得紧跟首个冒号（W3C SHACL §6.2.1）: <{iri}>"
            )));
        }
    }
    let local = &iri[ncname_start..];
    if local.starts_with("__") || !local.chars().all(is_sparql_varname_tail_char) {
        return Err(ShaclError::MalformedShape(format!(
            "SHACL 参数 sh:path 本地名 '{local}' 不是合法 SPARQL 变量名: <{iri}>"
        )));
    }
    Ok(local.to_string())
}

/// rdfs:subClassOf 传递闭包归并：`ty` 是否归并到目标类 `target`（含直等 +
/// rdf:type 列表逐值展开）。by_subject 为 shapes 图 subject 索引
fn is_subclass_of(by_subject: &HashMap<String, Vec<Quad>>, ty: &str, target: &str) -> bool {
    let mut seen = HashSet::new();
    let mut stack = vec![ty.to_string()];
    while let Some(cur) = stack.pop() {
        if cur == target {
            return true;
        }
        if !seen.insert(cur.clone()) {
            continue;
        }
        // by_subject 键为 term_key 形态（iri: 前缀）——裸 IRI 查表必扑空
        if let Some(sq) = by_subject.get(&format!("iri:{cur}")) {
            for sc in objects(sq, &rdfs("subClassOf")) {
                if let Term::NamedNode(n) = sc {
                    stack.push(n.0);
                }
            }
        }
    }
    false
}

/// 节点的 rdf:type 值是否归并到目标类（闭包）
fn type_is_a(by_subject: &HashMap<String, Vec<Quad>>, node: &Term, target: &str) -> bool {
    let Some(sq) = by_subject.get(&term_key(node)) else {
        return false;
    };
    objects(sq, &rdf("type"))
        .iter()
        .any(|t| matches!(t, Term::NamedNode(n) if is_subclass_of(by_subject, &n.0, target)))
}

/// sh:prefixes 解析：目标节点的 sh:declare 列表 + owl:imports 传递（不可达跳过）
/// → SPARQL PREFIX 头文本。从 `node` 的 sh:prefixes 值出发。
pub(crate) fn resolve_prefix_header(
    by_subject: &HashMap<String, Vec<Quad>>,
    node: &Term,
) -> String {
    let mut decls: Vec<(String, String)> = Vec::new(); // (prefix, namespace) 保序去重
    let mut visited: HashSet<String> = HashSet::new();
    // SHACL 1.2（批 R T6，ADR-R9②）：图级前缀收集——`a sh:ShapesGraph` 节点的
    // sh:declare（+ owl:imports 传递）并入全部 SPARQL 查询前缀头（prefixes-002
    // 实证：非 ShapesGraph 节点的 declare 不收集）。确定性：节点按 term_key
    // 排序入栈；栈后进先出 → 节点级 sh:prefixes 链先处理（first-wins 去重），
    // 图级声明兜底垫底
    let mut graph_nodes: Vec<Term> = by_subject
        .values()
        .filter(|sq| {
            type_is_a(by_subject, &sq[0].s, &sh("ShapesGraph").0)
                || type_is_a(by_subject, &sq[0].s, &sh("RulesGraph").0)
        })
        .map(|sq| sq[0].s.clone())
        .collect();
    let node_prefixes = by_subject
        .get(&term_key(node))
        .map(|sq| objects(sq, &sh("prefixes")))
        .unwrap_or_default();
    // prefixes-004：缺省 sh:prefixes 时回退收集 owl:Ontology 节点上的声明
    if node_prefixes.is_empty() {
        let ont = owl("Ontology").0;
        for sq in by_subject.values() {
            if type_is_a(by_subject, &sq[0].s, &ont) {
                graph_nodes.push(sq[0].s.clone());
            }
        }
    }
    graph_nodes.sort_by_key(term_key);
    let mut stack: Vec<Term> = graph_nodes;
    stack.extend(node_prefixes);
    let version_iri = owl("versionIRI");
    while let Some(cur) = stack.pop() {
        let cur_key = term_key(&cur);
        if !visited.insert(cur_key.clone()) {
            continue;
        }
        let mut matching: Vec<&[Quad]> = Vec::new();
        if let Some(sq) = by_subject.get(&cur_key) {
            matching.push(sq.as_slice());
        }
        // prefixes-003：支持通过 owl:versionIRI 指向本体/形状图节点
        let mut version_matches: Vec<(&String, &[Quad])> = by_subject
            .iter()
            .filter(|(k, sq)| *k != &cur_key && objects(sq, &version_iri).contains(&cur))
            .map(|(k, sq)| (k, sq.as_slice()))
            .collect();
        version_matches.sort_by_key(|(k, _)| *k);
        for (_, sq) in version_matches {
            matching.push(sq);
        }
        if matching.is_empty() {
            continue; // 不可达远程 imports 静默跳过（I-2）
        }
        for sq in matching {
            for d in objects(sq, &sh("declare")) {
                if let Some(dsq) = by_subject.get(&term_key(&d)) {
                    let prefix = objects(dsq, &sh("prefix")).first().and_then(literal_string);
                    let ns = objects(dsq, &sh("namespace"))
                        .first()
                        .and_then(literal_string);
                    if let (Some(p), Some(ns)) = (prefix, ns) {
                        if !decls.iter().any(|(ep, _)| *ep == p) {
                            decls.push((p, ns));
                        }
                    }
                }
            }
            for imp in objects(sq, &owl("imports")) {
                stack.push(imp);
            }
        }
    }
    let mut out = String::new();
    for (p, ns) in decls {
        out.push_str(&format!("PREFIX {p}: <{ns}>\n"));
    }
    out
}

/// sh:sparql 约束解析（node 为 sh:sparql 值：引用 IRI 或内联 bnode）
pub(crate) fn parse_sparql_constraint(
    by_subject: &HashMap<String, Vec<Quad>>,
    node: &Term,
) -> Result<Constraint, ShaclError> {
    let Some(sq) = by_subject.get(&term_key(node)) else {
        return Err(ShaclError::MalformedShape(format!(
            "sh:sparql 约束节点未定义: {}",
            term_key(node)
        )));
    };
    let selects = objects(sq, &sh("select"));
    if selects.len() != 1 {
        return Err(ShaclError::MalformedShape(format!(
            "sh:sparql 约束须恰一条 sh:select（{} 条）: {}",
            selects.len(),
            term_key(node)
        )));
    }
    let text = literal_string(&selects[0])
        .ok_or_else(|| ShaclError::MalformedShape("sh:select 非字面量".into()))?;
    let header = resolve_prefix_header(by_subject, node);
    let messages: Vec<Literal> = objects(sq, &sh("message"))
        .iter()
        .filter_map(|t| match t {
            Term::Literal(l) => Some(l.clone()),
            _ => None,
        })
        .collect();
    // SHACL 1.2（批 R T6，ADR-R9①）：约束节点级 sh:severity 覆写结果 severity
    // （sparql-001 sh:Warning 透传实证）；非 IRI → MalformedShape（形状级同例）
    let severity = objects(sq, &sh("severity"))
        .first()
        .map(|t| expect_iri(t, "sh:severity"))
        .transpose()?;
    Ok(Constraint::SparqlSelect {
        node: node.clone(),
        query: format!("{header}{text}"),
        messages,
        severity,
    })
}

/// 图级组件声明解析（from_quads 前置调用）：subClassOf* 归并 sh:ConstraintComponent
/// 的每个节点 → ComponentDecl（参数 + validator 展开）
pub(crate) fn parse_components(
    by_subject: &HashMap<String, Vec<Quad>>,
) -> Result<Vec<ComponentDecl>, ShaclError> {
    let mut out = Vec::new();
    for (key, sq) in by_subject {
        // 组件识别：rdf:type 直为 sh:ConstraintComponent 或经 subClassOf* 归并
        // （含「rdf:type 自定义类 + 自定义类 subClassOf sh:ConstraintComponent」形态）
        let is_component = objects(sq, &rdf("type")).iter().any(|t| {
            matches!(t, Term::NamedNode(n) if is_subclass_of(by_subject, &n.0, &sh("ConstraintComponent").0))
        }) || objects(sq, &rdfs("subClassOf")).iter().any(|t| {
            matches!(t, Term::NamedNode(n) if is_subclass_of(by_subject, &n.0, &sh("ConstraintComponent").0))
        });
        if !is_component {
            continue;
        }
        let Term::NamedNode(iri) = &sq[0].s else {
            continue; // bnode 组件声明不支持（套件无此形态）
        };
        let _ = key;
        // 参数声明
        let mut parameters = Vec::new();
        for p in objects(sq, &sh("parameter")) {
            if let Some(psq) = by_subject.get(&term_key(&p)) {
                let Some(path) = objects(psq, &sh("path")).first().cloned() else {
                    continue;
                };
                let Term::NamedNode(path_nn) = path else {
                    continue;
                };
                let optional = objects(psq, &sh("optional"))
                    .iter()
                    .any(|t| matches!(t, Term::Literal(l) if l.lexical == "true"));
                parameters.push(ParamDecl {
                    var_name: extract_parameter_local_name(&path_nn.0)?,
                    path: path_nn,
                    optional,
                });
            }
        }
        // 组件级 sh:message 回退（validator 自身未声明 sh:message 时继承，message-001 实证）
        let comp_messages: Vec<Literal> = objects(sq, &sh("message"))
            .iter()
            .filter_map(|t| match t {
                Term::Literal(l) => Some(l.clone()),
                _ => None,
            })
            .collect();
        // validator 三形态
        let mut validators = Vec::new();
        for (pred, scope) in [
            ("validator", ValidatorScope::Any),
            ("nodeValidator", ValidatorScope::Node),
            ("propertyValidator", ValidatorScope::Property),
        ] {
            for v in objects(sq, &sh(pred)) {
                if let Some(mut vd) = parse_validator(by_subject, &v, scope) {
                    if vd.messages.is_empty() && !comp_messages.is_empty() {
                        vd.messages = comp_messages.clone();
                    }
                    validators.push(vd);
                }
            }
        }
        out.push(ComponentDecl {
            iri: iri.clone(),
            parameters,
            validators,
        });
    }
    // 确定性序（组件 IRI 排序，与 shapes 排序同口径）
    out.sort_by_key(|c| c.iri.0.clone());
    Ok(out)
}

/// validator 声明解析：subClassOf* 归并 Select/Ask 型 + sh:select/sh:ask 文本 +
/// PREFIX 展开 + message 直通（M-7：labelTemplate 不替换）
fn parse_validator(
    by_subject: &HashMap<String, Vec<Quad>>,
    node: &Term,
    scope: ValidatorScope,
) -> Option<ValidatorDecl> {
    let sq = by_subject.get(&term_key(node))?;
    let is_select = type_is_a(by_subject, node, &sh("SPARQLSelectValidator").0);
    let is_ask = type_is_a(by_subject, node, &sh("SPARQLAskValidator").0);
    let (kind, text_pred) = match (is_select, is_ask) {
        (true, _) => (ValidatorKind::Select, "select"),
        (false, true) => (ValidatorKind::Ask, "ask"),
        (false, false) => return None, // 非 SPARQL validator（v1 面外）
    };
    let text = objects(sq, &sh(text_pred))
        .first()
        .and_then(literal_string)?;
    let header = resolve_prefix_header(by_subject, node);
    let messages: Vec<Literal> = objects(sq, &sh("message"))
        .iter()
        .filter_map(|t| match t {
            Term::Literal(l) => Some(l.clone()),
            _ => None,
        })
        .collect();
    Some(ValidatorDecl {
        node: node.clone(),
        kind,
        query: format!("{header}{text}"),
        messages,
        scope,
    })
}

/// 形状上组件调用解析（parse_constraints 尾段调用）：形状 quads 内的非 sh:
/// 谓语若匹配组件参数 path → 组件调用（适用 validator 按形状性质过滤后逐一
/// 展开为 SparqlComponent 约束；**非 optional 参数缺席 → 该组件整体跳过**）。
/// 同谓语多值参数：v1 取首值（`vals.first()`），其余静默丢弃——套件无多值
/// 用例背书，逐值组合迭代（TopBraid 口径）留 v2 评估（双审 A M-3/B M-2 登记）
pub(crate) fn resolve_component_invocations(
    sq: &[Quad],
    components: &[ComponentDecl],
    is_property_shape: bool,
) -> Vec<Constraint> {
    let mut out = Vec::new();
    for comp in components {
        // 形状是否调用本组件：任一参数谓语出现
        let invoked = comp
            .parameters
            .iter()
            .any(|pd| objects(sq, &pd.path).into_iter().next().is_some());
        if !invoked {
            continue;
        }
        // 非 optional 参数任一缺席 → 组件整体跳过（I-5，optional-001 实证）
        let mut param_sets: Vec<(String, Term)> = Vec::new();
        let mut skip = false;
        for pd in &comp.parameters {
            let vals = objects(sq, &pd.path);
            match (vals.first(), pd.optional) {
                (Some(t), _) => param_sets.push((pd.var_name.clone(), t.clone())),
                (None, false) => {
                    skip = true;
                    break;
                }
                (None, true) => {} // optional 缺席 → 变量不预绑
            }
        }
        if skip {
            continue;
        }
        // validator 作用域过滤 + 展开
        for vd in &comp.validators {
            let applies = match vd.scope {
                ValidatorScope::Any => true,
                ValidatorScope::Node => !is_property_shape,
                ValidatorScope::Property => is_property_shape,
            };
            if !applies {
                continue;
            }
            out.push(Constraint::SparqlComponent {
                component: comp.iri.clone(),
                node: vd.node.clone(),
                kind: vd.kind,
                query: vd.query.clone(),
                messages: vd.messages.clone(),
                params: param_sets.clone(),
            });
        }
    }
    out
}
