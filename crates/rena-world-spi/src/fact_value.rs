use serde::{Deserialize, Serialize};

/// RDF 1.2 `Term::Triple` 在世界层允许的最大嵌套深度（`T-03` 防栈溢出护栏）。
pub const MAX_FACT_TERM_DEPTH: usize = 16;

/// RDF 1.2 被引用三元组在世界层的确定性可序列化表示（零 debug 字符串压扁）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FactTripleTerm {
    pub s: Box<FactValue>,
    pub p: String,
    pub o: Box<FactValue>,
}

/// Deterministic serializable RDF object representation preserving NamedNode, Literal datatype/dir,
/// and RDF 1.2 nested `TripleTerm`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FactValue {
    Iri(String),
    Bnode(String),
    Literal {
        lexical: String,
        datatype: Option<String>,
        lang: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    Triple {
        triple_term: Box<FactTripleTerm>,
    },
}

impl FactValue {
    pub fn try_from_term(t: &rena_rdf::term::Term) -> crate::error::SpiResult<Self> {
        Self::try_from_term_depth(t, 0)
    }

    fn try_from_term_depth(
        t: &rena_rdf::term::Term,
        depth: usize,
    ) -> crate::error::SpiResult<Self> {
        if depth > MAX_FACT_TERM_DEPTH {
            return Err(crate::error::SpiError::ParseError(format!(
                "RDF 1.2 TripleTerm nesting depth exceeds limit {MAX_FACT_TERM_DEPTH}"
            )));
        }
        match t {
            rena_rdf::term::Term::NamedNode(n) => Ok(Self::Iri(n.0.clone())),
            rena_rdf::term::Term::BlankNode(b) => Ok(Self::Bnode(b.clone())),
            rena_rdf::term::Term::Literal(l) => Ok(Self::Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.as_ref().map(|d| d.0.clone()),
                lang: l.lang.clone(),
                dir: l.dir.map(|d| d.as_str().to_string()),
            }),
            rena_rdf::term::Term::Triple(x) => Ok(Self::Triple {
                triple_term: Box::new(FactTripleTerm {
                    s: Box::new(Self::try_from_term_depth(x.s(), depth + 1)?),
                    p: x.p.0.clone(),
                    o: Box::new(Self::try_from_term_depth(x.o(), depth + 1)?),
                }),
            }),
        }
    }

    pub fn from_term(t: &rena_rdf::term::Term) -> Self {
        match t {
            rena_rdf::term::Term::NamedNode(n) => Self::Iri(n.0.clone()),
            rena_rdf::term::Term::BlankNode(b) => Self::Bnode(b.clone()),
            rena_rdf::term::Term::Literal(l) => Self::Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.as_ref().map(|d| d.0.clone()),
                lang: l.lang.clone(),
                dir: l.dir.map(|d| d.as_str().to_string()),
            },
            rena_rdf::term::Term::Triple(x) => Self::Triple {
                triple_term: Box::new(FactTripleTerm {
                    s: Box::new(Self::from_term(x.s())),
                    p: x.p.0.clone(),
                    o: Box::new(Self::from_term(x.o())),
                }),
            },
        }
    }

    pub fn try_to_term(&self) -> crate::error::SpiResult<rena_rdf::term::Term> {
        self.try_to_term_depth(0)
    }

    fn try_to_term_depth(&self, depth: usize) -> crate::error::SpiResult<rena_rdf::term::Term> {
        if depth > MAX_FACT_TERM_DEPTH {
            return Err(crate::error::SpiError::ParseError(format!(
                "RDF 1.2 TripleTerm nesting depth exceeds limit {MAX_FACT_TERM_DEPTH}"
            )));
        }
        match self {
            Self::Iri(s) => Ok(rena_rdf::term::Term::NamedNode(
                rena_rdf::term::NamedNode::new(s),
            )),
            Self::Bnode(b) => Ok(rena_rdf::term::Term::BlankNode(b.clone())),
            Self::Literal {
                lexical,
                datatype,
                lang,
                dir,
            } => {
                let parsed_dir = match dir.as_deref() {
                    None => None,
                    Some("ltr") => Some(rena_rdf::term::BaseDir::Ltr),
                    Some("rtl") => Some(rena_rdf::term::BaseDir::Rtl),
                    Some(other) => {
                        return Err(crate::error::SpiError::ParseError(format!(
                            "invalid RDF 1.2 literal base direction '{other}'"
                        )));
                    }
                };
                Ok(rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
                    lexical: lexical.clone(),
                    datatype: datatype.as_ref().map(rena_rdf::term::NamedNode::new),
                    lang: lang.clone(),
                    dir: parsed_dir,
                }))
            }
            Self::Triple { triple_term } => {
                let s = triple_term.s.try_to_term_depth(depth + 1)?;
                let o = triple_term.o.try_to_term_depth(depth + 1)?;
                Ok(rena_rdf::term::Term::Triple(std::sync::Arc::new(
                    rena_rdf::triple_term::TripleTerm::new(
                        s,
                        rena_rdf::term::NamedNode::new(&triple_term.p),
                        o,
                    ),
                )))
            }
        }
    }

    pub fn to_term(&self) -> rena_rdf::term::Term {
        match self {
            Self::Iri(s) => rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(s)),
            Self::Bnode(b) => rena_rdf::term::Term::BlankNode(b.clone()),
            Self::Literal {
                lexical,
                datatype,
                lang,
                dir,
            } => rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
                lexical: lexical.clone(),
                datatype: datatype.as_ref().map(rena_rdf::term::NamedNode::new),
                lang: lang.clone(),
                dir: match dir.as_deref() {
                    Some("ltr") => Some(rena_rdf::term::BaseDir::Ltr),
                    Some("rtl") => Some(rena_rdf::term::BaseDir::Rtl),
                    _ => None,
                },
            }),
            Self::Triple { triple_term } => rena_rdf::term::Term::Triple(std::sync::Arc::new(
                rena_rdf::triple_term::TripleTerm::new(
                    triple_term.s.to_term(),
                    rena_rdf::term::NamedNode::new(&triple_term.p),
                    triple_term.o.to_term(),
                ),
            )),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Iri(s) | Self::Bnode(s) => s.as_str(),
            Self::Literal { lexical, .. } => lexical.as_str(),
            Self::Triple { .. } => "",
        }
    }
}
