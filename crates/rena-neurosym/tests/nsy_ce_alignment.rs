//! 批 CE Wave 2b（P3 #14）：对齐层 AlignmentSink 测试（NSY-022~024）

use rena_neurosym::alignment::{make_alignment_quads, AlignmentSink, MM_ALIGNMENT_GRAPH};
use rena_rdf::term::{NamedNode, Term};

struct CollectSink;
impl AlignmentSink for CollectSink {}

// 覆盖:NSY-022
#[test]
fn nsy022_alignment_quads_shape() {
    let a = Term::NamedNode(NamedNode::new("http://e/text1"));
    let b = Term::NamedNode(NamedNode::new("http://e/img1"));
    let quads = make_alignment_quads(&a, &b, 0.87, Some("clip-v1"), MM_ALIGNMENT_GRAPH);
    // reifies 声明 + confidence + provenance 三件
    assert_eq!(quads.len(), 3);
    assert!(quads
        .iter()
        .any(|q| q.p.0.ends_with("#reifies") && matches!(&q.o, Term::Triple(_))));
    assert!(quads.iter().any(|q| q.p.0.contains("alignmentConfidence")));
    assert!(quads.iter().any(|q| q.p.0.contains("alignmentProvenance")));
    // 对齐层命名图
    assert!(quads
        .iter()
        .all(|q| q.g.as_ref().map(|g| g.0.as_str()) == Some(MM_ALIGNMENT_GRAPH)));
}

// 覆盖:NSY-023
#[test]
fn nsy023_alignment_sink_trait_default() {
    let sink = CollectSink;
    let quads = sink.record_alignment(
        &Term::NamedNode(NamedNode::new("http://e/a")),
        &Term::NamedNode(NamedNode::new("http://e/b")),
        0.5,
        None,
    );
    assert_eq!(
        quads.len(),
        2,
        "无 provenance = 两件（reifies + confidence）"
    );
}

// 覆盖:NSY-024
#[test]
fn nsy024_alignment_reifier_annotation_roundtrip() {
    // 产出的 quads 可装载并可经 reifier 反查命中（批 CE Wave 2a 索引面咬合）
    use rena_storage::{Dataset, MemoryDataset, WriteTx};
    let ds = MemoryDataset::new(1);
    let quads = make_alignment_quads(
        &Term::NamedNode(NamedNode::new("http://e/a")),
        &Term::NamedNode(NamedNode::new("http://e/b")),
        0.9,
        None,
        MM_ALIGNMENT_GRAPH,
    );
    let tt = match &quads[0].o {
        Term::Triple(t) => Term::Triple(t.clone()),
        _ => panic!("reifies 宾语须为 triple term"),
    };
    {
        let mut tx = ds.begin_write().unwrap();
        for q in &quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    let rs = ds.reifiers_of(&tt).expect("mem 索引");
    assert_eq!(rs.len(), 1, "reifier 反查命中对齐注解");
}
