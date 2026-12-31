//! P1 批 A T1：真 SipHash-2-4-128 + TenantSalt + triple-term 编码位预留
//! 覆盖：测试设计§2.5 RDF-011~018（roundtrip 回归）、RDF-019~024（salt 确定性/防碰撞）、
//! RDF-031~036 子集（TermId 位布局 + 40B 布局 + PoC#4 triple-term tag 预留登记）

use rena_rdf::dict::{make_term_id, term_id_generation, term_id_ordinal, term_id_type};
use rena_rdf::encoded::{tenant_salt, EncodedTerm, TAG_TRIPLE_TERM};
use rena_rdf::term::{Literal, NamedNode, Term};
use std::collections::HashSet;

// 覆盖:RDF-019~024 同输入同 salt 编码确定性一致；不同租户 salt 产出不同编码
#[test]
fn sip128_deterministic_and_tenant_salted() {
    let t = Term::NamedNode(NamedNode::new("http://example.org/裴澈"));
    let s1 = tenant_salt(1);
    let a = EncodedTerm::encode(&t, &s1).unwrap();
    let b = EncodedTerm::encode(&t, &s1).unwrap();
    assert_eq!(a, b, "同输入同 salt 编码必须确定性一致");
    let c = EncodedTerm::encode(&t, &tenant_salt(2)).unwrap();
    assert_ne!(
        a.payload_hash(),
        c.payload_hash(),
        "不同租户 salt 必须产出不同编码（防跨租户碰撞）"
    );
}

// 覆盖:RDF-021 真 128-bit 熵：高 64 位携带独立熵，非 DefaultHasher 64bit 截断
#[test]
fn sip128_full_128bit_entropy() {
    let salt = tenant_salt(7);
    let mut hashes = HashSet::new();
    let mut hi_carries_entropy = false;
    for i in 0..64 {
        // lexical 超 22B 走外置 hash 路径
        let lit = Term::Literal(Literal {
            lexical: format!("literal-{i:03}-padding-to-exceed-the-22-byte-inline-limit"),
            datatype: None,
            lang: None,
            dir: None,
        });
        let h = EncodedTerm::encode(&lit, &salt).unwrap().payload_hash();
        assert!(hashes.insert(h), "64 个不同 literal 的编码不得碰撞");
        let (hi, lo) = ((h >> 64) as u64, h as u64);
        if hi != 0 && hi != lo {
            hi_carries_entropy = true;
        }
    }
    assert!(
        hi_carries_entropy,
        "高 64 位必须携带独立熵（存在 hi != 0 && hi != lo 的样本，证明是真 128-bit）"
    );
}

// 覆盖:RDF-031~036 子集 + PoC#4 登记：triple-term tag 预留、TermId 位布局、40B 定长
#[test]
fn triple_term_tag_reserved_and_layout_intact() {
    // PoC#4：triple-term 编码位 v1 仅预留 0x04
    assert_eq!(TAG_TRIPLE_TERM, 0x04);
    // TermId 位布局 63..61 type / 60..32 generation / 31..0 ordinal（type=4 可往返）
    let id = make_term_id(4, 7, 42);
    assert_eq!(term_id_type(id), 4);
    assert_eq!(term_id_generation(id), 7);
    assert_eq!(term_id_ordinal(id), 42);
    // EncodedTerm 40B 定长布局不被破坏
    assert_eq!(std::mem::size_of::<EncodedTerm>(), 40);
}

// 覆盖:RDF-019~024 tenant=0 域分隔：salt 不得全零（防全零 SipHash 密钥静默回归）
#[test]
fn tenant_salt_zero_not_all_zero() {
    assert_ne!(
        tenant_salt(0),
        [0u8; 16],
        "0xA5 域分隔：tenant=0 不得产生全零 salt"
    );
}

// 覆盖:RDF-031~036 位分解边界：type=7 / generation=2^29-1 / ordinal=u32::MAX 往返
#[test]
fn term_id_bit_layout_boundary() {
    let id = make_term_id(7, (1 << 29) - 1, u32::MAX);
    assert_eq!(term_id_type(id), 7);
    assert_eq!(term_id_generation(id), (1 << 29) - 1);
    assert_eq!(term_id_ordinal(id), u32::MAX);
}

// 覆盖:RDF-011~018 回归：长 IRI（200 字符）NamedNode 编码后经 to_term 还原相等
#[test]
fn roundtrip_preserved_under_sip128() {
    let iri = format!("http://example.org/{}", "a".repeat(200));
    let t = Term::NamedNode(NamedNode::new(iri.clone()));
    let enc = EncodedTerm::encode(&t, &tenant_salt(1)).unwrap();
    let hash = enc.payload_hash();
    let back = enc.to_term(move |h| (h == hash).then(|| iri.clone()));
    assert_eq!(back, t, "长 IRI NamedNode 编码后必须可经 lookup 还原");
}
