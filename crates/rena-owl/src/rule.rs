//! Datalog 规则 AST（ADR-G4）：OWL RL 78 条与自定义规则的统一内部表示。
//! body 顺序即绑定顺序：Builtin/Neg 的输入变量须由前面的正原子绑定（validate_rule 强制）。

use crate::error::ReasonerError;
use rena_rdf::term::{Literal, NamedNode, Term};
use std::collections::HashSet;

/// rdf/rdfs/owl/xsd 词汇常量（零新依赖：const &str + 按需构造 NamedNode）
pub mod vocab {
    use rena_rdf::term::NamedNode;

    pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    pub const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
    pub const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
    pub const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

    pub const RDFS_SUBCLASSOF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
    pub const RDFS_SUBPROPERTYOF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
    pub const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
    pub const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
    pub const RDFS_DATATYPE: &str = "http://www.w3.org/2000/01/rdf-schema#Datatype";
    pub const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
    pub const RDFS_COMMENT: &str = "http://www.w3.org/2000/01/rdf-schema#comment";
    pub const RDFS_SEEALSO: &str = "http://www.w3.org/2000/01/rdf-schema#seeAlso";
    pub const RDFS_ISDEFINEDBY: &str = "http://www.w3.org/2000/01/rdf-schema#isDefinedBy";

    pub const OWL_SAMEAS: &str = "http://www.w3.org/2002/07/owl#sameAs";
    pub const OWL_DIFFERENTFROM: &str = "http://www.w3.org/2002/07/owl#differentFrom";
    pub const OWL_THING: &str = "http://www.w3.org/2002/07/owl#Thing";
    pub const OWL_NOTHING: &str = "http://www.w3.org/2002/07/owl#Nothing";
    pub const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
    pub const OWL_OBJECTPROPERTY: &str = "http://www.w3.org/2002/07/owl#ObjectProperty";
    pub const OWL_DATATYPEPROPERTY: &str = "http://www.w3.org/2002/07/owl#DatatypeProperty";
    pub const OWL_ANNOTATIONPROPERTY: &str = "http://www.w3.org/2002/07/owl#AnnotationProperty";
    pub const OWL_TRANSITIVEPROPERTY: &str = "http://www.w3.org/2002/07/owl#TransitiveProperty";
    pub const OWL_SYMMETRICPROPERTY: &str = "http://www.w3.org/2002/07/owl#SymmetricProperty";
    pub const OWL_ASYMMETRICPROPERTY: &str = "http://www.w3.org/2002/07/owl#AsymmetricProperty";
    pub const OWL_FUNCTIONALPROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
    pub const OWL_INVERSEFUNCTIONALPROPERTY: &str =
        "http://www.w3.org/2002/07/owl#InverseFunctionalProperty";
    pub const OWL_IRREFLEXIVEPROPERTY: &str = "http://www.w3.org/2002/07/owl#IrreflexiveProperty";
    pub const OWL_INVERSEOF: &str = "http://www.w3.org/2002/07/owl#inverseOf";
    pub const OWL_EQUIVALENTCLASS: &str = "http://www.w3.org/2002/07/owl#equivalentClass";
    pub const OWL_EQUIVALENTPROPERTY: &str = "http://www.w3.org/2002/07/owl#equivalentProperty";
    pub const OWL_DISJOINTWITH: &str = "http://www.w3.org/2002/07/owl#disjointWith";
    pub const OWL_COMPLEMENTOF: &str = "http://www.w3.org/2002/07/owl#complementOf";
    pub const OWL_INTERSECTIONOF: &str = "http://www.w3.org/2002/07/owl#intersectionOf";
    pub const OWL_UNIONOF: &str = "http://www.w3.org/2002/07/owl#unionOf";
    pub const OWL_ONEOF: &str = "http://www.w3.org/2002/07/owl#oneOf";
    pub const OWL_SOMEVALUESFROM: &str = "http://www.w3.org/2002/07/owl#someValuesFrom";
    pub const OWL_ALLVALUESFROM: &str = "http://www.w3.org/2002/07/owl#allValuesFrom";
    pub const OWL_HASVALUE: &str = "http://www.w3.org/2002/07/owl#hasValue";
    pub const OWL_ONPROPERTY: &str = "http://www.w3.org/2002/07/owl#onProperty";
    pub const OWL_ONCLASS: &str = "http://www.w3.org/2002/07/owl#onClass";
    pub const OWL_MAXCARDINALITY: &str = "http://www.w3.org/2002/07/owl#maxCardinality";
    pub const OWL_MAXQUALIFIEDCARDINALITY: &str =
        "http://www.w3.org/2002/07/owl#maxQualifiedCardinality";
    pub const OWL_PROPERTYCHAINAXIOM: &str = "http://www.w3.org/2002/07/owl#propertyChainAxiom";
    pub const OWL_HASKEY: &str = "http://www.w3.org/2002/07/owl#hasKey";
    pub const OWL_MEMBERS: &str = "http://www.w3.org/2002/07/owl#members";
    pub const OWL_DISTINCTMEMBERS: &str = "http://www.w3.org/2002/07/owl#distinctMembers";
    pub const OWL_SOURCEINDIVIDUAL: &str = "http://www.w3.org/2002/07/owl#sourceIndividual";
    pub const OWL_ASSERTIONPROPERTY: &str = "http://www.w3.org/2002/07/owl#assertionProperty";
    pub const OWL_TARGETINDIVIDUAL: &str = "http://www.w3.org/2002/07/owl#targetIndividual";
    pub const OWL_TARGETVALUE: &str = "http://www.w3.org/2002/07/owl#targetValue";
    pub const OWL_PROPERTYDISJOINTWITH: &str = "http://www.w3.org/2002/07/owl#propertyDisjointWith";
    pub const OWL_ALLDIFFERENT: &str = "http://www.w3.org/2002/07/owl#AllDifferent";
    pub const OWL_ALLDISJOINTCLASSES: &str = "http://www.w3.org/2002/07/owl#AllDisjointClasses";
    pub const OWL_ALLDISJOINTPROPERTIES: &str =
        "http://www.w3.org/2002/07/owl#AllDisjointProperties";
    pub const OWL_DEPRECATED: &str = "http://www.w3.org/2002/07/owl#deprecated";
    pub const OWL_VERSIONINFO: &str = "http://www.w3.org/2002/07/owl#versionInfo";
    pub const OWL_PRIORVERSION: &str = "http://www.w3.org/2002/07/owl#priorVersion";
    pub const OWL_BACKWARDCOMPATIBLEWITH: &str =
        "http://www.w3.org/2002/07/owl#backwardCompatibleWith";
    pub const OWL_INCOMPATIBLEWITH: &str = "http://www.w3.org/2002/07/owl#incompatibleWith";

    pub const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
    pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
    pub const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
    pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
    pub const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
    pub const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";
    pub const XSD_NONNEGATIVEINTEGER: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";

    /// 受支持 datatype（批 T ADR-T2，Debt #16④ 清偿——OWL 2 Profiles §4.1
    /// Table 8 全集 19 + RDF 1.1 字面量二型〔rdf:langString/rdf:PlainLiteral〕
    /// + xsd 派生整数 12 型 = 33；v1 19 子集裁剪面关闭）。
    ///
    /// 值空间/良型判定单源 = `engine::literal_value`（数值面委托 rena-rdf
    /// value_cmp 四层+有理塔，dateTime 面委托 rena-rdf datetime）。
    pub const SUPPORTED_DATATYPES: [&str; 33] = [
        XSD_STRING,
        XSD_BOOLEAN,
        XSD_DECIMAL,
        XSD_INTEGER,
        XSD_DOUBLE,
        XSD_FLOAT,
        "http://www.w3.org/2001/XMLSchema#int",
        "http://www.w3.org/2001/XMLSchema#long",
        "http://www.w3.org/2001/XMLSchema#short",
        "http://www.w3.org/2001/XMLSchema#byte",
        "http://www.w3.org/2001/XMLSchema#unsignedLong",
        "http://www.w3.org/2001/XMLSchema#unsignedInt",
        "http://www.w3.org/2001/XMLSchema#unsignedShort",
        "http://www.w3.org/2001/XMLSchema#unsignedByte",
        "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
        "http://www.w3.org/2001/XMLSchema#nonPositiveInteger",
        "http://www.w3.org/2001/XMLSchema#positiveInteger",
        "http://www.w3.org/2001/XMLSchema#negativeInteger",
        "http://www.w3.org/2001/XMLSchema#dateTime",
        // ===== 批 T 扩面（Debt #16④：Table 8 全集 + RDF 1.1 字面量二型）=====
        "http://www.w3.org/2001/XMLSchema#dateTimeStamp",
        "http://www.w3.org/2001/XMLSchema#normalizedString",
        "http://www.w3.org/2001/XMLSchema#token",
        "http://www.w3.org/2001/XMLSchema#language",
        "http://www.w3.org/2001/XMLSchema#Name",
        "http://www.w3.org/2001/XMLSchema#NCName",
        "http://www.w3.org/2001/XMLSchema#NMTOKEN",
        "http://www.w3.org/2001/XMLSchema#hexBinary",
        "http://www.w3.org/2001/XMLSchema#base64Binary",
        "http://www.w3.org/2001/XMLSchema#anyURI",
        "http://www.w3.org/2002/07/owl#real",
        "http://www.w3.org/2002/07/owl#rational",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#PlainLiteral",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString",
    ];

    /// OWL 2 RL 内建标注属性（prp-ap 空体规则对象，规范 Table 5 注 + ADR-G1 取证 3）
    pub const BUILTIN_ANNOTATION_PROPERTIES: [&str; 9] = [
        RDFS_LABEL,
        RDFS_COMMENT,
        RDFS_SEEALSO,
        RDFS_ISDEFINEDBY,
        OWL_DEPRECATED,
        OWL_VERSIONINFO,
        OWL_PRIORVERSION,
        OWL_BACKWARDCOMPATIBLEWITH,
        OWL_INCOMPATIBLEWITH,
    ];

    pub fn nn(iri: &str) -> NamedNode {
        NamedNode::new(iri)
    }
}

/// 规则项：变量（'static 名）或常量（IRI/字面量）
#[derive(Debug, Clone, PartialEq)]
pub enum RuleTerm {
    Var(&'static str),
    Const(Term),
}

/// 三元组原子（三位均可变量/常量；p 位 Const 仅接受 NamedNode——构造侧约定）
#[derive(Debug, Clone, PartialEq)]
pub struct TripleAtom {
    pub s: RuleTerm,
    pub p: RuleTerm,
    pub o: RuleTerm,
}

/// dt-* 字面量良型判定方向（ADR-G1）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteralCheck {
    /// 词法+值域合法（dt-type2）
    WellTyped,
    /// 词法/值域非法（dt-not-type）
    IllTyped,
}

/// 内建谓词原子（dt 族；ADR-G1/G4）
#[derive(Debug, Clone, PartialEq)]
pub enum BuiltinAtom {
    /// lit 变量绑定为字面量：dt 变量绑定其 datatype IRI，并按 check 判定良型
    LiteralType {
        lit: &'static str,
        dt: &'static str,
        check: LiteralCheck,
    },
    /// 两变量绑定为「规范化数据值相等」的字面量（dt-eq）
    SameValue { a: &'static str, b: &'static str },
    /// 两变量绑定为「规范化数据值不等」的字面量（dt-diff）
    DifferentValue { a: &'static str, b: &'static str },
    /// list 变量绑定为 RDF 列表头：沿 first/rest 链逐成员产出（out 逐员绑定——
    /// 批 T ADR-T3，Debt #17① LIST 任意长度面）。病态列表（环/断链）fail-closed
    /// 不触发（与 list2/list3 特化非匹配同口径）
    ListMembers {
        list: &'static str,
        out: &'static str,
    },
    /// 两变量绑定为「项不等」（pairwise 族 i≠j 守卫——cax-adc/prp-adp 任意长度
    /// 实例的 distinct-pair 语义；同项双现身由 sameAs 通路另行覆盖）
    Distinct { a: &'static str, b: &'static str },
    /// 属性链连通（prp-spo2 任意长度面）：list 绑定为谓词列表 [p1..pn]，
    /// start/end 枚举数据图中经 p1∘…∘pn 连通的 (x, y) 对（恰好 n 步——
    /// 链长由列表定，无不动点循环面；病态列表不触发）
    ChainReach {
        list: &'static str,
        start: &'static str,
        end: &'static str,
    },
    /// 交类全成员满足（cls-int1 任意长度面）：list 绑定为类列表 [c1..cn]，
    /// y 枚举「type 全部 ci」的实例（交集语义；病态列表不触发）
    AllMembersOk { list: &'static str, y: &'static str },
    /// hasKey 全键等值（prp-key 任意长度面）：list 绑定为键属性列表，
    /// x/y 已绑定（宿主先行 type 约束），逐键 ∃z: (x,pi,z)∧(y,pi,z) 全真则过。
    /// 空键列表 = 真空真理（规范 prp-key 零键面逐字）
    KeyMatch {
        list: &'static str,
        x: &'static str,
        y: &'static str,
    },
    /// 批 CE（P2 #9，ADR-CE1）：Skolem 哨兵个体产出——EL 补全规则表具身 RHS
    /// 存在量词的受控 chase 承载。inputs 全部已绑定后，out 绑定为确定性 IRI
    /// `urn:rena:el:skolem:{fnv1a64(seed ‖ 各 input 项串行化)}`——同 seed+同输入
    /// 恒同名（幂等：FactStore 去重吸收重放；两次独立物化同名可审计）。
    /// 终止性 = MaterializeLimits 配额守卫（循环存在量词 TBox 触发 QuotaExceeded，
    /// fail-closed 不静默截断）。
    Skolem {
        seed: &'static str,
        inputs: &'static [&'static str],
        out: &'static str,
    },
}

/// 体原子：正（open 边）/ 负（closed 边，分层 NAF）/ 内建谓词。
/// Neg 图匹配语义（v1 约定，评审修复轮 M4）：缺席检测的 ground quad 以首正原子匹配图
/// 构造（g = first_g；零正原子规则已被 validate_rule ⑤拒绝）——跨图自定义规则的图语义
/// 约定与 ADR-G2 首正原子图归属一致。
#[derive(Debug, Clone, PartialEq)]
pub enum BodyAtom {
    Pos(TripleAtom),
    Neg(TripleAtom),
    Builtin(BuiltinAtom),
}

/// 规则头：Horn 合取头 / 冲突检测头（ADR-G1：false 头部 → owl:Nothing 实例化）
#[derive(Debug, Clone, PartialEq)]
pub enum RuleHead {
    Triples(Vec<TripleAtom>),
    /// 派生 T(focus, rdf:type, owl:Nothing)；focus 须为体绑定变量
    Conflict {
        focus: &'static str,
    },
}

/// 编译期规则（双标识：id = 内部实例 ID 含 LIST 特化后缀；spec_id = 规范规则 ID，附录 A 锚）
#[derive(Debug, Clone)]
pub struct Rule {
    pub id: &'static str,
    pub spec_id: &'static str,
    pub body: Vec<BodyAtom>,
    pub head: RuleHead,
}

/// RL 规则库配置（ADR-G6：eq-ref/eq-sym 默认惰化可配；fail_on_conflict 见 ADR-G1）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RlConfig {
    pub eq_reflexive: bool,
    pub eq_symmetric: bool,
    pub fail_on_conflict: bool,
}

// —— 构造辅助（规则库可读性）——

pub fn v(name: &'static str) -> RuleTerm {
    RuleTerm::Var(name)
}

pub fn cnn(iri: &str) -> RuleTerm {
    RuleTerm::Const(Term::NamedNode(NamedNode::new(iri)))
}

/// 带 datatype 字面量常量（cls-maxc*/cls-maxqc* 的 "0"/"1"^^xsd:nonNegativeInteger）
pub fn clit(lexical: &str, datatype: &str) -> RuleTerm {
    RuleTerm::Const(Term::Literal(Literal {
        lexical: lexical.to_string(),
        datatype: Some(NamedNode::new(datatype)),
        lang: None,

        dir: None,
    }))
}

pub fn atom(s: RuleTerm, p: RuleTerm, o: RuleTerm) -> TripleAtom {
    TripleAtom { s, p, o }
}

pub fn pos(s: RuleTerm, p: RuleTerm, o: RuleTerm) -> BodyAtom {
    BodyAtom::Pos(atom(s, p, o))
}

pub fn neg(s: RuleTerm, p: RuleTerm, o: RuleTerm) -> BodyAtom {
    BodyAtom::Neg(atom(s, p, o))
}

// —— 安全校验（详设 §3.4.7 well-formedness：head 变量 ⊆ body 变量）——

fn collect_atom_vars(t: &TripleAtom, out: &mut Vec<&'static str>) {
    for rt in [&t.s, &t.p, &t.o] {
        if let RuleTerm::Var(name) = rt {
            out.push(name);
        }
    }
}

/// 注册期安全校验：
/// ①body 顺序即绑定顺序——Builtin 输入变量与 Neg 全部变量须由前面的正原子绑定；
/// ②LiteralType 的 dt 变量视作被该内建绑定（供后续原子/头部使用）；
/// ③Neg 谓语必须 Const（变量谓语缺席检测语义不明，v1 拒绝）；
/// ④head（Triples 全部变量 / Conflict focus）⊆ 已绑定变量（空体规则 ⇒ head 必须 ground）；
/// ⑤非空体且零正原子（全 Neg/Builtin）规则拒绝——无绑定起点、无首正原子定图，
///   半朴素「每规则至少一正原子限 delta」无位可限（与朴素求值静默分叉）；
///   UnsafeRule 显式错误不静默（对齐不变量 8，评审修复轮 I2 方案①）。
pub fn validate_rule(rule: &Rule) -> Result<(), ReasonerError> {
    let unsafe_var = |var: &str| ReasonerError::UnsafeRule {
        rule: rule.id.to_string(),
        var: var.to_string(),
    };
    // ⑤非空体零正原子堵口（全常量 Neg 原子可绕过①的绑定校验，必须先行拒绝）
    if !rule.body.is_empty() && !rule.body.iter().any(|ba| matches!(ba, BodyAtom::Pos(_))) {
        return Err(unsafe_var("<非空体零正原子>"));
    }
    let mut bound: HashSet<&'static str> = HashSet::new();
    for ba in &rule.body {
        match ba {
            BodyAtom::Pos(t) => {
                let mut vs = Vec::new();
                collect_atom_vars(t, &mut vs);
                bound.extend(vs);
            }
            BodyAtom::Neg(t) => {
                if let RuleTerm::Var(name) = &t.p {
                    return Err(unsafe_var(name));
                }
                let mut vs = Vec::new();
                collect_atom_vars(t, &mut vs);
                for name in vs {
                    if !bound.contains(name) {
                        return Err(unsafe_var(name));
                    }
                }
            }
            BodyAtom::Builtin(b) => {
                let inputs: Vec<&'static str> = match b {
                    BuiltinAtom::LiteralType { lit, .. } => vec![*lit],
                    BuiltinAtom::SameValue { a, b } | BuiltinAtom::DifferentValue { a, b } => {
                        vec![*a, *b]
                    }
                    BuiltinAtom::Distinct { a, b } => vec![*a, *b],
                    BuiltinAtom::ListMembers { list, .. } => vec![*list],
                    BuiltinAtom::ChainReach { list, .. } => vec![*list],
                    BuiltinAtom::AllMembersOk { list, .. } => vec![*list],
                    BuiltinAtom::KeyMatch { list, x, y } => vec![*list, *x, *y],
                    BuiltinAtom::Skolem { inputs, .. } => inputs.to_vec(),
                };
                for name in inputs {
                    if !bound.contains(name) {
                        return Err(unsafe_var(name));
                    }
                }
                match b {
                    BuiltinAtom::LiteralType { dt, .. } => {
                        bound.insert(*dt);
                    }
                    BuiltinAtom::ListMembers { out, .. } => {
                        bound.insert(*out);
                    }
                    BuiltinAtom::ChainReach { start, end, .. } => {
                        bound.insert(*start);
                        bound.insert(*end);
                    }
                    BuiltinAtom::AllMembersOk { y, .. } => {
                        bound.insert(*y);
                    }
                    BuiltinAtom::Skolem { out, .. } => {
                        bound.insert(*out);
                    }
                    _ => {}
                }
            }
        }
    }
    match &rule.head {
        RuleHead::Triples(atoms) => {
            for t in atoms {
                let mut vs = Vec::new();
                collect_atom_vars(t, &mut vs);
                for name in vs {
                    if !bound.contains(name) {
                        return Err(unsafe_var(name));
                    }
                }
            }
        }
        RuleHead::Conflict { focus } => {
            if !bound.contains(focus) {
                return Err(unsafe_var(focus));
            }
        }
    }
    Ok(())
}
