//! Complete borrowed structural comparison for original/new query DATA.
//! No AST reconstruction, serialization, allocation or parser permission.
use super::admitted_ast81_candidate as new;
use super::admitted_term81_candidate as term;
use super::parse_admission81_candidate::ParseBox;
use crate::ast as old;
use std::ops::Deref;
pub trait SemanticEq<Rhs: ?Sized> {
    fn semantic_eq(&self, other: &Rhs) -> bool;
}
macro_rules! plain {($($t:ty),+)=>{$(impl SemanticEq<$t> for $t{fn semantic_eq(&self,other:&$t)->bool{self==other}})+}}
plain!(String, bool, usize, u64, rena_rdf::term::BaseDir);
impl<T, U> SemanticEq<Vec<U>> for Vec<T>
where
    T: SemanticEq<U>,
{
    fn semantic_eq(&self, other: &Vec<U>) -> bool {
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a.semantic_eq(b))
    }
}
impl<T, U> SemanticEq<Option<U>> for Option<T>
where
    T: SemanticEq<U>,
{
    fn semantic_eq(&self, other: &Option<U>) -> bool {
        match (self, other) {
            (Some(a), Some(b)) => a.semantic_eq(b),
            (None, None) => true,
            _ => false,
        }
    }
}
impl<T, U> SemanticEq<Box<U>> for ParseBox<T>
where
    T: SemanticEq<U>,
{
    fn semantic_eq(&self, other: &Box<U>) -> bool {
        self.deref().semantic_eq(other.deref())
    }
}
impl<T, U, V, W> SemanticEq<(V, W)> for (T, U)
where
    T: SemanticEq<V>,
    U: SemanticEq<W>,
{
    fn semantic_eq(&self, other: &(V, W)) -> bool {
        self.0.semantic_eq(&other.0) && self.1.semantic_eq(&other.1)
    }
}
impl SemanticEq<rena_rdf::term::NamedNode> for term::NamedNode {
    fn semantic_eq(&self, other: &rena_rdf::term::NamedNode) -> bool {
        self.0 == other.0
    }
}
impl SemanticEq<rena_rdf::term::Literal> for term::Literal {
    fn semantic_eq(&self, other: &rena_rdf::term::Literal) -> bool {
        self.lexical == other.lexical
            && self.datatype.semantic_eq(&other.datatype)
            && self.lang == other.lang
            && self.dir == other.dir
    }
}
impl SemanticEq<rena_rdf::term::Term> for term::Term {
    fn semantic_eq(&self, other: &rena_rdf::term::Term) -> bool {
        match (self, other) {
            (Self::NamedNode(a), rena_rdf::term::Term::NamedNode(b)) => a.semantic_eq(b),
            (Self::BlankNode(a), rena_rdf::term::Term::BlankNode(b)) => a == b,
            (Self::Literal(a), rena_rdf::term::Term::Literal(b)) => a.semantic_eq(b),
            (Self::TripleTerm(a), rena_rdf::term::Term::Triple(b)) => {
                a.s.semantic_eq(b.s()) && a.p.semantic_eq(&b.p) && a.o.semantic_eq(b.o())
            }
            _ => false,
        }
    }
}
macro_rules! structure{($name:ident{$($field:ident),*})=>{impl SemanticEq<old::$name>for new::$name{fn semantic_eq(&self,other:&old::$name)->bool{true$(&&self.$field.semantic_eq(&other.$field))*}}};}
macro_rules! variants{
    ($name:ident{$($variant:ident($($arg:ident:$peer:ident),+)),*;$($named:ident{$($field:ident:$other:ident),+}),*;$($unit:ident),*})=>{
        impl SemanticEq<old::$name>for new::$name{fn semantic_eq(&self,other:&old::$name)->bool{match(self,other){
            $((Self::$variant($($arg),+),old::$name::$variant($($peer),+))=>true$(&&$arg.semantic_eq($peer))*,)*
            $((Self::$named{$($field),+},old::$name::$named{$($field:$other),+})=>true$(&&$field.semantic_eq($other))*,)*
            $((Self::$unit,old::$name::$unit)=>true,)*_=>false,
        }}}
    };
}
structure!(TriplePat { s, p, o });
structure!(TripleTermPat { s, p, o });
structure!(ReifiedTriplePat { s, p, o, trail });
structure!(DatasetClause { default, named });
structure!(Query {
    form,
    pattern,
    dataset,
    order_by,
    limit,
    offset
});
structure!(SelectQuery { projection, bgp });
structure!(QuadPat { g, triple });
structure!(Update { operations });
variants!(TermPat{Var(a:b),Iri(a:b),Literal(a:b,d:e,l:m,q:r),TripleTerm(a:b),Reified(a:b),BlankNode(a:b);;});
variants!(PredicatePat{Iri(a:b),Path(a:b);;});
variants!(PathExpr{Iri(a:b),Sequence(a:b,c:d),Inverse(a:b),ZeroOrOne(a:b),ZeroOrMore(a:b),OneOrMore(a:b),Alternative(a:b,c:d);Negated{direct:a,inverse:b};});
variants!(QueryForm{;Select{projection:a,distinct:b,reduced:c},Construct{template:a},Describe{targets:a};Ask});
variants!(GraphRef{Named(a:b),Variable(a:b);;Default});
variants!(GroupGraphPattern{Bgp(a:b),Sequence(a:b);Filter{expr:a,inner:b},Optional{left:a,right:b,filter:c},Union{left:a,right:b},Minus{left:a,right:b},Graph{graph:a,inner:b},Values{vars:a,rows:b},Subquery{query:a,projection:b},Group{inner:a,group_vars:b,aggregations:c},Bind{inner:a,var:b,expr:c},Service{silent:a,endpoint:b,inner:c};});
variants!(ReifiedTrail{Reifier(a:b),Block(a:b);;});
variants!(Expr{Variable(a:b),Term(a:b),And(a:b,c:d),Or(a:b,c:d),Not(a:b),Eq(a:b,c:d),Ne(a:b,c:d),Lt(a:b,c:d),Le(a:b,c:d),Gt(a:b,c:d),Ge(a:b,c:d),Add(a:b,c:d),Sub(a:b,c:d),Mul(a:b,c:d),Div(a:b,c:d),Exists(a:b),NotExists(a:b);FunctionCall{iri:a,args:b};});
variants!(AggExpr{;Count{distinct:a,expr:b},Sum{distinct:a,expr:b},Min{distinct:a,expr:b},Max{distinct:a,expr:b},Avg{distinct:a,expr:b},GroupConcat{distinct:a,expr:b,separator:c},Sample{distinct:a,expr:b};});
variants!(GraphTarget{Graph(a:b);;Default,Named,All});
variants!(GraphRefLit{Graph(a:b);;Default});
variants!(UpdateOperation{;InsertData{quads:a},DeleteData{quads:a},DeleteWhere{quads:a},Modify{with:a,delete:b,insert:c,using:d,using_named:e,where_pattern:f},Load{silent:a,source:b,dest:c},Clear{silent:a,target:b},Drop{silent:a,target:b},Create{silent:a,graph:b},Copy{silent:a,source:b,dest:c},Move{silent:a,source:b,dest:c},Add{silent:a,source:b,dest:c};});
