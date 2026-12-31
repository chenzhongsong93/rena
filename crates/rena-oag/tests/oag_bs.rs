//! 批 BS（P2 #16 自演化 v1 词汇面，ADR-BS9）锁。
//!
//! oag:confidence / oag:validFrom / oag:validUntil 词汇单源正确性 +
//! IRI 全形钉版（rena-sparql 侧属性函数消费镜像常量
//! exec/physical.rs::OAG_CONFIDENCE——两侧由本锁 + spq_bs_evolution.rs
//! 的完整 IRI 查询字面量双重钉死，漂移即红）。

use rena_oag::vocab::{oag, OAG_NS, P_CONFIDENCE, P_VALID_FROM, P_VALID_UNTIL};

#[test]
fn oag_bs_evolution_vocab_iris() {
    assert_eq!(OAG_NS, "https://rena.dev/oag#");
    assert_eq!(P_CONFIDENCE, "confidence");
    assert_eq!(P_VALID_FROM, "validFrom");
    assert_eq!(P_VALID_UNTIL, "validUntil");
    // IRI 全形钉版（rena-sparql 消费侧镜像同值）
    assert_eq!(oag(P_CONFIDENCE).0, "https://rena.dev/oag#confidence");
    assert_eq!(oag(P_VALID_FROM).0, "https://rena.dev/oag#validFrom");
    assert_eq!(oag(P_VALID_UNTIL).0, "https://rena.dev/oag#validUntil");
}
