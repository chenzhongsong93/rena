//! string 族：minLength/maxLength/pattern+flags/languageIn/uniqueLang（ADR-F4）

use super::{Constraint, ConstraintInput};
use crate::engine::EvalCx;
use crate::report::ValidationResult;
use rena_rdf::term::Term;
use std::collections::HashMap;

/// string 族求值分派
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out: Vec<ValidationResult> = Vec::new();
    let mut viol = |value: Term| {
        out.push(ValidationResult::for_shape(
            input.shape,
            input.focus,
            Some(value),
            c.component(),
        ));
    };
    match c {
        Constraint::MinLength(min) => {
            for v in input.value_nodes {
                match string_repr(v) {
                    Some(s) if s.chars().count() >= *min as usize => {}
                    // bnode 无字符串表示 → 违例（SHACL 1.1 §4.4.1 同口径）
                    _ => viol(v.clone()),
                }
            }
        }
        Constraint::MaxLength(max) => {
            for v in input.value_nodes {
                match string_repr(v) {
                    Some(s) if s.chars().count() > *max as usize => viol(v.clone()),
                    Some(_) => {}
                    // bnode 无字符串表示 → 违例（SHACL 1.1 §4.4 同 minLength 口径；
                    // maxLength-001 approved 期望 _:b34236 违例实证）
                    None => viol(v.clone()),
                }
            }
        }
        Constraint::Pattern { pattern, flags } => {
            // 批 R T6-B1（Debt #15⑤ 清偿）：编译产物 EvalCx 缓存——key =
            // pattern + \x1f + flags，N focus 共享 shape 编译 1 次（旧 = 每
            // (focus × 约束) 编译 N 次）；编译失败 None 同缓存（WARN 一次不重复）
            let key = format!("{pattern}\u{1f}{}", flags.as_deref().unwrap_or(""));
            let re = cx
                .regex_cache
                .entry(key)
                .or_insert_with(|| build_regex(pattern, flags.as_deref()))
                .clone();
            match re {
                Some(re) => {
                    for v in input.value_nodes {
                        match string_repr(v) {
                            // fn:matches 搜索语义（子串命中即合规，pattern-002 实证）
                            Some(s) if re.is_match(&s) => {}
                            // 不匹配 / bnode 无字符串表示 → 违例（同 minLength 口径）
                            _ => viol(v.clone()),
                        }
                    }
                }
                None => cx
                    .warnings
                    .push(format!("sh:pattern 正则编译失败（WARN，跳过）: {pattern}")),
            }
        }
        Constraint::LanguageIn(ranges) => {
            for v in input.value_nodes {
                let ok = match v {
                    Term::Literal(l) => l
                        .lang
                        .as_deref()
                        .map(|tag| ranges.iter().any(|r| lang_matches(r, tag)))
                        .unwrap_or(false),
                    _ => false,
                };
                if !ok {
                    viol(v.clone());
                }
            }
        }
        Constraint::UniqueLang(true) => {
            // 每个重复语言标签的值一条违例（uniqueLang-001/002 校准位；无标签值不参与）
            let mut by_lang: HashMap<String, usize> = HashMap::new();
            for v in input.value_nodes {
                if let Term::Literal(l) = v {
                    if let Some(tag) = &l.lang {
                        *by_lang.entry(tag.to_lowercase()).or_default() += 1;
                    }
                }
            }
            for v in input.value_nodes {
                if let Term::Literal(l) = v {
                    if let Some(tag) = &l.lang {
                        if by_lang.get(&tag.to_lowercase()).copied().unwrap_or(0) > 1 {
                            viol(v.clone());
                        }
                    }
                }
            }
        }
        Constraint::SingleLine(_) => {
            // SHACL 1.2（批 R T5，ADR-R6）：字面量 lexical 不得含 \f \r \n \v 四换行
            // 符（singleLine-001 实证）；仅字面量受检（IRI/bnode 不激活），false 不产
            // 约束（解析面已滤）
            for v in input.value_nodes {
                if let Term::Literal(l) = v {
                    if l.lexical.contains(['\u{0C}', '\r', '\n', '\u{0B}']) {
                        viol(v.clone());
                    }
                }
            }
        }
        _ => unreachable!("string 分派臂之外的组件"),
    }
    out
}

/// 值节点字符串表示（字面量 lexical / IRI 串；bnode/triple 无 → None）
fn string_repr(v: &Term) -> Option<String> {
    match v {
        Term::Literal(l) => Some(l.lexical.clone()),
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}

/// XPath flags → regex crate（SHACL 1.1 §5.4.3：s/m/i/x/q；q = 全串按字面量转义）
fn build_regex(pattern: &str, flags: Option<&str>) -> Option<regex::Regex> {
    let flags = flags.unwrap_or("");
    if flags.contains('q') {
        return regex::Regex::new(&regex::escape(pattern)).ok();
    }
    let mut b = regex::RegexBuilder::new(pattern);
    for f in flags.chars() {
        match f {
            'i' => {
                b.case_insensitive(true);
            }
            'm' => {
                b.multi_line(true);
            }
            's' => {
                b.dot_matches_new_line(true);
            }
            'x' => {
                b.ignore_whitespace(true);
            }
            _ => return None, // 未知 flag → 编译失败 WARN 路径
        }
    }
    b.build().ok()
}

/// SPARQL langMatches 基本区间语义（小写不敏感；"en" 命中 "en-US"，ADR-F4）
fn lang_matches(range: &str, tag: &str) -> bool {
    let (r, t) = (range.to_lowercase(), tag.to_lowercase());
    t == r || t.starts_with(&format!("{r}-"))
}
