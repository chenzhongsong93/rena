//! 纯同步抽取 Active Epoch 与风洞候选增量中的间接依赖边（`T-FINAL-08`）。
//!
//! 从 RDF 四元组中提取 `rdfs:subPropertyOf`、`owl:equivalentProperty`、`owl:inverseOf`、
//! `owl:sameAs`、`owl:propertyChainAxiom` 及 `rmeta:srl` 规则依赖，避免默认 `/lo/ripple`
//! 仅检查直接字面谓词而漏过间接自授权通道。

use crate::anti_self_licensing::{DependencyGraphModel, ProposalMutation, RuleDependency};
use rena_lo_spi::{RMETA_IN_RULE_SET, RMETA_PROLOGUE, RMETA_SRL};
use rena_rdf::term::{Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDFS_SUBPROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const OWL_EQUIVALENT_PROPERTY: &str = "http://www.w3.org/2002/07/owl#equivalentProperty";
const OWL_INVERSE_OF: &str = "http://www.w3.org/2002/07/owl#inverseOf";
const OWL_SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const OWL_PROPERTY_CHAIN_AXIOM: &str = "http://www.w3.org/2002/07/owl#propertyChainAxiom";

fn term_node_key(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::BlankNode(b) => Some(format!("_:{b}")),
        _ => None,
    }
}

fn iri_of(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}

/// 从四元组切片提取规则、`subPropertyOf`、`propertyChain`、`sameAs` 等依赖模型
pub fn extract_dependency_graph_from_quads(
    quads: &[Quad],
    context_prologue_quads: &[Quad],
) -> DependencyGraphModel {
    let mut model = DependencyGraphModel::default();
    let mut list_first: BTreeMap<String, String> = BTreeMap::new();
    let mut list_rest: BTreeMap<String, String> = BTreeMap::new();
    let mut chain_heads: Vec<(String, String)> = Vec::new();
    let mut prologues: BTreeMap<String, String> = BTreeMap::new();
    let mut rule_sets: BTreeMap<String, String> = BTreeMap::new();
    let mut srl_texts: Vec<(String, String)> = Vec::new();

    for q in context_prologue_quads {
        if let Some(s) = term_node_key(&q.s) {
            if q.p.0 == RMETA_PROLOGUE {
                if let Term::Literal(l) = &q.o {
                    prologues.insert(s, l.lexical.clone());
                }
            } else if q.p.0 == RMETA_IN_RULE_SET {
                if let Some(o) = iri_of(&q.o) {
                    rule_sets.insert(s, o);
                }
            }
        }
    }

    for q in quads {
        let p = q.p.0.as_str();
        match p {
            RDFS_SUBPROPERTY_OF => {
                if let (Some(c), Some(par)) = (iri_of(&q.s), iri_of(&q.o)) {
                    model.sub_properties.push((c, par));
                }
            }
            OWL_EQUIVALENT_PROPERTY => {
                if let (Some(a), Some(b)) = (iri_of(&q.s), iri_of(&q.o)) {
                    model.sub_properties.push((a.clone(), b.clone()));
                    model.sub_properties.push((b, a));
                }
            }
            OWL_INVERSE_OF | OWL_SAME_AS => {
                if let (Some(a), Some(b)) = (iri_of(&q.s), iri_of(&q.o)) {
                    model.same_as_aliases.push((a, b));
                }
            }
            OWL_PROPERTY_CHAIN_AXIOM => {
                if let (Some(derived), Some(head)) = (iri_of(&q.s), term_node_key(&q.o)) {
                    chain_heads.push((derived, head));
                }
            }
            RDF_FIRST => {
                if let (Some(s), Some(o)) = (term_node_key(&q.s), iri_of(&q.o)) {
                    list_first.insert(s, o);
                }
            }
            RDF_REST => {
                if let (Some(s), Some(o)) = (term_node_key(&q.s), term_node_key(&q.o)) {
                    list_rest.insert(s, o);
                }
            }
            RMETA_PROLOGUE => {
                if let (Some(s), Term::Literal(l)) = (term_node_key(&q.s), &q.o) {
                    prologues.insert(s, l.lexical.clone());
                }
            }
            RMETA_IN_RULE_SET => {
                if let (Some(s), Some(o)) = (term_node_key(&q.s), iri_of(&q.o)) {
                    rule_sets.insert(s, o);
                }
            }
            RMETA_SRL => {
                if let (Some(s), Term::Literal(l)) = (term_node_key(&q.s), &q.o) {
                    srl_texts.push((s, l.lexical.clone()));
                }
            }
            _ => {}
        }
    }

    for (derived, head) in chain_heads {
        let mut chain = Vec::new();
        let mut cur = head;
        let mut seen = BTreeSet::new();
        while cur != RDF_NIL && seen.insert(cur.clone()) {
            if let Some(item) = list_first.get(&cur) {
                chain.push(item.clone());
            }
            match list_rest.get(&cur) {
                Some(next) => cur = next.clone(),
                None => break,
            }
        }
        if !chain.is_empty() {
            model.property_chains.push((derived, chain));
        }
    }

    // 严格按规则所属 RuleSet 绑定专属 prologue，禁止跨 RuleSet 全局拼接重绑前缀。
    for (rule_id, body_text) in srl_texts {
        let prologue = rule_sets
            .get(&rule_id)
            .and_then(|rs| prologues.get(rs))
            .map(String::as_str)
            .unwrap_or("");
        let full = if prologue.is_empty() {
            body_text
        } else {
            format!("{prologue}\n{body_text}")
        };
        if let Some(dep) = extract_srl_rule_dependency(&rule_id, &full) {
            model.rules.push(dep);
        }
    }
    model
}

/// 合并两个依赖图模型（保持确定性去重）
pub fn merge_dependency_graphs(
    base: &DependencyGraphModel,
    extra: &DependencyGraphModel,
) -> DependencyGraphModel {
    let mut out = base.clone();
    out.rules.extend(extra.rules.iter().cloned());
    out.sub_properties
        .extend(extra.sub_properties.iter().cloned());
    out.property_chains
        .extend(extra.property_chains.iter().cloned());
    out.same_as_aliases
        .extend(extra.same_as_aliases.iter().cloned());
    out
}

/// 从候选四元组增量自动补全默认提案的规则、子属性、属性链与 `owl:sameAs` 别名
pub fn augment_proposal_from_quads(
    mut base: ProposalMutation,
    adds: &[Quad],
    deletes: &[Quad],
    context_prologue_quads: &[Quad],
) -> ProposalMutation {
    for q in adds.iter().chain(deletes.iter()) {
        base.target_predicates_written.insert(q.p.0.clone());
    }
    let ext = extract_dependency_graph_from_quads(adds, context_prologue_quads);
    base.added_rules.extend(ext.rules);
    base.added_sub_properties.extend(ext.sub_properties);
    base.added_property_chains.extend(ext.property_chains);
    base.added_same_as_aliases.extend(ext.same_as_aliases);
    base
}

/// 解析单条 SRL 规则文本中的头/正体/负体谓词 IRI
pub fn extract_srl_rule_dependency(rule_id: &str, srl_src: &str) -> Option<RuleDependency> {
    let mut prefixes = BTreeMap::new();
    let mut base_iri: Option<String> = None;
    let tokens = tokenize_srl(srl_src);
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].eq_ignore_ascii_case("PREFIX") && i + 2 < tokens.len() {
            if let (Some(pfx), Some(iri)) = (
                tokens[i + 1].strip_suffix(':'),
                strip_angle_iri(&tokens[i + 2]),
            ) {
                prefixes.insert(pfx.to_string(), iri);
                i += 3;
                continue;
            }
        } else if tokens[i].eq_ignore_ascii_case("BASE") && i + 1 < tokens.len() {
            if let Some(iri) = strip_angle_iri(&tokens[i + 1]) {
                base_iri = Some(iri);
                i += 2;
                continue;
            }
        }
        break;
    }

    let mut head_blocks = Vec::new();
    let mut body_blocks = Vec::new();
    while i < tokens.len() {
        let kw = tokens[i].to_ascii_uppercase();
        if kw == "RULE" || kw == "THEN" {
            if let Some((blk, next_i)) = next_brace_slice(&tokens, i + 1) {
                head_blocks.push(blk);
                i = next_i;
                continue;
            }
        } else if kw == "WHERE" || kw == "IF" {
            let mut j = i + 1;
            if j < tokens.len() && tokens[j].eq_ignore_ascii_case("GROUND") {
                j += 1;
            }
            if let Some((blk, next_i)) = next_brace_slice(&tokens, j) {
                body_blocks.push(blk);
                i = next_i;
                continue;
            }
        }
        i += 1;
    }

    let mut head_preds = BTreeSet::new();
    for blk in head_blocks {
        let mut dummy = BTreeSet::new();
        collect_block_preds(
            blk,
            false,
            &prefixes,
            base_iri.as_deref(),
            &mut head_preds,
            &mut dummy,
        );
    }
    let mut pos_preds = BTreeSet::new();
    let mut neg_preds = BTreeSet::new();
    for blk in body_blocks {
        collect_block_preds(
            blk,
            false,
            &prefixes,
            base_iri.as_deref(),
            &mut pos_preds,
            &mut neg_preds,
        );
    }
    if head_preds.is_empty() && pos_preds.is_empty() && neg_preds.is_empty() {
        return None;
    }
    Some(RuleDependency {
        rule_id: rule_id.to_string(),
        head_predicates: head_preds,
        positive_body_predicates: pos_preds,
        negative_body_predicates: neg_preds,
    })
}

fn next_brace_slice(tokens: &[String], mut idx: usize) -> Option<(&[String], usize)> {
    while idx < tokens.len() && tokens[idx] != "{" {
        idx += 1;
    }
    if idx >= tokens.len() {
        return None;
    }
    let start = idx + 1;
    let mut depth = 1usize;
    let mut cur = start;
    while cur < tokens.len() && depth > 0 {
        if tokens[cur] == "{" {
            depth += 1;
        } else if tokens[cur] == "}" {
            depth -= 1;
            if depth == 0 {
                return Some((&tokens[start..cur], cur + 1));
            }
        }
        cur += 1;
    }
    None
}

fn collect_block_preds(
    tokens: &[String],
    in_neg: bool,
    prefixes: &BTreeMap<String, String>,
    base_iri: Option<&str>,
    pos: &mut BTreeSet<String>,
    neg: &mut BTreeSet<String>,
) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Slot {
        Subj,
        Pred,
        Obj,
    }
    let mut stack: Vec<Slot> = vec![Slot::Subj];
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        let up = tok.to_ascii_uppercase();
        if up == "NOT" && matches!(stack.last(), Some(Slot::Subj)) {
            let mut j = i + 1;
            if j < tokens.len() && tokens[j].eq_ignore_ascii_case("GROUND") {
                j += 1;
            }
            if let Some((sub, ni)) = next_brace_slice(tokens, j) {
                collect_block_preds(sub, true, prefixes, base_iri, pos, neg);
                i = ni;
                continue;
            }
        } else if matches!(up.as_str(), "FILTER" | "SET")
            && matches!(stack.last(), Some(Slot::Subj))
        {
            i = skip_balanced(tokens, i + 1, "(", ")");
            continue;
        } else if up == "GROUP" && matches!(stack.last(), Some(Slot::Subj)) {
            let j = skip_to_brace(tokens, i + 1);
            if let Some((sub, ni)) = next_brace_slice(tokens, j) {
                collect_block_preds(sub, in_neg, prefixes, base_iri, pos, neg);
                i = ni;
                continue;
            }
        } else if tok == "{" && matches!(stack.last(), Some(Slot::Subj)) {
            if let Some((sub, ni)) = next_brace_slice(tokens, i) {
                collect_block_preds(sub, in_neg, prefixes, base_iri, pos, neg);
                i = ni;
                continue;
            }
        } else if tok == "." {
            if let Some(top) = stack.last_mut() {
                *top = Slot::Subj;
            }
        } else if tok == ";" {
            if let Some(top) = stack.last_mut() {
                *top = Slot::Pred;
            }
        } else if tok == "," {
            if let Some(top) = stack.last_mut() {
                *top = Slot::Obj;
            }
        } else if tok == "[" {
            let cur = stack.last().copied().unwrap_or(Slot::Subj);
            if cur == Slot::Subj {
                if let Some(top) = stack.last_mut() {
                    *top = Slot::Pred;
                }
            }
            stack.push(Slot::Pred);
        } else if tok == "]" {
            if stack.len() > 1 {
                stack.pop();
            }
            if matches!(stack.last(), Some(Slot::Subj)) {
                if let Some(top) = stack.last_mut() {
                    *top = Slot::Pred;
                }
            }
        } else if tok == "(" || tok == "<<(" || tok == "<<" {
            let cur = stack.last().copied().unwrap_or(Slot::Subj);
            let close = if tok == "(" {
                ")"
            } else if tok == "<<(" {
                ")>>"
            } else {
                ">>"
            };
            let ni = skip_balanced(tokens, i, tok, close);
            if cur == Slot::Pred {
                let target = if in_neg { &mut *neg } else { &mut *pos };
                for inner in &tokens[i + 1..ni.min(tokens.len())] {
                    if let Some(iri) = expand_pred_token(inner, prefixes, base_iri) {
                        target.insert(iri);
                    }
                }
                if let Some(top) = stack.last_mut() {
                    *top = Slot::Obj;
                }
            } else if cur == Slot::Subj {
                if let Some(top) = stack.last_mut() {
                    *top = Slot::Pred;
                }
            }
            i = ni;
            continue;
        } else {
            let cur = stack.last().copied().unwrap_or(Slot::Subj);
            match cur {
                Slot::Subj => {
                    if let Some(top) = stack.last_mut() {
                        *top = Slot::Pred;
                    }
                }
                Slot::Pred => {
                    let target = if in_neg { &mut *neg } else { &mut *pos };
                    for part in tok.split('/') {
                        let cleaned = part.trim_start_matches('^');
                        if let Some(iri) = expand_pred_token(cleaned, prefixes, base_iri) {
                            target.insert(iri);
                        }
                    }
                    if let Some(top) = stack.last_mut() {
                        *top = Slot::Obj;
                    }
                }
                Slot::Obj => {}
            }
        }
        i += 1;
    }
}

fn skip_to_brace(tokens: &[String], mut i: usize) -> usize {
    while i < tokens.len() && tokens[i] != "{" {
        i += 1;
    }
    i
}

fn skip_balanced(tokens: &[String], mut i: usize, open: &str, close: &str) -> usize {
    if i >= tokens.len() || tokens[i] != open {
        while i < tokens.len() && tokens[i] != open && tokens[i] != "{" {
            i += 1;
        }
        if i >= tokens.len() || tokens[i] != open {
            return i;
        }
    }
    let mut depth = 0usize;
    while i < tokens.len() {
        if tokens[i] == open {
            depth += 1;
        } else if tokens[i] == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    i
}

fn strip_angle_iri(tok: &str) -> Option<String> {
    tok.strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map(ToString::to_string)
}

fn expand_pred_token(
    tok: &str,
    prefixes: &BTreeMap<String, String>,
    base_iri: Option<&str>,
) -> Option<String> {
    if tok.is_empty() || matches!(tok.as_bytes()[0], b'?' | b'$' | b'"' | b'\'') {
        return None;
    }
    if tok == "a" {
        return Some(RDF_TYPE.to_string());
    }
    if let Some(iri) = strip_angle_iri(tok) {
        return if iri.contains(':') || base_iri.is_none() {
            Some(iri)
        } else {
            base_iri.map(|b| format!("{b}{iri}"))
        };
    }
    tok.split_once(':')
        .and_then(|(p, l)| prefixes.get(p).map(|ns| format!("{ns}{l}")))
}

fn push_adv(tokens: &mut Vec<String>, src: &str, i: &mut usize, len: usize) {
    tokens.push(src[*i..*i + len].to_string());
    *i += len;
}

fn tokenize_srl(src: &str) -> Vec<String> {
    let (mut tokens, b, mut i) = (Vec::new(), src.as_bytes(), 0usize);
    while i < b.len() {
        let ch = b[i] as char;
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if ch == '#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"<<(") || b[i..].starts_with(b")>>") {
            push_adv(&mut tokens, src, &mut i, 3);
            continue;
        }
        if b[i..].starts_with(b"<<") || b[i..].starts_with(b">>") {
            push_adv(&mut tokens, src, &mut i, 2);
            continue;
        }
        if b[i..].starts_with(b"<=") || b[i..].starts_with(b">=") {
            push_adv(&mut tokens, src, &mut i, 2);
            continue;
        }
        if ch == '<' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'>' {
                if b[j].is_ascii_whitespace()
                    || matches!(b[j], b'<' | b'"' | b'\'' | b'{' | b'}' | b'(' | b')')
                {
                    break;
                }
                j += 1;
            }
            if j > i + 1 && j < b.len() && b[j] == b'>' {
                tokens.push(src[i..=j].to_string());
                i = j + 1;
            } else {
                push_adv(&mut tokens, src, &mut i, 1);
            }
            continue;
        }
        if ch == '>' {
            push_adv(&mut tokens, src, &mut i, 1);
            continue;
        }
        if matches!(ch, '{' | '}' | '[' | ']' | '(' | ')' | ';' | ',')
            || (ch == '.' && (i + 1 >= b.len() || !(b[i + 1] as char).is_ascii_digit()))
        {
            push_adv(&mut tokens, src, &mut i, 1);
            continue;
        }
        if ch == '"' || ch == '\'' {
            let q = b[i];
            let triple = i + 2 < b.len() && b[i + 1] == q && b[i + 2] == q;
            let s = i;
            i += if triple { 3 } else { 1 };
            while i < b.len() {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if triple && i + 2 < b.len() && b[i] == q && b[i + 1] == q && b[i + 2] == q {
                    i += 3;
                    break;
                }
                if !triple && b[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(src[s..i].to_string());
            continue;
        }
        let s = i;
        while i < b.len() {
            let c = b[i] as char;
            if c.is_ascii_whitespace()
                || matches!(
                    c,
                    '{' | '}' | '[' | ']' | '(' | ')' | ';' | ',' | '<' | '>' | '"' | '\''
                )
            {
                break;
            }
            if c == '.'
                && (i + 1 >= b.len()
                    || (b[i + 1] as char).is_ascii_whitespace()
                    || matches!(b[i + 1] as char, '{' | '}' | '[' | ']' | ';'))
            {
                break;
            }
            i += 1;
        }
        if i == s {
            let step = src[i..].chars().next().map_or(1, char::len_utf8);
            push_adv(&mut tokens, src, &mut i, step);
        } else {
            tokens.push(src[s..i].to_string());
        }
    }
    tokens
}
