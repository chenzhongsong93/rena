//! Real on-disk decode-cache lifecycle. Optional cache eviction is not physical
//! dictionary/string/ordinal GC or application receipt/authorization evidence.
use rena_rdf::{dict::term_id_ordinal, encoded::tenant_salt, Literal, NamedNode, Term};
use rena_storage::node::NodeStore;
fn literal(text: String) -> Term {
    Term::Literal(Literal {
        lexical: text,
        datatype: None,
        lang: None,
        dir: None,
    })
}
fn bound(nodes: &NodeStore) -> (usize, usize) {
    let (entries, bytes, entry_cap, byte_cap) = nodes.debug_decode_memo_resources().unwrap();
    assert_eq!(entry_cap, 8192);
    assert_eq!(byte_cap, 16 * 1024 * 1024);
    assert!(entries <= entry_cap && bytes <= byte_cap);
    (entries, bytes)
}
#[test]
fn entry_cap_and_tombstone_generation_and_full_oversized_authoritative_decode_stay_exact_after_cold_open(
) {
    let directory = tempfile::tempdir().unwrap();
    let nodes = NodeStore::open(directory.path(), tenant_salt(813)).unwrap();
    let original = Term::NamedNode(NamedNode::new("urn:original-stable-id"));
    let id = nodes.encode_term(&original).unwrap();
    assert!(nodes.decode_to_term(id).unwrap() == Some(original.clone()));
    for index in 0..8300 {
        let t = Term::NamedNode(NamedNode::new(format!("urn:memo:{index}")));
        let next = nodes.encode_term(&t).unwrap();
        assert!(nodes.decode_to_term(next).unwrap() == Some(t));
        bound(&nodes);
    }
    assert_eq!(bound(&nodes).0, 8192);
    assert!(nodes.lookup(&original) == Some(id));
    assert!(nodes.decode_to_term(id).unwrap() == Some(original.clone()));
    let oversized = literal("z".repeat(16 * 1024 * 1024 + 1));
    let oversized_id = nodes.encode_term(&oversized).unwrap();
    let before = bound(&nodes);
    assert!(nodes.decode_to_term(oversized_id).unwrap() == Some(oversized.clone()));
    assert_eq!(bound(&nodes), before); // Oversize skips memo, never the value.
    assert!(nodes.remove_term(&original).unwrap());
    assert!(nodes.decode_to_term(id).unwrap().is_none());
    let replacement_id = nodes.encode_term(&original).unwrap();
    assert!(term_id_ordinal(replacement_id) > term_id_ordinal(id));
    assert!(nodes.decode_to_term(replacement_id).unwrap() == Some(original.clone()));
    nodes.flush().unwrap();
    drop(nodes);
    let cold = NodeStore::open(directory.path(), tenant_salt(813)).unwrap();
    assert!(cold.lookup(&original) == Some(replacement_id));
    assert!(cold.decode_to_term(id).unwrap().is_none());
    assert!(cold.decode_to_term(replacement_id).unwrap() == Some(original));
    assert!(cold.decode_to_term(oversized_id).unwrap() == Some(oversized));
    bound(&cold);
}
