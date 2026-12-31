//! 跨模态对齐层（批 CE Wave 2b，P3 #14 移门回拉——对齐层边界件）。
//!
//! 边界（验收原文）：rena 不做 MMKGC 算法（留应用层）——本模块只提供
//! **对齐结果的存储表达 + 写入口径**：对齐记录 = `<<a mm:alignedTo b>>
//! mm:alignmentConfidence c` reifier 注解三元组族，写入对齐层命名图
//! （`urn:rena:mm:alignment` 缺省）。算法侧（向量比对/外部模型）经
//! [`AlignmentSink`] 注入产出——rena 引擎不调用、不评估。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_rdf::vocab_mm as mm;
use std::sync::Arc;

/// 对齐层命名图（缺省）
pub const MM_ALIGNMENT_GRAPH: &str = "urn:rena:mm:alignment";

/// 对齐落孔（AlignmentSink）：算法侧（应用层 MMKGC 管线的尾端）把对齐结论
/// 交给 rena 的**唯一**通道——产出的是 quads，写入由调用方事务完成（库面
/// 不触存储写路径——与 srl/imports 沙箱同纪律）
pub trait AlignmentSink: Send + Sync {
    /// 记录一条对齐结论 → reifier 注解 quads（对齐层命名图）
    fn record_alignment(
        &self,
        left: &Term,
        right: &Term,
        confidence: f64,
        provenance: Option<&str>,
    ) -> Vec<Quad> {
        make_alignment_quads(left, right, confidence, provenance, MM_ALIGNMENT_GRAPH)
    }
}

/// 对齐注解 quads 构造（单源）：`<<l mm:alignedTo r>>` reifier 注解形态——
/// `_ rdf:reifies <<(l mm:alignedTo r)>>` + 置信度/来源注解（批 Q1b 的
/// RDF 1.2 annotation 存储通路承载）
pub fn make_alignment_quads(
    left: &Term,
    right: &Term,
    confidence: f64,
    provenance: Option<&str>,
    graph: &str,
) -> Vec<Quad> {
    let g = Some(NamedNode::new(graph));
    let triple = Term::Triple(Arc::new(TripleTerm::new(
        left.clone(),
        NamedNode::new(mm::MM_ALIGNED_TO),
        right.clone(),
    )));
    let mut out = vec![Quad {
        g: g.clone(),
        s: Term::BlankNode("_:mm-align".to_string()),
        p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        o: triple.clone(),
    }];
    // 注解走 annotation 语义位：主语 = reifier bnode（词项级——装载侧 fresh
    // 化由调用方 bnode 会话前缀机制保证）
    let reifier = Term::BlankNode("_:mm-align".to_string());
    out.push(Quad {
        g: g.clone(),
        s: reifier.clone(),
        p: NamedNode::new(mm::MM_ALIGNMENT_CONFIDENCE),
        o: Term::Literal(Literal {
            lexical: format!("{confidence:.6}"),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#double")),
            lang: None,
            dir: None,
        }),
    });
    if let Some(p) = provenance {
        out.push(Quad {
            g,
            s: reifier,
            p: NamedNode::new(mm::MM_ALIGNMENT_PROVENANCE),
            o: Term::Literal(Literal {
                lexical: p.to_string(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        });
    }
    out
}
