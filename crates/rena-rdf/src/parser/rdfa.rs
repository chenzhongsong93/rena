//! RDFa 核心子集解析器（自实现标签扫描器，批 C T6，决策 D3）
//!
//! 不引 html5ever：自实现 ~150 行标签+属性扫描器；处理模型为 RDFa Core 7.5 的裁剪序列——
//! 上下文栈传递 subject/vocab/prefix/lang，元素级求值。
//!
//! 核心属性子集（@inlist/role/processor graph/parseType XMLLiteral/非 XML host language 裁剪）：
//! - about（新 subject）/ resource / href / src（IRI 对象候选）
//! - typeof（rdf:type；无 about 时隐含新 bnode 主语）
//! - property（字面量对象 predicate；对象值取 content 属性，否则元素文本——纯文本完整提取列入已知偏差）
//! - rel/rev（IRI 对象，resource/href/src；rev 反向）
//! - vocab（默认 vocab 前缀）/ prefix（CURIE 前缀声明）
//! - xml:lang/lang 继承 / content / datatype / xml:base
//!
//! CURIE 解析：`prefix:local` + 已声明 prefix → IRI；xsd/rdf 内置；无前缀走 vocab；
//! 绝对 IRI（含 `://` 或 `urn:`）原样保留。
//! 不完整三元组链挂边（rel/rev 无 resource 时由子元素 about/resource 挂边——v1 简化：仅 typeof 隐式 bnode 挂边）。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};

pub struct RdfaParser;

/// RDF 命名空间
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

impl RdfParser for RdfaParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let mut out = Vec::new();
        scan(&text, &mut out);
        Box::new(out.into_iter())
    }
    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::RdfA
    }
}

/// 上下文帧：随元素栈压/弹，传递 subject/vocab/prefix/lang/base
#[derive(Clone, Default)]
struct Ctx {
    subject: Option<Term>, // 当前主语（about/resource/父元素继承）
    vocab: Option<String>,
    prefixes: Vec<(String, String)>,
    lang: Option<String>,
    base: Option<String>,
}

/// 扫描器产出的标签结构
struct Tag {
    name: String,
    attrs: Vec<(String, String)>,
    closing: bool,
    self_closing: bool,
}

/// 轻量标签扫描：跳过 `<!doctype>`/注释/`<?pi?>`；script/style 原文跳过；标签名大小写不敏感
fn scan(text: &str, out: &mut Vec<Result<Quad, RdfError>>) {
    let mut stack: Vec<Ctx> = vec![Ctx::default()];
    let mut bnode_seq = 0u64;
    // 批 T ADR-T5：文档级 bnode 会话序号（跨次解析标签不相交）
    let bnode_session = super::next_bnode_session();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if text[i..].starts_with("<!--") {
            i = text[i..]
                .find("-->")
                .map(|e| i + e + 3)
                .unwrap_or(text.len());
            continue;
        }
        if text[i..].starts_with("<!") || text[i..].starts_with("<?") {
            i = text[i..].find('>').map(|e| i + e + 1).unwrap_or(text.len());
            continue;
        }
        let end = match text[i..].find('>') {
            Some(e) => i + e,
            None => break,
        };
        let inner = &text[i + 1..end];
        let (tag, text_after) = parse_tag(inner, text, end + 1);
        // script/style 原文跳过（容错：全小写搜索最近闭合标签）
        // 修复批 C T6 审查 A：必须从当前位置 i 起搜——原 text.to_lowercase().find(&close)
        // 从文档开头搜 </script>/</style>，第二个 script 块仍命中第一个 </script>，
        // i 设回已处理位置 → 无限循环。改为 text[i..] 起搜，保证单调前进。
        if !tag.closing && matches!(tag.name.as_str(), "script" | "style") {
            let close = format!("</{}>", tag.name);
            i = text[i..]
                .to_lowercase()
                .find(&close)
                .map(|p| i + p + close.len())
                .unwrap_or(text.len());
            continue;
        }
        if tag.closing {
            // 弹栈至匹配层（容错：不匹配也弹一层）
            if stack.len() > 1 {
                stack.pop();
            }
        } else {
            let parent = stack.last().cloned().unwrap_or_default();
            let mut ctx = parent.clone();
            let get = |k: &str| {
                tag.attrs
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(k))
                    .map(|(_, v)| v.clone())
            };
            if let Some(v) = get("vocab") {
                ctx.vocab = Some(v);
            }
            if let Some(p) = get("prefix") {
                for pair in p.split_whitespace().collect::<Vec<_>>().chunks(2) {
                    if pair.len() == 2 {
                        ctx.prefixes.push((
                            pair[0].trim_end_matches(':').to_string(),
                            pair[1].to_string(),
                        ));
                    }
                }
            }
            if let Some(l) = get("lang").or_else(|| get("xml:lang")) {
                ctx.lang = Some(l);
            }
            if let Some(b) = get("xml:base") {
                ctx.base = Some(b);
            }
            if get("inlist").is_some() {
                // 决策 D3 裁剪：@inlist 忽略该元素的 RDFa 语义（不产出，仅维持栈结构）
                if !tag.self_closing {
                    stack.push(ctx);
                }
                i = end + 1;
                continue;
            }
            // 新主语确定（RDFa 1.1 §7.5）：
            // - @about 恒为新主语；
            // - 无 @rel/@rev 时，@resource/@href/@src 亦可作新主语（用于 property 字面量挂边）；
            // - 有 @rel/@rev 时，@resource/@href/@src 留作 §7.6 的对象，主语回退到父级；
            // - 其余回退父级主语。
            // 设计稿将 @resource/@href/@src 无条件纳入主语候选，与 @rel/@rev 对象确定冲突
            // （<a rel resource> 会把 resource 既当主语又当对象，产出自环三元组），此处按
            // RDFa 1.1 处理模型修正（偏差登记）。
            let has_rel = get("rel").is_some() || get("rev").is_some();
            let mut subject = get("about")
                .map(|a| Term::NamedNode(NamedNode::new(resolve(&ctx, &a))))
                .or_else(|| {
                    if !has_rel {
                        get("resource").map(|r| Term::NamedNode(NamedNode::new(resolve(&ctx, &r))))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    if !has_rel {
                        get("href").map(|h| Term::NamedNode(NamedNode::new(resolve(&ctx, &h))))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    if !has_rel {
                        get("src").map(|s| Term::NamedNode(NamedNode::new(resolve(&ctx, &s))))
                    } else {
                        None
                    }
                })
                .or_else(|| parent.subject.clone());
            // typeof 挂 rdf:type；无 about 时 typeof 隐含新 bnode 主语（并尝试由父 rel/property 挂边）
            if let Some(t) = get("typeof") {
                if get("about").is_none() {
                    bnode_seq += 1;
                    let b = Term::BlankNode(super::scope_bnode_label(
                        bnode_session,
                        &format!("rdfa{bnode_seq}"),
                    ));
                    if let Some(psubj) = &parent.subject {
                        if let Some(rel) = get("rel").or_else(|| get("property")) {
                            out.push(Ok(Quad {
                                g: None,
                                s: psubj.clone(),
                                p: NamedNode::new(curie(&ctx, &rel).unwrap_or_default()),
                                o: b.clone(),
                            }));
                        }
                    }
                    subject = Some(b);
                }
                for ty in t.split_whitespace() {
                    if let (Some(s), Ok(iri)) = (&subject, curie(&ctx, ty)) {
                        out.push(Ok(Quad {
                            g: None,
                            s: s.clone(),
                            p: NamedNode::new(format!("{RDF}type")),
                            o: Term::NamedNode(NamedNode::new(iri)),
                        }));
                    }
                }
            }
            // property：content 优先，否则元素文本（P1 只取 content——纯文本属性值的完整文本提取
            // 列入已知偏差，roundtrip 序列化器对齐用 content，套件豁免）
            if let Some(prop) = get("property") {
                if let (Some(s), Ok(p)) = (&subject, curie(&ctx, &prop)) {
                    let dt = get("datatype")
                        .and_then(|d| curie(&ctx, &d).ok())
                        .map(NamedNode::new);
                    // #债36：xsd:string 摄入归一为 simple literal（RDF 1.1 §3.3）
                    let dt = crate::term::normalize_datatype(dt);
                    let lex = get("content").unwrap_or_else(|| text_after.trim().to_string());
                    if !lex.is_empty() {
                        out.push(Ok(Quad {
                            g: None,
                            s: s.clone(),
                            p: NamedNode::new(p),
                            o: Term::Literal(Literal {
                                lexical: lex,
                                datatype: dt,
                                lang: ctx.lang.clone(),

                                dir: None,
                            }),
                        }));
                    }
                }
            }
            // rel/rev：resource/href/src 为宾语（rev 反向）
            for (attr, reverse) in [("rel", false), ("rev", true)] {
                if let Some(rel) = get(attr) {
                    let obj = get("resource")
                        .or_else(|| get("href"))
                        .or_else(|| get("src"))
                        .map(|r| Term::NamedNode(NamedNode::new(resolve(&ctx, &r))));
                    if let (Some(s), Ok(p), Some(o)) = (&subject, curie(&ctx, &rel), obj) {
                        let (s, o) = if reverse {
                            (o, s.clone())
                        } else {
                            (s.clone(), o)
                        };
                        out.push(Ok(Quad {
                            g: None,
                            s,
                            p: NamedNode::new(p),
                            o,
                        }));
                    }
                }
            }
            ctx.subject = subject;
            if !tag.self_closing {
                stack.push(ctx);
            }
        }
        i = end + 1;
    }
}

/// 解析标签内部文本：name + 属性表 + 自闭合/闭合标志 + 标签后文本引用
///
/// 属性：`key="v"` | `key='v'` | `key=v`；
/// 值内含空格（如 `prefix="a: u b: v"`）——合并后续 token 直到引号闭合。
/// 属性值反转义：修复批 C T6 审查 B——原 parse_tag 不反转义（豁免），而序列化器 esc() 把
/// &→&amp;、"→&quot;、<→&lt;，导致含 &<" 的 IRI/字面量 roundtrip 后变实体原文失真。
/// 此处对属性值做最小反转义（&amp;→&、&quot;→"、&lt;→<、&gt;→>、&apos;→'），
/// 与序列化器 esc() 对称。数值/命名实体（&#...;）不在最小集内则保留原文（登记偏差）。
/// 元素文本 `<span>...</span>` 内实体本轮仍豁免——序列化器一律用 content 属性规避文本
/// 提取，注释维持豁免登记。
fn parse_tag<'a>(inner: &'a str, full: &'a str, after: usize) -> (Tag, &'a str) {
    let closing = inner.starts_with('/');
    let self_closing = inner.ends_with('/');
    let body = inner.trim_matches('/');
    let mut name = String::new();
    let mut chars = body.chars();
    for c in chars.by_ref() {
        if c.is_whitespace() {
            break;
        }
        name.push(c.to_ascii_lowercase());
    }
    let rest: String = chars.collect();
    let mut attrs = Vec::new();
    let mut it = rest.split_whitespace();
    while let Some(tok) = it.next() {
        if let Some((k, v)) = tok.split_once('=') {
            let v = v.trim_matches('"').trim_matches('\'');
            let mut val = v.to_string();
            // 值内含空格（左引号未闭合）——合并后续 token 直到右引号
            if tok.matches('"').count() == 1 {
                for nxt in it.by_ref() {
                    let done = nxt.contains('"');
                    val.push(' ');
                    val.push_str(nxt.trim_end_matches('"'));
                    if done {
                        break;
                    }
                }
            }
            // 属性值最小实体反转义（与序列化器 esc() 对称，保 roundtrip 同构）
            val = unescape_minimal(&val);
            attrs.push((k.to_string(), val));
        }
    }
    let text_after = if matches!(name.as_str(), "script" | "style") {
        ""
    } else {
        &full[after..]
    };
    (
        Tag {
            name,
            attrs,
            closing,
            self_closing,
        },
        text_after,
    )
}

/// 属性值最小实体反转义（批 C T6 审查 B）
///
/// 与序列化器 `esc()` 对称：仅反转义 `&amp; &quot; &lt; &gt; &apos;` 五个 XML 预定义实体。
/// 数值字符引用（`&#NN;` / `&#xHH;`）与其它命名实体（如 `&nbsp;`）不在最小集内，保留原文
/// （登记偏差：序列化器 esc() 也不会产生这些，故不影响 roundtrip 同构）。
/// 扫描到 `&` 后取到 `;`，命中替换表则替换，否则原样保留 `&`。按字节切片定位（实体名均为
/// ASCII），输出按字符追加以正确保留多字节 UTF-8。
fn unescape_minimal(s: &str) -> String {
    const TABLE: &[(&str, &str)] = &[
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&apos;", "'"),
    ];
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            // 非 & 的多字节 UTF-8 起始字节——按完整字符追加
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // 取到下一个 `;`（同一实体引用），未闭合则原样保留 &
        match s[i..].find(';') {
            None => {
                out.push('&');
                i += 1;
            }
            Some(off) => {
                let ent = &s[i..=i + off];
                if let Some((_, r)) = TABLE.iter().find(|(e, _)| *e == ent) {
                    out.push_str(r);
                    i += off + 1;
                } else {
                    out.push('&');
                    i += 1;
                }
            }
        }
    }
    out
}

/// CURIE / 术语展开：绝对 IRI 原样；`prefix:local` 查声明或内置 xsd/rdf；无前缀走 vocab
fn curie(ctx: &Ctx, s: &str) -> Result<String, RdfError> {
    if s.contains("://") || s.starts_with("urn:") {
        return Ok(s.to_string());
    }
    if let Some((p, l)) = s.split_once(':') {
        if let Some((_, base)) = ctx.prefixes.iter().rev().find(|(n, _)| n == p) {
            return Ok(format!("{base}{l}"));
        }
        if p == "xsd" {
            return Ok(format!("http://www.w3.org/2001/XMLSchema#{l}"));
        }
        if p == "rdf" {
            return Ok(format!("{RDF}{l}"));
        }
    }
    match &ctx.vocab {
        Some(v) => Ok(format!("{v}{s}")),
        None => Err(RdfError::Parse {
            line: 0,
            col: 0,
            kind: format!("cannot expand: {s}"),
        }),
    }
}

/// 相对 IRI 解析：绝对形式（`scheme://` 或 `urn:`）原样；否则拼 xml:base（无 base 原样保留）
fn resolve(ctx: &Ctx, iri: &str) -> String {
    if iri.contains("://") || iri.starts_with("urn:") {
        iri.to_string()
    } else {
        format!("{}{iri}", ctx.base.clone().unwrap_or_default())
    }
}
