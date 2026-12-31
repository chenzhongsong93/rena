//! Owned RDF DATA for parser ASTs, with no infallible heap constructor/Clone.
use super::parse_admission81_candidate::{text_on, ParseAdmission, ParseBox, ParseResult};
use rena_rdf::term::BaseDir;
#[derive(Debug, PartialEq)]
pub struct NamedNode(pub String);
impl NamedNode {
    pub fn new_on<A: ParseAdmission, T: super::parse_admission81_candidate::IntoTextOn>(
        a: &A,
        value: T,
    ) -> ParseResult<Self, A> {
        Ok(Self(value.into_text_on(a)?))
    }
    pub fn from_string(value: String) -> Self {
        Self(value)
    }
    pub fn text(&self) -> &str {
        &self.0
    }
    pub fn copy_on<A: ParseAdmission>(a: &A, value: &str) -> ParseResult<Self, A> {
        Ok(Self(text_on(a, value)?))
    }
}
#[derive(Debug, PartialEq)]
pub struct Literal {
    pub lexical: String,
    pub datatype: Option<NamedNode>,
    pub lang: Option<String>,
    pub dir: Option<BaseDir>,
}
#[derive(Debug, PartialEq)]
pub struct TripleTerm {
    pub s: Term,
    pub p: NamedNode,
    pub o: Term,
}
#[derive(Debug, PartialEq)]
pub enum Term {
    NamedNode(NamedNode),
    BlankNode(String),
    Literal(Literal),
    TripleTerm(ParseBox<TripleTerm>),
}
pub fn normalize_datatype(datatype: Option<NamedNode>) -> Option<NamedNode> {
    datatype.filter(|node| node.0 != "http://www.w3.org/2001/XMLSchema#string")
}
use super::parse_admission81_candidate::{check_on, CloneOn};
impl CloneOn for NamedNode {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        Ok(Self(self.0.clone_on(a)?))
    }
}
impl CloneOn for Literal {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        Ok(Self {
            lexical: self.lexical.clone_on(a)?,
            datatype: self.datatype.clone_on(a)?,
            lang: self.lang.clone_on(a)?,
            dir: self.dir.clone_on(a)?,
        })
    }
}
impl CloneOn for TripleTerm {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        Ok(Self {
            s: self.s.clone_on(a)?,
            p: self.p.clone_on(a)?,
            o: self.o.clone_on(a)?,
        })
    }
}
impl CloneOn for Term {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        check_on(a)?;
        match self {
            Self::NamedNode(v) => Ok(Self::NamedNode(v.clone_on(a)?)),
            Self::BlankNode(v) => Ok(Self::BlankNode(v.clone_on(a)?)),
            Self::Literal(v) => Ok(Self::Literal(v.clone_on(a)?)),
            Self::TripleTerm(v) => Ok(Self::TripleTerm(v.clone_on(a)?)),
        }
    }
}
