//! NodeShape 识别规则（type sh:NodeShape/sh:PropertyShape/sh:ShapeClass；隐式 class-as-shape 判定）

use super::{rdf_nn, rdfs_nn, sh};
use rena_rdf::term::Quad;

/// 主体是否显式声明为 sh:NodeShape/sh:PropertyShape/sh:ShapeClass
/// （SHACL 1.2：sh:ShapeClass 同为 sh:NodeShape/rdfs:Class 子类——形状识别面收录，
/// targetClassImplicit-002 实证，批 R T5）
pub(crate) fn has_shape_type(sq: &[Quad]) -> bool {
    let ty = rdf_nn("type");
    sq.iter().any(|q| {
        q.p == ty
            && (q.o == super::nn_term(&sh("NodeShape"))
                || q.o == super::nn_term(&sh("PropertyShape"))
                || q.o == super::nn_term(&sh("ShapeClass")))
    })
}

/// 主体是否 rdfs:Class 实例（隐式 class-as-shape 前提，targetClassImplicit-001 实证）
pub(crate) fn is_rdfs_class(sq: &[Quad]) -> bool {
    let ty = rdf_nn("type");
    sq.iter()
        .any(|q| q.p == ty && q.o == super::nn_term(&rdfs_nn("Class")))
}

/// 主体是否 sh:ShapeClass 实例（SHACL 1.2 隐式 class-as-shape 第二形态，
/// targetClassImplicit-002 实证，批 R T5）
pub(crate) fn is_shape_class(sq: &[Quad]) -> bool {
    let ty = rdf_nn("type");
    sq.iter()
        .any(|q| q.p == ty && q.o == super::nn_term(&sh("ShapeClass")))
}
