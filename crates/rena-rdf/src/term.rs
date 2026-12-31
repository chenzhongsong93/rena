//! RDF 逻辑数据模型（红线 1：永远三元组/四元组）

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NamedNode(pub String);

impl NamedNode {
    pub fn new(iri: impl Into<String>) -> Self {
        Self(iri.into())
    }
}

/// 字面量基方向（RDF 1.2 base direction；词法 `@en--ltr` 的 `--` 后缀）。
/// 小写规范形唯一（RDF 1.2 §3 规范形式约束；大写/未知值在摄入边界即拒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BaseDir {
    Ltr,
    Rtl,
}

impl BaseDir {
    /// 规范小写形态（序列化/结果 JSON `its:dir` 用）
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ltr => "ltr",
            Self::Rtl => "rtl",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Literal {
    pub lexical: String,
    pub datatype: Option<NamedNode>,
    pub lang: Option<String>,
    /// RDF 1.2 base direction（批 P / ADR-P1）：置位时 datatype 语义为 rdf:dirLangString
    /// （与 lang 置位时 datatype 恒 None 的既有内部模型一致——呈现层计算 DATATYPE）
    pub dir: Option<BaseDir>,
}

/// xsd:string IRI。RDF 1.1 §3.3：plain literal 即 xsd:string 类型字面量的简写——
/// 二者是同一 term（Jena 内部统一为 simple literal，无 datatype 字段）。
pub const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

/// datatype canonical 归一（#债36，P1-I T3 补丁轮）：xsd:string → None
/// （simple literal 为 canonical 形态）。摄入边界（rena-rdf 全部解析器）与查询边界
/// （rena-sparql parse_literal）统一经此归一——双侧 canonical 后 derived
/// PartialEq/Ord/Hash 直接成立，EncodedTerm 编码在归一后进行，hash 一致性自动成立。
pub fn normalize_datatype(datatype: Option<NamedNode>) -> Option<NamedNode> {
    match datatype {
        Some(d) if d.0 == XSD_STRING => None,
        other => other,
    }
}

impl Literal {
    /// 原地归一（#债36）：datatype 为 xsd:string 时置 None，其余原样。
    pub fn canonicalize(&mut self) {
        self.datatype = normalize_datatype(self.datatype.take());
    }
}

/// rdf:dirLangString IRI（RDF 1.2；呈现层 DATATYPE 计算用——内部模型 dir 置位时
/// datatype 字段恒 None，与 langString 同构）
pub const RDF_DIR_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString";
/// rdf:langString IRI（呈现层 DATATYPE 计算用）
pub const RDF_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";

/// 语言标签的 dir 后缀拆分（RDF 1.2 LANG_DIR：`'@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*
/// ('--' [a-zA-Z]+)?`，批 P / ADR-P1 摄入边界统一归一点）。
///
/// - 无 `--` → `(tag, None)` 原样；
/// - 恰好一个 `--` 且后缀为小写 `ltr`/`rtl` → `(基语言, Some(dir))`；
/// - 其余含 `--` 形态（未知方向/大写/多空 `--`/空后缀）→ Err——摄入边界报 Parse
///   错误（ntriples-langdir-bad-1/2 与 langdir-literal-invalid 语义锚：方向值非法
///   精确拒绝，不静默并入 lang）。
///
/// 调用方须先完成 1.1 层 lang tag 词法校验（本函数不做 BCP47 长度校验——
/// 子标签 ≤8 良构性由 1.2 词法臂承担）。
pub fn split_lang_dir(tag: &str) -> Result<(String, Option<BaseDir>), String> {
    let Some(idx) = tag.find("--") else {
        return Ok((tag.to_string(), None));
    };
    let base = &tag[..idx];
    let suffix = &tag[idx + 2..];
    if base.is_empty() || suffix.contains('-') {
        return Err(format!("bad dir lang tag: @{tag}"));
    }
    match suffix {
        "ltr" => Ok((base.to_string(), Some(BaseDir::Ltr))),
        "rtl" => Ok((base.to_string(), Some(BaseDir::Rtl))),
        _ => Err(format!(
            "bad base direction in lang tag: @{tag} (expect ltr|rtl)"
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Term {
    NamedNode(NamedNode),
    BlankNode(String),
    Literal(Literal),
    /// RDF 1.2 quoted triple【v1 类型预留：解析/序列化通路，存储编码 v2 启用】
    Triple(std::sync::Arc<crate::triple_term::TripleTerm>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Quad {
    pub g: Option<NamedNode>, // None = 默认图
    pub s: Term,
    pub p: NamedNode,
    pub o: Term,
}

impl Quad {
    pub fn triple(s: Term, p: NamedNode, o: Term) -> Self {
        Self { g: None, s, p, o }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::{make_term_id, TermDictionary};
    use crate::encoded::{tenant_salt, EncodedTerm};

    fn lookup(s: &'static str) -> impl Fn(u128) -> Option<String> {
        move |_h| Some(s.to_string())
    }

    // 覆盖:批 P T1（ADR-P1）——split_lang_dir 摄入归一：无 `--` 原样 / 合法 dir 拆分 /
    // 非法方向精确拒绝（ntriples-langdir-bad-1/2 + langdir-literal-invalid 语义锚）
    #[test]
    fn split_lang_dir_canonical() {
        assert_eq!(split_lang_dir("en").unwrap(), ("en".into(), None));
        assert_eq!(split_lang_dir("zh-Hans").unwrap(), ("zh-Hans".into(), None));
        assert_eq!(
            split_lang_dir("en--ltr").unwrap(),
            ("en".into(), Some(BaseDir::Ltr))
        );
        assert_eq!(
            split_lang_dir("ar--rtl").unwrap(),
            ("ar".into(), Some(BaseDir::Rtl))
        );
        // 多子标签基语言保留
        assert_eq!(
            split_lang_dir("zh-Hans-CN--ltr").unwrap(),
            ("zh-Hans-CN".into(), Some(BaseDir::Ltr))
        );
        // 非法面：未知方向 / 大写 / 空基 / 多空 `--` / 空后缀——全 Err 精确拒绝
        for bad in ["en--foo", "en--LTR", "--ltr", "en--ltr--rtl", "en--"] {
            assert!(split_lang_dir(bad).is_err(), "@{bad} 应拒绝");
        }
    }

    // 覆盖:批 P T1（ADR-P1）——dir 参与派生判等（dir 异 = 异 term，RDF 1.2 Concepts）
    #[test]
    fn literal_dir_equality_semantics() {
        let a = Literal {
            lexical: "x".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: Some(BaseDir::Ltr),
        };
        let b = Literal {
            lexical: "x".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        };
        assert_ne!(a, b, "dir 置位与缺席是不同 term");
    }

    // 覆盖:系统架构§5.2 rena-rdf RDF-011
    #[test]
    fn encoded_term_roundtrip_named_node() {
        let nn = NamedNode::new("http://example.org/裴澈");
        let enc = EncodedTerm::from(&Term::NamedNode(nn.clone()));
        assert_eq!(std::mem::size_of::<EncodedTerm>(), 40);
        let back = enc.to_term(|_h| Some("http://example.org/裴澈".to_string()));
        assert_eq!(back, Term::NamedNode(nn));
    }

    // 覆盖:RDF-012 BlankNode roundtrip
    #[test]
    fn encoded_term_roundtrip_blank_node() {
        let enc = EncodedTerm::from(&Term::BlankNode("_:b0".to_string()));
        let back = enc.to_term(lookup("_:b0"));
        assert_eq!(back, Term::BlankNode("_:b0".to_string()));
    }

    // 覆盖:RDF-013 小字面量内联 roundtrip
    #[test]
    fn encoded_term_inline_literal_roundtrip() {
        let lit = Literal {
            lexical: "裴澈".to_string(),
            datatype: None,
            lang: None,

            dir: None,
        };
        let enc = EncodedTerm::from(&Term::Literal(lit.clone()));
        let back = enc.to_term(|_h| None);
        assert_eq!(back, Term::Literal(lit));
    }

    // 覆盖:RDF-014 大字面量外置 hash roundtrip（批 Q2：strings 表存描述子帧——
    // lookup 侧供帧文本，解码帧解析还原）
    #[test]
    fn encoded_term_hash_literal_roundtrip() {
        let long = "a".repeat(64);
        let enc = EncodedTerm::from(&Term::Literal(Literal {
            lexical: long.clone(),
            datatype: None,
            lang: None,

            dir: None,
        }));
        let framed = crate::encoded::frame_text(&Term::Literal(Literal {
            lexical: long.clone(),
            datatype: None,
            lang: None,

            dir: None,
        }));
        let back = enc.to_term(move |_h| Some(framed.clone()));
        match back {
            Term::Literal(l) => assert_eq!(l.lexical, "a".repeat(64)),
            t => panic!("expected literal, got {t:?}"),
        }
    }

    // 覆盖:RDF-019 StrHash 跨租户防碰撞（同 term 不同 salt 编码不同）
    #[test]
    fn str_hash_tenant_salt_differs() {
        let t = Term::NamedNode(NamedNode::new("http://example.org/s"));
        let a = EncodedTerm::encode(&t, &tenant_salt(1)).unwrap();
        let b = EncodedTerm::encode(&t, &tenant_salt(2)).unwrap();
        assert_ne!(a, b);
    }

    // 覆盖:RDF-020 同 tenant 同 term 哈希稳定
    #[test]
    fn str_hash_stable_same_tenant() {
        let t = Term::NamedNode(NamedNode::new("http://example.org/s"));
        assert_eq!(
            EncodedTerm::encode(&t, &tenant_salt(7)).unwrap(),
            EncodedTerm::encode(&t, &tenant_salt(7)).unwrap()
        );
    }

    // 覆盖:RDF-025 字典双向映射一致
    #[test]
    fn dict_encode_decode_roundtrip() {
        let mut dict = TermDictionary::new();
        let enc = EncodedTerm::from(&Term::NamedNode(NamedNode::new("http://example.org/s")));
        let id = dict.encode(&enc);
        assert_eq!(dict.decode(id), Some(&enc));
    }

    // 覆盖:RDF-026 重复插入幂等（同 term 同 id）
    #[test]
    fn dict_encode_idempotent() {
        let mut dict = TermDictionary::new();
        let enc = EncodedTerm::from(&Term::BlankNode("_:b1".to_string()));
        let id1 = dict.encode(&enc);
        let id2 = dict.encode(&enc);
        assert_eq!(id1, id2);
    }

    // 覆盖:RDF-027 TermId 位布局（63..61 type / 60..32 generation / 31..0 ordinal）
    #[test]
    fn term_id_bit_layout() {
        let id = make_term_id(5, 0x0123_4567, 0x89AB_CDEF);
        assert_eq!(id >> 61, 5);
        assert_eq!((id >> 32) & 0x1FFF_FFFF, 0x0123_4567);
        assert_eq!(id & 0xFFFF_FFFF, 0x89AB_CDEF);
    }

    // 覆盖:RDF-030 EncodedTerm 40B 定长布局断言
    #[test]
    fn encoded_term_size_is_40_bytes() {
        assert_eq!(std::mem::size_of::<EncodedTerm>(), 40);
        assert_eq!(std::mem::align_of::<EncodedTerm>(), 1);
    }

    // 覆盖:#债36 Literal::canonicalize——xsd:string 归一 None；其他 datatype 与 lang 不动
    #[test]
    fn literal_canonicalize_xsd_string_to_none() {
        let mut l = Literal {
            lexical: "foo".into(),
            datatype: Some(NamedNode::new(XSD_STRING)),
            lang: None,

            dir: None,
        };
        l.canonicalize();
        assert_eq!(l.datatype, None, "xsd:string 应归一为 simple literal");
        // 非 xsd:string datatype 保持
        let mut i = Literal {
            lexical: "42".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,

            dir: None,
        };
        i.canonicalize();
        assert!(i.datatype.is_some(), "xsd:integer 不受归一影响");
        // lang 字面量（datatype 恒 None）幂等
        let mut zh = Literal {
            lexical: "裴澈".into(),
            datatype: None,
            lang: Some("zh".into()),

            dir: None,
        };
        zh.canonicalize();
        assert_eq!(zh.lang.as_deref(), Some("zh"));
        assert_eq!(zh.datatype, None);
    }
}
