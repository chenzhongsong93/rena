//! 批 CE Wave 2a（P3 #15 移门回拉，ADR-009 兑现 + ADR-CE8）：triple term
//! 真编码测试（STO-173~185，测试设计 §2.5 批 CE-B 补充段）——56B 外置表 +
//! reifier 反查索引双引擎 + fmt v5 断代与迁移面。

use rena_rdf::encoded::EncodedTerm;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::sync::Arc;

const EX: &str = "http://e/";
const REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{s}")))
}
fn nn_pred(s: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{s}"))
}
fn lit(v: &str) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}
fn tt(s: Term, p: &str, o: Term) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(s, nn_pred(p), o)))
}
/// `r rdf:reifies tt` quad
fn reifies_quad(r: &str, triple: Term) -> Quad {
    Quad {
        g: None,
        s: nn(r),
        p: NamedNode::new(REIFIES),
        o: triple,
    }
}

// 覆盖:§2.5 STO-173
#[test]
fn sto173_tt_record_layout_roundtrip() {
    use rena_storage::node::TtRecord;
    let rec = TtRecord {
        s_hash: 0x11223344556677889900AABBCCDDEEFF,
        p_hash: 0x2,
        o_hash: 0x3,
        flags: (2u64 << 8) | (3u64 << 10), // s=Literal, o=Triple
    };
    let bytes = rec.to_bytes();
    assert_eq!(bytes.len(), 56, "56B 布局钉版");
    let back = TtRecord::from_bytes(&bytes);
    assert_eq!(back, rec);
    assert_eq!(back.s_kind(), 2);
    assert_eq!(back.o_kind(), 3);
}

// 覆盖:§2.5 STO-174
#[test]
fn sto174_disk_tt_roundtrip_all_member_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let inner = tt(nn("a"), "p", nn("b"));
    let cases = [
        tt(nn("s1"), "p", nn("o1")),                        // NN/NN
        tt(Term::BlankNode("_:bn1".into()), "p", lit("v")), // BN/Literal
        tt(inner.clone(), "p", nn("o2")),                   // 嵌套 s
        tt(nn("s2"), "p", inner),                           // 嵌套 o
    ];
    {
        let mut tx = ds.begin_write().unwrap();
        for (i, t) in cases.iter().enumerate() {
            tx.insert(&Quad {
                g: None,
                s: nn(&format!("host{i}")),
                p: nn_pred("holds"),
                o: t.clone(),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let quads: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(quads.len(), 4);
    for (i, t) in cases.iter().enumerate() {
        assert!(
            quads
                .iter()
                .any(|q| q.s == nn(&format!("host{i}")) && q.o == *t),
            "case {i} 往返值等（56B 表权威解码）"
        );
    }
}

// 覆盖:§2.5 STO-175
#[test]
fn sto175_v5_strings_no_t_frame() {
    // v5：triple term 原文不落 strings 表（T 帧退役实证）——经 tt 表解码
    // 仍逐字正确（strings 面内部不可见，本锚以「重启后 decode 正常 + 既有
    // STO-082~091 面全绿」为行为证据）
    let dir = tempfile::tempdir().unwrap();
    let t = tt(nn("a"), "p", nn("b"));
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: nn("h"),
            p: nn_pred("holds"),
            o: t.clone(),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    // 重启后读回（tt.dat 重建路径）
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let g = ds.default_graph().unwrap();
    let quads: Vec<_> = g.quads(None, None, None).collect();
    assert!(quads.iter().any(|q| q.o == t), "重启后 tt 表重建解码");
}

// 覆盖:§2.5 STO-176
#[test]
fn sto176_nested_triple_three_levels() {
    let dir = tempfile::tempdir().unwrap();
    let l1 = tt(nn("a"), "p", nn("b"));
    let l2 = tt(l1.clone(), "p2", nn("c"));
    let l3 = tt(l2.clone(), "p3", lit("deep"));
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: nn("h"),
            p: nn_pred("holds"),
            o: l3.clone(),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    let quads: Vec<_> = g.quads(None, None, None).collect();
    assert!(quads.iter().any(|q| q.o == l3), "三层嵌套往返值等");
}

// 覆盖:§2.5 STO-177
#[test]
fn sto177_reifier_index_memory_engine() {
    let ds = MemoryDataset::new(1);
    let t = tt(nn("a"), "p", nn("b"));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r1", t.clone())).unwrap();
        tx.insert(&reifies_quad("r2", t.clone())).unwrap();
        tx.commit().unwrap();
    }
    let reifiers = ds.reifiers_of(&t).expect("mem 引擎有索引");
    assert_eq!(reifiers.len(), 2);
    assert!(reifiers.contains(&nn("r1")) && reifiers.contains(&nn("r2")));
    // 摘除
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&reifies_quad("r1", t.clone())).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(ds.reifiers_of(&t).unwrap(), vec![nn("r2")]);
}

// 覆盖:§2.5 STO-178
#[test]
fn sto178_reifier_index_disk_persist_restart() {
    let dir = tempfile::tempdir().unwrap();
    let t = tt(nn("a"), "p", nn("b"));
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r1", t.clone())).unwrap();
        tx.commit().unwrap();
    }
    // 重启持久（rix.dat 重建）
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let reifiers = ds.reifiers_of(&t).expect("disk 引擎有索引");
    assert_eq!(reifiers, vec![nn("r1")], "重启后 reifier 反查持久");
}

// 覆盖:§2.5 STO-179
#[test]
fn sto179_reifier_attach_idempotent() {
    let ds = MemoryDataset::new(1);
    let t = tt(nn("a"), "p", nn("b"));
    for _ in 0..2 {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r1", t.clone())).unwrap(); // 第二次幂等 false
        tx.commit().unwrap();
    }
    assert_eq!(ds.reifiers_of(&t).unwrap().len(), 1, "重复挂接幂等");
}

// 覆盖:§2.5 STO-180
#[test]
fn sto180_fmt_v5_rejects_v4_dir_and_legacy_arm() {
    // v4 目录构造：直接写 v4 superblock（双槽 fmt=4）
    let dir = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(dir.path(), 1, 4, 0, 0, &[], &[], false).unwrap();
    // 正常打开 fail-closed 拒开
    let err = match DiskDataset::open(dir.path(), 1) {
        Ok(_) => panic!("v4 目录拒开"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("格式版本不支持"), "{err}");
    // legacy 只读臂可开 + 写拒止
    let ro = DiskDataset::open_legacy_v4_readonly(dir.path(), 1).expect("legacy 臂打开");
    assert!(ro.begin_write().is_err(), "legacy 只读臂 begin_write 拒止");
}

// 覆盖:§2.5 STO-181
#[test]
fn sto181_reifier_detach_disk() {
    let dir = tempfile::tempdir().unwrap();
    let t = tt(nn("a"), "p", nn("b"));
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r1", t.clone())).unwrap();
        tx.insert(&reifies_quad("r2", t.clone())).unwrap();
        tx.commit().unwrap();
    }
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&reifies_quad("r2", t.clone())).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(ds.reifiers_of(&t).unwrap(), vec![nn("r1")], "摘除生效");
    // 摘除持久（rix rewrite 面）
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.reifiers_of(&t).unwrap(), vec![nn("r1")], "摘除重启持久");
}

// 覆盖:§2.5 STO-182
#[test]
fn sto182_reifier_query_none_for_unindexed_engines() {
    // 契约面：无索引实现 = None（缺省臂）——RaftDataset 等委托面不在本测；
    // 双引擎有索引 = Some
    let ds = MemoryDataset::new(1);
    assert_eq!(ds.reifiers_of(&tt(nn("x"), "p", nn("y"))), Some(vec![]));
}

// 覆盖:§2.5 STO-183
#[test]
fn sto183_reifies_predicate_non_triple_object_no_attach() {
    let ds = MemoryDataset::new(1);
    let plain = nn("notATriple");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r1", plain.clone())).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(ds.reifiers_of(&plain), Some(vec![]), "非 triple 宾语不挂接");
}

// 覆盖:§2.5 STO-184
#[test]
fn sto184_existing_tt_behavior_v5_zero_regression() {
    // 既有行为面在 v5 下的等价锁（批 Q1/Q1b/Q2 的 SPQ/STO 面全量跑在
    // workspace 门禁内——本锚为磁盘 roundtrip + 查询代表性形态）
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let annotated = tt(nn("s"), "p", nn("o"));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&reifies_quad("r", annotated.clone())).unwrap();
        tx.insert(&Quad {
            g: None,
            s: nn("r"),
            p: nn_pred("confidence"),
            o: lit("0.9"),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.quads(None, None, None).count(), 2);
    assert_eq!(ds.reifiers_of(&annotated).unwrap(), vec![nn("r")]);
}

// 覆盖:§2.5 STO-185
#[test]
fn sto185_encodedterm_40b_layout_unchanged() {
    // ADR-CE8：40B 布局不变 + 结构哈希即表键（句柄）——同 triple 同键
    let t1 = tt(nn("a"), "p", nn("b"));
    let t2 = tt(nn("a"), "p", nn("b"));
    let salt = rena_rdf::encoded::tenant_salt(1);
    let e1 = EncodedTerm::encode(&t1, &salt).unwrap();
    let e2 = EncodedTerm::encode(&t2, &salt).unwrap();
    assert_eq!(e1, e2, "同构同键（判等键 = 表键）");
    assert_eq!(std::mem::size_of::<EncodedTerm>(), 40, "40B 布局不变断言");
}

// ---------------------------------------------------------------------------
// migrate 路径（合成 v4 目录 → legacy 只读臂 → v5 重写对拍）
// ---------------------------------------------------------------------------

/// 合成 v4 数据目录（真实 v4 布局最小件：fmt=4 superblock + NodeStore legacy
/// 编码槽/字符串 + WAL 已提交流承载 quads——与 v4 二进制产物的恢复面同构）
fn synthesize_v4_dir(dir: &std::path::Path, quads: &[Quad]) {
    use rena_rdf::encoded::{frame_text, tenant_salt};
    use rena_rdf::term::Term as T;
    use rena_storage::index::DEFAULT_GRAPH;
    use rena_storage::node::NodeStore;
    use rena_storage::page::PageStore;
    use rena_storage::wal::{Wal, WalOp};
    // superblock fmt=4 双槽
    let sb = PageStore::create_or_open(&dir.join("superblock.dat")).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(b"RENA");
    body.extend_from_slice(&4u32.to_le_bytes());
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&1u64.to_le_bytes()); // last_ckpt=1（提交后态）
    for _ in 0..9 {
        body.extend_from_slice(&0u32.to_le_bytes());
    }
    sb.write_page(0, &body).unwrap();
    sb.write_page(1, &body).unwrap();
    sb.sync().unwrap();
    // A complete legacy storage directory includes empty checkpoint files even
    // when all data is still in WAL. Read-only opening must never create them.
    for file in [
        "spo.dat",
        "pos.dat",
        "osp.dat",
        "gspo.dat",
        "gosp.dat",
        "ifa_out.dat",
        "ifa_in.dat",
        "edge_page.dat",
        "vertex_offset.dat",
    ] {
        PageStore::create_or_open(&dir.join(file)).unwrap();
    }
    // NodeStore legacy（T 帧写入面）+ WAL
    let nodes = NodeStore::open_legacy_v4(dir, tenant_salt(1)).unwrap();
    let salt = tenant_salt(1);
    let (wal, _, _) = Wal::open(&dir.join("wal.log")).unwrap();
    let mut recs = Vec::new();
    for q in quads {
        let encode_one = |t: &T, wal: &Wal, dict_logged: &mut Vec<u64>| {
            let id = nodes.encode_term(t).unwrap();
            if !dict_logged.contains(&id) {
                let enc = EncodedTerm::encode(t, &salt).unwrap();
                let text = match t {
                    T::NamedNode(n) => Some(n.0.clone()),
                    T::BlankNode(b) => Some(b.clone()),
                    _ => Some(frame_text(t)),
                };
                wal.append(
                    1,
                    &WalOp::DictEntry {
                        id,
                        encoded: enc.to_bytes(),
                        text,
                    },
                )
                .unwrap();
                dict_logged.push(id);
            }
            id
        };
        let mut logged = Vec::new();
        let g = match &q.g {
            Some(gn) => encode_one(&T::NamedNode(gn.clone()), &wal, &mut logged),
            None => DEFAULT_GRAPH,
        };
        let s = encode_one(&q.s, &wal, &mut logged);
        let p = encode_one(&T::NamedNode(q.p.clone()), &wal, &mut logged);
        let o = encode_one(&q.o, &wal, &mut logged);
        recs.push((g, s, rena_rdf::dict::term_id_ordinal(p), o));
    }
    wal.append(1, &WalOp::InsertBatch(recs)).unwrap();
    wal.append(1, &WalOp::Commit).unwrap();
    wal.sync().unwrap();
    nodes.flush().unwrap();
}

// 覆盖:§2.5 STO-186
#[test]
fn sto186_migrate_v4_to_v5_parity_with_triple_terms() {
    let triple = tt(nn("a"), "p", nn("b"));
    let quads = vec![
        Quad {
            g: None,
            s: nn("h"),
            p: nn_pred("holds"),
            o: triple.clone(),
        },
        reifies_quad("r1", triple.clone()),
        Quad {
            g: None,
            s: nn("r1"),
            p: nn_pred("confidence"),
            o: lit("0.9"),
        },
        Quad {
            g: Some(nn_pred("g/named")),
            s: nn("ns"),
            p: nn_pred("np"),
            o: nn("no"),
        },
    ];
    let src = tempfile::tempdir().unwrap();
    synthesize_v4_dir(src.path(), &quads);
    // v4 拒开 + legacy 臂读取正确（T 帧旧路径）
    assert!(DiskDataset::open(src.path(), 1).is_err());
    let ro = DiskDataset::open_legacy_v4_readonly(src.path(), 1).unwrap();
    let g = ro.default_graph().unwrap();
    let mut got: Vec<_> = g.quads(None, None, None).collect();
    let named: Vec<_> = g.named_graphs().collect();
    for ng in &named {
        got.extend(g.quads_in_graph(ng, None, None, None));
    }
    assert_eq!(got.len(), 4, "legacy 臂 T 帧解码全量: {got:?}");
    assert!(got.iter().any(|q| q.o == triple), "triple term 经 T 帧还原");
    // reifier 反查在 legacy 重放面同样重建（replay_rix 臂）
    assert_eq!(ro.reifiers_of(&triple).unwrap(), vec![nn("r1")]);
    // v5 重写 + 多重集对拍（= migrate_cmd 的库面等价路径）
    let dst = tempfile::tempdir().unwrap();
    let d5 = DiskDataset::open(dst.path(), 1).unwrap();
    {
        let mut tx = d5.begin_write().unwrap();
        for q in &got {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    let g5 = d5.default_graph().unwrap();
    let mut back: Vec<_> = g5.quads(None, None, None).collect();
    for ng in &named {
        back.extend(g5.quads_in_graph(ng, None, None, None));
    }
    let mut a: Vec<String> = got.iter().map(|q| format!("{q:?}")).collect();
    let mut b: Vec<String> = back.iter().map(|q| format!("{q:?}")).collect();
    a.sort();
    b.sort();
    assert_eq!(a, b, "v4→v5 重写多重集对拍");
    assert_eq!(
        d5.reifiers_of(&triple).unwrap(),
        vec![nn("r1")],
        "v5 反查在位"
    );
}
