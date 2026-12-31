//! NodeStore Node 表持久化测试（P1 批 A T2）

use rena_rdf::dict::{term_id_generation, term_id_ordinal};
use rena_rdf::encoded::tenant_salt;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::node::NodeStore;

fn term(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,

        dir: None,
    })
}

// 覆盖:测试设计§2.5 STO-016~022（term↔ID 双向映射持久化后重开一致）
#[test]
fn node_store_reopen_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let (id1, id2);
    {
        let ns = NodeStore::open(dir.path(), tenant_salt(7)).unwrap();
        id1 = ns.encode_term(&term("http://example.org/a")).unwrap();
        id2 = ns.encode_term(&lit("hello")).unwrap();
        assert_eq!(
            ns.encode_term(&term("http://example.org/a")).unwrap(),
            id1,
            "重复编码幂等"
        );
        ns.flush().unwrap(); // checkpoint 语义：槽位页 + 页0头落盘
    }
    {
        let ns = NodeStore::open(dir.path(), tenant_salt(7)).unwrap();
        assert_eq!(
            ns.lookup(&term("http://example.org/a")),
            Some(id1),
            "重开后映射不变"
        );
        assert_eq!(
            ns.decode_to_term(id1).unwrap(),
            Some(term("http://example.org/a"))
        );
        assert_eq!(ns.decode_to_term(id2).unwrap(), Some(lit("hello")));
        // 重启后续分配不复用旧 ordinal
        let id3 = ns.encode_term(&term("http://example.org/b")).unwrap();
        assert!(term_id_ordinal(id3) > term_id_ordinal(id1));
    }
}

// 覆盖:测试设计§2.5 STO-016~022 边界（删除后 ID 不复用，generation 递增）
#[test]
fn generation_increments_after_delete() {
    let dir = tempfile::tempdir().unwrap();
    let ns = NodeStore::open(dir.path(), tenant_salt(1)).unwrap();
    let t = term("http://example.org/del");
    let id1 = ns.encode_term(&t).unwrap();
    assert!(ns.remove_term(&t).unwrap());
    let id2 = ns.encode_term(&t).unwrap();
    assert_ne!(id1, id2, "ID 不复用");
    assert!(term_id_generation(id2) > term_id_generation(id1));
    ns.flush().unwrap();
    let ns = NodeStore::open(dir.path(), tenant_salt(1)).unwrap();
    assert_eq!(ns.lookup(&t), Some(id2), "重开后 generation 语义保持");
}

// 覆盖:测试设计§2.5 RDF-019~024 + 深查02§6.2（hash 撞库二次校验，不静默覆盖）
#[test]
fn hash_collision_is_error_not_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let ns = NodeStore::open(dir.path(), tenant_salt(1)).unwrap();
    ns.encode_term(&term("http://example.org/x")).unwrap();
    let fake_hash = ns.debug_hash_of(&term("http://example.org/x")).unwrap();
    let err = ns
        .debug_inject_string(fake_hash, "http://example.org/DIFFERENT")
        .unwrap_err();
    assert!(matches!(err, rena_storage::StorageError::HashCollision));
}

// 覆盖:torn write 恢复（批 A T2 审查修复）：尾部半条记录被物理截断，
// 完整记录重建正确，后续 append 落在截断点之后且重开可读
#[test]
fn str_store_torn_write_recovery() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let str_path = dir.path().join("str_store.dat");
    let id_a;
    let id_b;
    let good_len;
    {
        let ns = NodeStore::open(dir.path(), tenant_salt(3)).unwrap();
        id_a = ns.encode_term(&term("http://example.org/ta")).unwrap();
        id_b = ns.encode_term(&term("http://example.org/tb")).unwrap();
        ns.flush().unwrap();
        good_len = std::fs::metadata(&str_path).unwrap().len();
    }
    // 模拟 torn write：尾部追加半条记录（不足 24B 头长的垃圾字节）
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&str_path)
            .unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]).unwrap();
        f.sync_all().unwrap();
    }
    assert!(std::fs::metadata(&str_path).unwrap().len() > good_len);
    // 重开：截断到最后完整记录，已登记的 (hash, 原文) 全部健在
    {
        let ns = NodeStore::open(dir.path(), tenant_salt(3)).unwrap();
        assert_eq!(
            std::fs::metadata(&str_path).unwrap().len(),
            good_len,
            "坏尾部被物理截断"
        );
        assert_eq!(
            ns.decode_to_term(id_a).unwrap(),
            Some(term("http://example.org/ta"))
        );
        assert_eq!(
            ns.decode_to_term(id_b).unwrap(),
            Some(term("http://example.org/tb"))
        );
        // 后续 append 落在截断点之后（覆盖原垃圾字节的位置）
        let id_c = ns.encode_term(&term("http://example.org/tc")).unwrap();
        ns.flush().unwrap();
        let new_len = std::fs::metadata(&str_path).unwrap().len();
        assert_eq!(
            new_len,
            good_len + 24 + "http://example.org/tc".len() as u64,
            "新记录紧接截断点追加"
        );
        // 再重开：截断点后的新记录可读
        let ns = NodeStore::open(dir.path(), tenant_salt(3)).unwrap();
        assert_eq!(
            ns.decode_to_term(id_c).unwrap(),
            Some(term("http://example.org/tc"))
        );
    }
}

// 覆盖:批 Q1（ADR-Q1）v1 拒绝语义 → 批 Q2 T1（ADR-Q2-1，Debt #66）翻转：
// TAG_TRIPLE_TERM disk 写读全链启用——结构哈希 + strings 表 T 帧可逆还原
//（槽位 56B 契约不动；sto_q2_disk_encoding.rs STO-086~090 为 trait 层全链锚）
#[test]
fn node_store_triple_term_write_accepted() {
    use rena_rdf::term::Term;
    use rena_rdf::triple_term::TripleTerm;
    let dir = tempfile::tempdir().unwrap();
    let ns = NodeStore::open(dir.path(), tenant_salt(9)).unwrap();
    let t = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        term("http://example.org/s"),
        rena_rdf::term::NamedNode::new("http://example.org/p"),
        term("http://example.org/o"),
    )));
    let id = ns.encode_term(&t).unwrap();
    let back = ns.decode_to_term(id).unwrap();
    assert_eq!(back.as_ref(), Some(&t), "triple term 槽位往返保真");
}
