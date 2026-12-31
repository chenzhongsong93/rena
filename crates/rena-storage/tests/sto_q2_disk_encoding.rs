//! 批 Q2 T1（Debt #66 / ADR-Q2-1）：disk 编码保真——字面量 dt/lang/dir 描述子帧化 +
//! TAG_TRIPLE_TERM disk 全链启用 + SUPER_FMT_VERSION v4 断代。
//! STO-082~091：旧病（`"abc"`/`"abc"@en`/`"abc"@fr` 同 TermId 合并、triple term
//! disk 写入口 Unsupported——3030 验收实例 annotation INSERT 500 根因）逐项锁死。

use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::page::PageStore;
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit_dt(lexical: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

fn lit_lang(lexical: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.into(),
        datatype: None,
        lang: Some(lang.into()),
        dir: None,
    })
}

fn tt(s: Term, p: &str, o: Term) -> Term {
    Term::Triple(std::sync::Arc::new(TripleTerm::new(
        s,
        NamedNode::new(p),
        o,
    )))
}

fn quad(s: Term, p: &str, o: Term) -> Quad {
    Quad::triple(s, NamedNode::new(p), o)
}

const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

// 覆盖:测试设计§2.5 STO-082（typed literal disk 往返 datatype 保真）
#[test]
fn sto082_typed_literal_roundtrip_disk() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(
            nn("http://e/s"),
            "http://e/p",
            lit_dt("42", XSD_INTEGER),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let got: Vec<_> = g.quads(Some(&nn("http://e/s")), None, None).collect();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].o,
        lit_dt("42", XSD_INTEGER),
        "datatype 落盘丢失（Debt #66）"
    );
}

// 覆盖:测试设计§2.5 STO-083（同 lexical 异 lang/plain 三者分立 + 各自往返保真——
// 旧病：三者同 TermId 合并、decode 后 lang 全丢）
#[test]
fn sto083_lang_literals_distinct_and_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(nn("http://e/s"), "http://e/p", lit_lang("abc", "en")))
            .unwrap();
        tx.insert(&quad(nn("http://e/s"), "http://e/p", lit_lang("abc", "fr")))
            .unwrap();
        tx.insert(&quad(
            nn("http://e/s"),
            "http://e/p",
            Term::Literal(Literal {
                lexical: "abc".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let got: Vec<_> = g.quads(Some(&nn("http://e/s")), None, None).collect();
    assert_eq!(
        got.len(),
        3,
        "同 lexical 异 lang/plain 合并（Debt #66 旧病）"
    );
    let objs: std::collections::BTreeSet<_> = got.iter().map(|q| q.o.clone()).collect();
    assert!(objs.contains(&lit_lang("abc", "en")), "@en 往返保真");
    assert!(objs.contains(&lit_lang("abc", "fr")), "@fr 往返保真");
    // 按 lang 精确点查亦分立
    let en: Vec<_> = g.quads(None, None, Some(&lit_lang("abc", "en"))).collect();
    assert_eq!(en.len(), 1, "lang 字面量点查须精确命中自身");
}

// 覆盖:测试设计§2.5 STO-084（RDF 1.2 dir 字面量 disk 往返——@en--ltr dir 保真）
#[test]
fn sto084_dir_literal_roundtrip_disk() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let d = Term::Literal(Literal {
        lexical: "abc".into(),
        datatype: None,
        lang: Some("en".into()),
        dir: Some(BaseDir::Ltr),
    });
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(nn("http://e/s"), "http://e/p", d.clone()))
            .unwrap();
        // 同 lexical+lang 无 dir 者须分立（dir 参与判等键）
        tx.insert(&quad(nn("http://e/s"), "http://e/p", lit_lang("abc", "en")))
            .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let got: Vec<_> = g.quads(Some(&nn("http://e/s")), None, None).collect();
    assert_eq!(got.len(), 2, "dir 须参与判等键");
    assert!(got.iter().any(|q| q.o == d), "dir 落盘丢失（Debt #66）");
}

// 覆盖:测试设计§2.5 STO-085（inline 长度带 dt 字面量：≤22B 走 inline 槽也须保 dt——
// 旧病：inline 路径只带 lexical，dt 静默丢失）
#[test]
fn sto085_inline_typed_literal_keeps_datatype() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(
            nn("http://e/s"),
            "http://e/p",
            lit_dt("1", XSD_INTEGER),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let got: Vec<_> = g
        .quads(None, None, Some(&lit_dt("1", XSD_INTEGER)))
        .collect();
    assert_eq!(got.len(), 1, "inline typed literal 点查须保 dt 命中");
    let all: Vec<_> = g.quads(Some(&nn("http://e/s")), None, None).collect();
    assert_eq!(all[0].o, lit_dt("1", XSD_INTEGER));
}

// 覆盖:测试设计§2.5 STO-086（triple term disk 写读全链——含嵌套 triple 与 subject 位）
#[test]
fn sto086_triple_term_disk_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let inner = tt(nn("http://e/s"), "http://e/p", nn("http://e/o"));
    let nested = tt(inner.clone(), "http://e/q", lit_dt("7", XSD_INTEGER));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(nn("http://e/r1"), RDF_REIFIES, inner.clone()))
            .unwrap();
        tx.insert(&quad(nn("http://e/r2"), RDF_REIFIES, nested.clone()))
            .unwrap();
        // subject 位 triple term
        tx.insert(&quad(inner.clone(), "http://e/mentioned", nn("http://e/x")))
            .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 3);
    let r1: Vec<_> = g.quads(Some(&nn("http://e/r1")), None, None).collect();
    assert_eq!(r1[0].o, inner, "triple term 结构还原（含字面量成员保真）");
    let r2: Vec<_> = g.quads(Some(&nn("http://e/r2")), None, None).collect();
    assert_eq!(r2[0].o, nested, "嵌套 triple 还原");
    let by_s: Vec<_> = g.quads(Some(&inner), None, None).collect();
    assert_eq!(by_s.len(), 1, "subject 位 triple term 点查");
}

// 覆盖:测试设计§2.5 STO-087（triple term 判等键：同构幂等单条，异构分立）
#[test]
fn sto087_triple_term_identity_key() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let t1 = tt(nn("http://e/s"), "http://e/p", nn("http://e/o"));
    let t2 = tt(nn("http://e/s"), "http://e/p", nn("http://e/o2"));
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx
            .insert(&quad(nn("http://e/r"), RDF_REIFIES, t1.clone()))
            .unwrap());
        assert!(
            !tx.insert(&quad(nn("http://e/r"), RDF_REIFIES, t1.clone()))
                .unwrap(),
            "同构 triple 幂等"
        );
        assert!(tx
            .insert(&quad(nn("http://e/r"), RDF_REIFIES, t2.clone()))
            .unwrap());
        tx.commit().unwrap();
    }
    assert_eq!(ds.default_graph().unwrap().len(), 2);
}

// 覆盖:测试设计§2.5 STO-088（WAL 崩溃恢复面：lang + triple term 已提交未 checkpoint
// 重开回放保真——DictEntry 帧文本路径）
#[test]
fn sto088_wal_recovery_preserves_lang_and_triple() {
    let dir = tempfile::tempdir().unwrap();
    let t1 = tt(nn("http://e/s"), "http://e/p", lit_lang("bonjour", "fr"));
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[
            quad(nn("http://e/a"), "http://e/p", lit_lang("hello", "en")),
            quad(nn("http://e/r"), RDF_REIFIES, t1.clone()),
        ])
        .unwrap();
        // 不 checkpoint 直接 drop（模拟崩溃：仅 WAL + str_store 落盘）
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 2, "WAL 回放恢复已提交数据");
        assert!(
            got.iter().any(|q| q.o == lit_lang("hello", "en")),
            "回放后 lang 保真"
        );
        assert!(got.iter().any(|q| q.o == t1), "回放后 triple term 保真");
    }
}

// 覆盖:测试设计§2.5 STO-089（SUPER_FMT_VERSION v4 断代：v3 目录显式拒绝，不静默误读）
#[test]
fn sto089_fmt_v3_dir_rejected() {
    let dir = tempfile::tempdir().unwrap();
    // 手工构造 fmt=3 superblock（双槽同写，crc 合法——版本拒绝须走显式分支）
    let sb = PageStore::create_or_open(&dir.path().join("superblock.dat")).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(b"RENA");
    body.extend_from_slice(&3u32.to_le_bytes()); // fmt v3
    body.extend_from_slice(&0u64.to_le_bytes()); // generation
    body.extend_from_slice(&1u32.to_le_bytes()); // tenant
    body.extend_from_slice(&0u64.to_le_bytes()); // last_ckpt
    for _ in 0..9 {
        body.extend_from_slice(&0u32.to_le_bytes());
    }
    sb.write_page(0, &body).unwrap();
    sb.write_page(1, &body).unwrap();
    sb.sync().unwrap();
    drop(sb);
    match DiskDataset::open(dir.path(), 1) {
        Err(StorageError::Corruption(m)) => {
            assert!(
                m.contains("格式版本不支持"),
                "v3 目录须显式断代拒绝，实得 {m}"
            )
        }
        other => panic!("v3 目录须拒绝，实得 {:?}", other.map(|_| "opened")),
    }
}

// 覆盖:测试设计§2.5 STO-090（reifier 形态端到端存储锚——3030 annotation smoke 的
// 存储层等价物：_:r rdf:reifies <<( s p o )>> + 注解内容 quad 双写双读）
#[test]
fn sto090_reifier_shape_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let reified = tt(
        nn("http://q1b.smoke/s"),
        "http://q1b.smoke/p",
        nn("http://q1b.smoke/o"),
    );
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(
            Term::BlankNode("_:r1".into()),
            RDF_REIFIES,
            reified.clone(),
        ))
        .unwrap();
        tx.insert(&quad(
            Term::BlankNode("_:r1".into()),
            "http://q1b.smoke/note",
            lit_lang("q1b-live", "en"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);
    // checkpoint 后重开（纯页 + str_store 路径，非 WAL 回放）
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 2);
    let got: Vec<_> = g
        .quads(Some(&Term::BlankNode("_:r1".into())), None, None)
        .collect();
    assert_eq!(got.len(), 2, "reifier 双 quad 重开保真");
    assert!(got.iter().any(|q| q.o == reified));
    assert!(got.iter().any(|q| q.o == lit_lang("q1b-live", "en")));
}

// 覆盖:测试设计§2.5 STO-091（xsd:string ≡ simple literal 判等键合一——程序化直插
// 非 canonical 输入下编码层归一兜底，Debt #39 面的编码侧防线）
#[test]
fn sto091_xsd_string_identity_merged() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(
            nn("http://e/s"),
            "http://e/p",
            Term::Literal(Literal {
                lexical: "abc".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        // 同 quad 携显式 xsd:string datatype = 同一逻辑 term → 幂等 false
        assert!(
            !tx.insert(&quad(
                nn("http://e/s"),
                "http://e/p",
                lit_dt("abc", "http://www.w3.org/2001/XMLSchema#string"),
            ))
            .unwrap(),
            "xsd:string 与 simple literal 同一 term（RDF 1.1 §3.3）"
        );
        tx.commit().unwrap();
    }
    assert_eq!(ds.default_graph().unwrap().len(), 1);
}
