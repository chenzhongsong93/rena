//! # TripleTerm（RDF 1.2 quoted triple）类型系统【v1 类型预留 + 解析/序列化通路】
//!
//! ## 批 A 衔接契约（rena-rdf ↔ rena-storage，批 C 交付物）
//!
//! 本批（批 C）只落**逻辑层**：`Term::Triple(Arc<TripleTerm>)` 类型 + Turtle-star/NT-star
//! 解析 + 序列化 roundtrip + EncodedTerm 判别式预留位（`TAG_TRIPLE_TERM = 0x04`）。
//! **v1 不允许真编码写入**——`EncodedTerm::encode` 对 Triple 变体返回 `Err`（RDF-035 反例）。
//!
//! 批 A（rena-storage 落盘）接手时按实体模型.md 与本契约实现物理层：
//! 1. **外置 triple_term 表**：56B/项 = 3×16B（s_id/p_id/o_id 各 16B StrHash 槽位，与
//!    EncodedTerm payload 同构）+ 8B flags（reifier 计数溢出/MVCC tombstone）。
//!    TripleTerm 的 s/p/o 先各自经 Node 表取 TermId，再组表项。
//! 2. **EncodedTerm TripleTerm 变体**（v2 启用 0x04）：payload 前 8B 存
//!    `Arc<EncodedTriple>` 堆间接指针的稳定句柄（表项 key），其余字节按 02/04 裁决补零；
//!    `Arc` 指向的结构体即外置表项（56B）。解码经 StrLookup 反查表项再组装逻辑 Term。
//! 3. **Reifier 反查索引**：`triple_term_id → [reifier_id]`（LSM 倒排），`rdf:reifies`
//!    谓语解析时走此索引（批 D SPARQL-star 消费）。本批解析器**不**产出 reification
//!    quad——`<<s p o>>` 只生成 Triple term，reifier 建模（`r rdf:reifies <<(s p o)>>`）
//!    是 v2 语义层的事；RDF-star 社区形态（直接以 triple 为主语的注解）与 RDF 1.2
//!    reifier 形态在逻辑 Term 层同构，存储层无需区分。
//! 4. **TermId 位布局不变**（63..61 type / 60..32 generation / 31..0 dict_ordinal）：
//!    triple_term 表项自身不入字典序列表，经独立 keyspace；TermId 的 type=TripleTerm
//!    取值 = 0b100（0x04 与判别式同号），批 A 落盘时一次性启用。
//! 5. **默认不 assert**（实体模型.md）：存储写入含 Triple term 的 Quad 时，**不**自动
//!    写入被引用三元组本身；assert 由调用方显式决定。
//!
//! 依据：深查 02 §4.2.2 + 04 §4.1 组合裁决（研究结果综合 冲突裁决 p）；PoC 清单第 4 项
//! （triple term 高频内存碎片/缓存行为）在批 A PoC 轮验证。

use crate::term::{NamedNode, Term};

/// 被引用三元组（quoted triple）。递归经 Box 定界；外层以 Arc 共享（深查 02 Arc 间接裁决）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TripleTerm {
    pub s: Box<Term>,
    pub p: NamedNode,
    pub o: Box<Term>,
}

impl TripleTerm {
    pub fn new(s: Term, p: NamedNode, o: Term) -> Self {
        Self {
            s: Box::new(s),
            p,
            o: Box::new(o),
        }
    }
    pub fn s(&self) -> &Term {
        &self.s
    }
    pub fn o(&self) -> &Term {
        &self.o
    }
}
