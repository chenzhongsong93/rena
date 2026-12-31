//! 批 BW oag 库层单测（测试设计 SSOT 批 BW 补充段——oag_ao 无编号段惯例维持）。
//!
//! spec：`specs/2026-09-03-batchbw-agentkg-design/spec.md` +
//! 批 BW2 定位处置 `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`。
//! 覆盖面（SSOT 段钉版，**批 BW2 起 = 纯机制面**）：八图 IRI 钉版（含 draft
//! 双段）/ is_agent_graph·draft_owner / write_target_allowed 全表（8 图 ×
//! 基线/显式授予）/ draft_upsert（幂等 + 权限拒）/ proposal 状态机全迁移
//!（submit→approve 三写对拍 / reject / 跨句柄「重启」续查 audit 图——
//! **批 BW2 ADR-BW2-4：Modify 用例改写为 reject 终决等价面**〔reject 后
//! draft 保留 + 修改 draft + 重提新 proposal 路径〕）/ parse_permissions
//! 语法 fail-closed / AgentSessionTable 生命周期 + context BFS（深度/截断界）。
//! **语义面用例**（turn 逐 quad 布局 / recall 窗口与过滤 / episodic 归档）
//! 随迁 `rena-agent-sdk/tests/sdk_memory.rs`（AGSDK-001~008——测试资产零废弃）。
//! **批 BZ（ADR-BZ5）追加**：resume 跨「重启」重钉——未开过 Err / open→close
//! →resume meta 逐字一致 + drift=None / 外部写后 drift=Some 且 current>recorded
//! / 幂等 / disk 新会话表模拟重启 + 钉扎冻结实效。

use rena_oag::memory::{
    draft_owner, draft_upsert, is_agent_graph, memory_graph_iri, review_proposal, submit_promote,
    AgentSessionMeta, AgentSessionTable, MemoryKind, ReviewDecision,
};
use rena_oag::permission::{
    check, parse_permissions, write_target_allowed, AgentPermissions, AgentScope,
};
use rena_oag::vocab;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::disk::DiskDataset;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn nnt(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn ag(local: &str) -> NamedNode {
    vocab::agent(local)
}

/// 默认图三元组（draft_upsert 输入形态——graph 字段会被重写为 draft 图）
fn triple_q(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nnt(s), nn(p), nnt(o))
}

fn meta_of(dataset: &str, agent_id: &str, session_id: &str) -> AgentSessionMeta {
    AgentSessionMeta {
        session_id: session_id.to_string(),
        agent_id: agent_id.to_string(),
        dataset: dataset.to_string(),
        snapshot_version: 0,
        created_at: "2026-09-03T00:00:00Z".to_string(),
        refreshed_at: "2026-09-03T00:00:00Z".to_string(),
    }
}

fn graph_count<D: Dataset>(ds: &D, g: &NamedNode) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(g, None, None, None)
        .count()
}

fn objects<D: Dataset>(ds: &D, g: &NamedNode, s: &Term, p: &NamedNode) -> Vec<Term> {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(g, Some(s), Some(p), None)
        .map(|q| q.o)
        .collect()
}

/// xsd:integer 词法断言（datatype 同串钉版）
fn assert_int(t: &Term, expect: u64) {
    let Term::Literal(l) = t else {
        panic!("期望 integer 字面量，实得 {t:?}");
    };
    assert_eq!(l.lexical, expect.to_string(), "integer 词法");
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some(XSD_INTEGER),
        "integer datatype"
    );
}

fn assert_datetime(t: &Term) {
    let Term::Literal(l) = t else {
        panic!("期望 dateTime 字面量，实得 {t:?}");
    };
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some(XSD_DATETIME),
        "dateTime datatype"
    );
}

// ---------------------------------------------------------------------------
// 1. 八图 IRI 钉版（ADR-BW1）
// ---------------------------------------------------------------------------

/// 八类 MemoryKind → IRI 逐字断言（含 draft 双段 `{ds}:draft:{agent}:{cmd}`）
#[test]
fn bw1_memory_graph_iri_pinned() {
    let ds = "wiki";
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Semantic).0,
        "urn:rena:agent:wiki:semantic"
    );
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Episodic).0,
        "urn:rena:agent:wiki:episodic"
    );
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Procedural).0,
        "urn:rena:agent:wiki:procedural"
    );
    assert_eq!(
        memory_graph_iri(
            ds,
            &MemoryKind::Draft {
                agent_id: "agent-a".into(),
                command_id: "cmd-1".into()
            }
        )
        .0,
        "urn:rena:agent:wiki:draft:agent-a:cmd-1"
    );
    assert_eq!(
        memory_graph_iri(
            ds,
            &MemoryKind::Session {
                session_id: "s-1-0".into()
            }
        )
        .0,
        "urn:rena:agent:wiki:session:s-1-0"
    );
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Audit).0,
        "urn:rena:agent:wiki:audit"
    );
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Derivation).0,
        "urn:rena:agent:wiki:derivation"
    );
    assert_eq!(
        memory_graph_iri(ds, &MemoryKind::Temporal).0,
        "urn:rena:agent:wiki:temporal"
    );
}

// ---------------------------------------------------------------------------
// 2. is_agent_graph / draft_owner
// ---------------------------------------------------------------------------

/// 同 ds 命中、异 ds / 非布局 IRI 不命中；draft_owner 解析正确
#[test]
fn bw2_is_agent_graph_and_draft_owner() {
    let ds = "wiki";
    let eight = vec![
        memory_graph_iri(ds, &MemoryKind::Semantic),
        memory_graph_iri(ds, &MemoryKind::Episodic),
        memory_graph_iri(ds, &MemoryKind::Procedural),
        memory_graph_iri(
            ds,
            &MemoryKind::Draft {
                agent_id: "agent-a".into(),
                command_id: "cmd-1".into(),
            },
        ),
        memory_graph_iri(
            ds,
            &MemoryKind::Session {
                session_id: "s-1-0".into(),
            },
        ),
        memory_graph_iri(ds, &MemoryKind::Audit),
        memory_graph_iri(ds, &MemoryKind::Derivation),
        memory_graph_iri(ds, &MemoryKind::Temporal),
    ];
    for iri in &eight {
        assert!(is_agent_graph(ds, iri), "{} 应属 wiki 布局", iri.0);
        // 异 ds（前缀含 ds 名）不命中
        assert!(!is_agent_graph("other", iri), "{} 不应属 other 布局", iri.0);
    }
    // 非布局 IRI：未知段 / 段数错 / 业务图
    for bad in [
        "urn:rena:agent:wiki:bogus",
        "urn:rena:agent:wiki:draft:only-agent",
        "urn:rena:agent:wiki:session:",
        "urn:rena:agent:wiki:draft::cmd",
        "http://ex/g",
        "urn:rena:agent:wikia:semantic", // 前缀歧义（wikia ≠ wiki）
    ] {
        assert!(!is_agent_graph(ds, &nn(bad)), "{bad} 不应命中");
    }
    // draft_owner：draft 布局 → Some(agentId)；其余 → None
    assert_eq!(
        draft_owner(
            ds,
            &memory_graph_iri(
                ds,
                &MemoryKind::Draft {
                    agent_id: "agent-a".into(),
                    command_id: "cmd-9".into()
                }
            )
        ),
        Some("agent-a".to_string())
    );
    for iri in eight {
        if draft_owner(ds, &iri).is_some() {
            assert_eq!(
                iri.0, "urn:rena:agent:wiki:draft:agent-a:cmd-1",
                "仅 draft 布局可解析 owner"
            );
        }
    }
    assert_eq!(draft_owner(ds, &nn("urn:rena:agent:other:draft:a:b")), None);
}

// ---------------------------------------------------------------------------
// 3./4. 语义面用例（turn 布局 / recall 窗口与 kinds）批 BW2 随迁
// rena-agent-sdk tests/sdk_memory.rs（AGSDK-001~005——资产零废弃）
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 5. write_target_allowed 全表（8 图 × 基线 None / Some(baseline) / 显式授予）
// ---------------------------------------------------------------------------

#[test]
fn bw5_write_target_allowed_matrix() {
    let ds = "wiki";
    let non_draft = vec![
        memory_graph_iri(ds, &MemoryKind::Semantic),
        memory_graph_iri(ds, &MemoryKind::Episodic),
        memory_graph_iri(ds, &MemoryKind::Procedural),
        memory_graph_iri(
            ds,
            &MemoryKind::Session {
                session_id: "s-1-0".into(),
            },
        ),
        memory_graph_iri(ds, &MemoryKind::Audit),
        memory_graph_iri(ds, &MemoryKind::Derivation),
        memory_graph_iri(ds, &MemoryKind::Temporal),
    ];
    let baseline = AgentPermissions::baseline();
    let mut explicit = AgentPermissions::baseline();
    explicit.grant("agent-a", [AgentScope::WriteDraft]);

    // 七张非 draft 图：三种权限形态恒 false
    for g in &non_draft {
        assert!(
            !write_target_allowed(None, "agent-a", ds, g),
            "基线 None 拒 {}",
            g.0
        );
        assert!(
            !write_target_allowed(Some(&baseline), "agent-a", ds, g),
            "Some(baseline) 拒 {}",
            g.0
        );
        assert!(
            !write_target_allowed(Some(&explicit), "agent-a", ds, g),
            "显式 WriteDraft 仍拒 {}",
            g.0
        );
    }
    // 自己的 draft：三种形态全 true
    let own = memory_graph_iri(
        ds,
        &MemoryKind::Draft {
            agent_id: "agent-a".into(),
            command_id: "c1".into(),
        },
    );
    assert!(
        write_target_allowed(None, "agent-a", ds, &own),
        "基线含 WriteDraft"
    );
    assert!(write_target_allowed(Some(&baseline), "agent-a", ds, &own));
    assert!(write_target_allowed(Some(&explicit), "agent-a", ds, &own));
    // 他人 draft：owner 段不匹配 → 恒 false（基线也拒——owner 防线先于 scope）
    let other = memory_graph_iri(
        ds,
        &MemoryKind::Draft {
            agent_id: "agent-b".into(),
            command_id: "c1".into(),
        },
    );
    assert!(
        !write_target_allowed(None, "agent-a", ds, &other),
        "他人 draft 基线拒"
    );
    assert!(!write_target_allowed(
        Some(&baseline),
        "agent-a",
        ds,
        &other
    ));
    assert!(!write_target_allowed(
        Some(&explicit),
        "agent-a",
        ds,
        &other
    ));
    // 显式空集（授予集不含 WriteDraft）→ 自己的 draft 也拒
    let mut empty = AgentPermissions::baseline();
    empty.grant("agent-a", std::iter::empty());
    assert!(
        !write_target_allowed(Some(&empty), "agent-a", ds, &own),
        "显式空集 = WriteDraft 不通过"
    );
}

// ---------------------------------------------------------------------------
// 6. draft_upsert（正常 + 幂等 + 权限拒）
// ---------------------------------------------------------------------------

#[test]
fn bw6_draft_upsert_and_permission() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-6-0");
    let quads = vec![
        triple_q("http://ex/s1", "http://ex/p", "http://ex/o1"),
        triple_q("http://ex/s2", "http://ex/p", "http://ex/o2"),
        triple_q("http://ex/s3", "http://ex/p", "http://ex/o3"),
    ];
    let (g, n) = draft_upsert(&ds, None, &meta, "cmd-1", quads.clone()).expect("draft");
    assert_eq!(
        g.0, "urn:rena:agent:wiki:draft:agent-a:cmd-1",
        "图 IRI 钉版"
    );
    assert_eq!(n, 3, "提交条数");
    assert_eq!(graph_count(&ds, &g), 3, "draft 图 3 条");
    // graph 字段重写：第一条 s/p/o 原样
    let first = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&g, Some(&quads[0].s), None, None)
        .next()
        .expect("quad");
    assert_eq!(first.g, Some(g.clone()), "graph 被重写为 draft 图");
    assert_eq!(first.o, quads[0].o, "s/p/o 原样");

    // 幂等二写：count 不变、内容零膨胀
    let (_, n2) = draft_upsert(&ds, None, &meta, "cmd-1", quads).expect("draft 重写");
    assert_eq!(n2, 3, "幂等重写 applied 口径不变");
    assert_eq!(graph_count(&ds, &g), 3, "幂等：内容零膨胀");

    // 权限拒绝：显式空集 → WriteDraft 不通过
    let mut perms = AgentPermissions::baseline();
    perms.grant("agent-a", std::iter::empty());
    let err = draft_upsert(
        &ds,
        Some(&perms),
        &meta,
        "cmd-2",
        vec![triple_q("http://ex/x", "http://ex/p", "http://ex/o")],
    )
    .unwrap_err();
    assert_eq!(err, "permission denied: WriteDraft");
    assert_eq!(
        graph_count(&ds, &nn("urn:rena:agent:wiki:draft:agent-a:cmd-2")),
        0,
        "拒绝后零残留"
    );
}

// ---------------------------------------------------------------------------
// 7. proposal 状态机全迁移（submit → approve → 再 review 拒——批 BW2
//    ADR-BW2-4：终决型，Modify 段摘除；reject 终决等价面见 bw8）
// ---------------------------------------------------------------------------

#[test]
fn bw7_proposal_full_lifecycle() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-7-0");
    let q1 = triple_q("http://ex/s1", "http://ex/p", "http://ex/o1");
    let q2 = triple_q("http://ex/s2", "http://ex/p", "http://ex/o2");
    let q3 = triple_q("http://ex/s3", "http://ex/p", "http://ex/o3");
    let (draft_g, _) = draft_upsert(
        &ds,
        None,
        &meta,
        "cmd-1",
        vec![q1.clone(), q2.clone(), q3.clone()],
    )
    .expect("draft");
    let pid = submit_promote(&ds, None, &meta, &draft_g, "语义补全").expect("submit");
    assert!(
        pid.0.starts_with("urn:rena:agent:proposal:"),
        "proposal IRI 形态"
    );

    // audit 图：Pending + tripleCount=3 + 提交面
    let audit_g = nn("urn:rena:agent:wiki:audit");
    let pid_term = nnt(&pid.0);
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Pending")],
        "提交即 Pending"
    );
    let tc = objects(&ds, &audit_g, &pid_term, &ag("tripleCount"));
    assert_eq!(tc.len(), 1);
    assert_int(&tc[0], 3);
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("draftGraph")),
        vec![nnt(&draft_g.0)]
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("submittedBy")),
        vec![lit("agent-a")]
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("summary")),
        vec![lit("语义补全")]
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("submittedAt")).len(),
        1
    );

    // 批 BW2（ADR-BW2-4）：Modify 摘除——submit 后直接 approve（终决型）
    // Approve annotate=true：semantic 3 条与 draft 逐条全等 + temporal 3 条
    // recordedAt + CommitRecord + 状态 Executed
    let sem_g = nn("urn:rena:agent:wiki:semantic");
    let temporal_g = nn("urn:rena:agent:wiki:temporal");
    assert_eq!(graph_count(&ds, &sem_g), 0);
    let out = review_proposal(
        &ds,
        "wiki",
        &pid,
        ReviewDecision::Approve {
            annotate: true,
            by: "reviewer".into(),
        },
    )
    .expect("approve");
    assert_eq!(out.state, "Executed");
    assert_eq!(out.triple_count, 3, "promote 条数");
    // semantic 与 draft 逐条全等
    let sort_key = |q: &Quad| (term_key(&q.s), q.p.0.clone(), term_key(&q.o));
    let mut sem: Vec<(String, String, String)> = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&sem_g, None, None, None)
        .map(|q| sort_key(&q))
        .collect();
    sem.sort();
    let mut expect = vec![sort_key(&q1), sort_key(&q2), sort_key(&q3)];
    expect.sort();
    assert_eq!(sem, expect, "semantic 图与 draft 逐条全等（graph 重写）");
    // temporal：3 条 <<s p o>> agent:recordedAt
    let temporal: Vec<Quad> = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&temporal_g, None, None, None)
        .collect();
    assert_eq!(temporal.len(), 3, "temporal 注解条数全等");
    for q in &temporal {
        assert_eq!(q.p, ag("recordedAt"), "谓语 agent:recordedAt");
        assert_datetime(&q.o);
        let Term::Triple(tt) = &q.s else {
            panic!("temporal 主语须为 triple term，实得 {:?}", q.s);
        };
        let inner = (term_key(tt.s()), tt.p.0.clone(), term_key(tt.o()));
        assert!(expect.contains(&inner), "注解对象 ∈ promote 集");
    }
    // CommitRecord
    let commit = nnt(&format!("{}:commit", pid.0));
    assert_eq!(
        objects(&ds, &audit_g, &commit, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#CommitRecord")]
    );
    assert_eq!(
        objects(&ds, &audit_g, &commit, &ag("proposal")),
        vec![pid_term.clone()]
    );
    let ctc = objects(&ds, &audit_g, &commit, &ag("tripleCount"));
    assert_eq!(ctc.len(), 1);
    assert_int(&ctc[0], 3);
    assert_eq!(
        objects(&ds, &audit_g, &commit, &ag("annotated")),
        vec![lit_bool(true)]
    );
    assert_eq!(objects(&ds, &audit_g, &commit, &ag("committedAt")).len(), 1);
    // 状态迁移：Executed（Pending quad 已移除）
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Executed")]
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("decidedBy")),
        vec![lit("reviewer")]
    );
    assert_eq!(objects(&ds, &audit_g, &pid_term, &ag("decidedAt")).len(), 1);
    // draft 图保留（ADR-BW5：promote 后保留）
    assert_eq!(graph_count(&ds, &draft_g), 3);

    // 再 review → Err("already decided: Executed")
    let err = review_proposal(
        &ds,
        "wiki",
        &pid,
        ReviewDecision::Reject {
            reason: "反悔".into(),
            by: "reviewer".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err, "already decided: Executed");
}

fn term_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(tt) => format!("<<{} <{}> {}>>", term_key(tt.s()), tt.p.0, term_key(tt.o())),
    }
}

fn lit_bool(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: b.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    })
}

// ---------------------------------------------------------------------------
// 8. reject 路径 + 批 BW2 reject 终决等价面（reject 后 draft 保留 + 修改
//    draft + 重提新 proposal = 应用侧「打回修改」等价模式，ADR-BW2-4）
// ---------------------------------------------------------------------------

#[test]
fn bw8_reject_path() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-8-0");
    let (draft_g, _) = draft_upsert(
        &ds,
        None,
        &meta,
        "cmd-1",
        vec![
            triple_q("http://ex/s1", "http://ex/p", "http://ex/o1"),
            triple_q("http://ex/s2", "http://ex/p", "http://ex/o2"),
        ],
    )
    .expect("draft");
    let pid = submit_promote(&ds, None, &meta, &draft_g, "待审").expect("submit");
    let out = review_proposal(
        &ds,
        "wiki",
        &pid,
        ReviewDecision::Reject {
            reason: "证据不足".into(),
            by: "reviewer".into(),
        },
    )
    .expect("reject");
    assert_eq!(out.state, "Rejected");
    assert_eq!(out.triple_count, 0);
    let audit_g = nn("urn:rena:agent:wiki:audit");
    let pid_term = nnt(&pid.0);
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Rejected")]
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("rejectReason")),
        vec![lit("证据不足")],
        "reason 落 audit"
    );
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("decidedBy")),
        vec![lit("reviewer")]
    );
    assert_eq!(objects(&ds, &audit_g, &pid_term, &ag("decidedAt")).len(), 1);
    // semantic 零变化 + draft 保留
    assert_eq!(
        graph_count(&ds, &nn("urn:rena:agent:wiki:semantic")),
        0,
        "reject 后 semantic 零变化"
    );
    assert_eq!(graph_count(&ds, &draft_g), 2, "draft 保留");

    // —— 批 BW2（ADR-BW2-4）reject 终决等价面：打回修改 = reject + 修改
    //    draft + 重新 submit（Modify 轮次的应用侧等价模式）——
    // ① 修改 draft（删 1 条——应用直写自己 draft 图，begin_write 同通道）
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.remove(&Quad {
            g: Some(draft_g.clone()),
            ..triple_q("http://ex/s2", "http://ex/p", "http://ex/o2")
        })
        .expect("remove");
        tx.commit().expect("commit");
    }
    assert_eq!(graph_count(&ds, &draft_g), 1, "修改后 draft 余量");
    // ② 重提新 proposal（同 draft 图——新 pid，旧 pid 已 Rejected 不纠缠）
    let pid2 = submit_promote(&ds, None, &meta, &draft_g, "修改后重提").expect("resubmit");
    assert_ne!(pid2.0, pid.0, "重提 = 新 proposal IRI");
    let pid2_term = nnt(&pid2.0);
    assert_eq!(
        objects(&ds, &audit_g, &pid2_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Pending")],
        "重提即 Pending"
    );
    let tc = objects(&ds, &audit_g, &pid2_term, &ag("tripleCount"));
    assert_eq!(tc.len(), 1);
    assert_int(&tc[0], 1);
    // ③ approve → semantic = 修改后 draft 内容（旧 reject 不受影响）
    let out = review_proposal(
        &ds,
        "wiki",
        &pid2,
        ReviewDecision::Approve {
            annotate: false,
            by: "reviewer".into(),
        },
    )
    .expect("approve resubmitted");
    assert_eq!(out.state, "Executed");
    assert_eq!(out.triple_count, 1);
    let sem_g = nn("urn:rena:agent:wiki:semantic");
    assert_eq!(graph_count(&ds, &sem_g), 1, "promote 修改后 1 条");
    let sem: Vec<Term> = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(&sem_g, None, None, None)
        .map(|q| q.s)
        .collect();
    assert_eq!(
        sem,
        vec![nnt("http://ex/s1")],
        "semantic = 修改后留存三元组"
    );
    // 旧 proposal 终态不漂（Rejected 保持）
    assert_eq!(
        objects(&ds, &audit_g, &pid_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Rejected")],
        "旧 proposal 终态保持 Rejected"
    );
}

// ---------------------------------------------------------------------------
// 9. submit 边界（空 draft / 非 draft 布局 / 他人 draft / 未知 proposal——
//    批 BW2：Modify 零命中段随 Modify 摘除退役）
// ---------------------------------------------------------------------------

#[test]
fn bw9_submit_edge_cases() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-9-0");
    // 空 draft
    let (g_empty, n0) = draft_upsert(&ds, None, &meta, "cmd-empty", vec![]).expect("draft 空");
    assert_eq!(n0, 0);
    let err = submit_promote(&ds, None, &meta, &g_empty, "空").unwrap_err();
    assert_eq!(err, "draft graph is empty");
    // 非 draft 布局（semantic 图 IRI）
    let sem_g = memory_graph_iri("wiki", &MemoryKind::Semantic);
    let err = submit_promote(&ds, None, &meta, &sem_g, "越权直提").unwrap_err();
    assert!(err.contains("not an agent draft graph"), "实测错误：{err}");
    // 他人 draft
    let meta_b = meta_of("wiki", "agent-b", "s-9-1");
    let (g_b, _) = draft_upsert(
        &ds,
        None,
        &meta_b,
        "cmd-b",
        vec![triple_q("http://ex/bs", "http://ex/p", "http://ex/bo")],
    )
    .expect("draft b");
    let err = submit_promote(&ds, None, &meta, &g_b, "冒名提交").unwrap_err();
    assert!(err.contains("not owned"), "实测错误：{err}");
    // 未知 proposal
    let err = review_proposal(
        &ds,
        "wiki",
        &nn("urn:rena:agent:proposal:1-1"),
        ReviewDecision::Reject {
            reason: "x".into(),
            by: "r".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err, "proposal not found");
}

// ---------------------------------------------------------------------------
// 10. 跨句柄「重启」：proposal 状态持久在 audit 图（非内存态）
// ---------------------------------------------------------------------------

#[test]
fn bw10_proposal_survives_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let q1 = triple_q("http://ex/s1", "http://ex/p", "http://ex/o1");
    let q2 = triple_q("http://ex/s2", "http://ex/p", "http://ex/o2");
    let pid = {
        let ds = DiskDataset::open(dir.path(), 1).expect("open");
        let meta = meta_of("wiki", "agent-a", "s-10-0");
        let (g, _) =
            draft_upsert(&ds, None, &meta, "cmd-1", vec![q1.clone(), q2.clone()]).expect("draft");
        submit_promote(&ds, None, &meta, &g, "跨重启提案").expect("submit")
    }; // 句柄关闭（「重启」）
    let ds2 = DiskDataset::open(dir.path(), 1).expect("reopen");
    // 新句柄仍能从 audit 图读到 Pending 状态并继续决策
    let out = review_proposal(
        &ds2,
        "wiki",
        &pid,
        ReviewDecision::Approve {
            annotate: true,
            by: "reviewer".into(),
        },
    )
    .expect("跨句柄 approve");
    assert_eq!(out.state, "Executed");
    assert_eq!(out.triple_count, 2);
    assert_eq!(graph_count(&ds2, &nn("urn:rena:agent:wiki:semantic")), 2);
    assert_eq!(graph_count(&ds2, &nn("urn:rena:agent:wiki:temporal")), 2);
}

// ---------------------------------------------------------------------------
// 11. parse_permissions 语法与 fail-closed
// ---------------------------------------------------------------------------

#[test]
fn bw11_parse_permissions() {
    let text = "# 注释行\n\nagent-a=WriteDraft,ReadMemory\nagent-b=SubmitPromote\n";
    let p = parse_permissions(text).expect("parse");
    // 显式授予集判定（全量替代基线）
    assert!(check(Some(&p), "agent-a", AgentScope::WriteDraft));
    assert!(check(Some(&p), "agent-a", AgentScope::ReadMemory));
    assert!(
        !check(Some(&p), "agent-a", AgentScope::WriteSession),
        "授予集不含 WriteSession → false（显式替代）"
    );
    assert!(check(Some(&p), "agent-b", AgentScope::SubmitPromote));
    assert!(!check(Some(&p), "agent-b", AgentScope::WriteDraft));
    // 未列 agent → 基线集
    assert!(check(Some(&p), "agent-c", AgentScope::WriteDraft));
    assert!(check(Some(&p), "agent-c", AgentScope::WriteSession));
    assert!(!check(Some(&p), "agent-c", AgentScope::DirectWriteSemantic));
    // None → 基线集
    assert!(check(None, "agent-x", AgentScope::SubmitPromote));
    assert!(
        !check(None, "agent-x", AgentScope::DirectWriteSemantic),
        "DirectWriteSemantic 恒不在基线"
    );

    // DirectWriteSemantic → Err（v1 无授予通道）
    assert_eq!(
        parse_permissions("agent-d=DirectWriteSemantic").unwrap_err(),
        "DirectWriteSemantic is not grantable in v1"
    );
    // 未知 scope / 缺 = / 空 agentId → Err
    assert!(parse_permissions("agent-d=Bogus").is_err());
    assert!(parse_permissions("agent-d").is_err());
    assert!(parse_permissions("=WriteDraft").is_err());
    assert!(parse_permissions("agent-d=WriteDraft,,ReadMemory").is_err());
}

// ---------------------------------------------------------------------------
// 12. AgentSessionTable 生命周期 + context BFS
// ---------------------------------------------------------------------------

#[test]
fn bw12_session_table_lifecycle_and_context() {
    let ds = MemoryDataset::new(1);
    let table = AgentSessionTable::new();
    assert!(table.is_empty());

    // open：session_id 形态 + 版本记录 + session 图首条
    let meta = table.open(&ds, "wiki", "agent-a").expect("open");
    assert!(
        meta.session_id.starts_with("s-"),
        "session_id 形态：{}",
        meta.session_id
    );
    assert_eq!(meta.agent_id, "agent-a");
    assert_eq!(meta.snapshot_version, 0, "开库零提交时版本 0");
    assert_eq!(table.len(), 1);
    let got = table.get(&meta.session_id).expect("get");
    assert_eq!(got.agent_id, "agent-a");
    let session_g = memory_graph_iri(
        "wiki",
        &MemoryKind::Session {
            session_id: meta.session_id.clone(),
        },
    );
    let subj = nnt(&session_g.0);
    assert_eq!(
        objects(&ds, &session_g, &subj, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#Session")],
        "session 图首条 type"
    );
    assert_eq!(
        objects(&ds, &session_g, &subj, &ag("agentId")),
        vec![lit("agent-a")]
    );
    assert_eq!(objects(&ds, &session_g, &subj, &ag("openedAt")).len(), 1);
    let sv = objects(&ds, &session_g, &subj, &ag("snapshotVersion"));
    assert_eq!(sv.len(), 1);
    assert_int(&sv[0], 0);

    // 外部写推进版本 → refresh 版本推进 + refreshedAt 单条
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&triple_q("http://ex/warm", "http://ex/p", "http://ex/o"))
            .expect("insert");
        tx.commit().expect("commit");
    }
    let v0 = meta.snapshot_version;
    let meta2 = table.refresh(&ds, &meta.session_id).expect("refresh");
    assert!(meta2.snapshot_version > v0, "refresh 后版本推进");
    let refreshed = objects(&ds, &session_g, &subj, &ag("refreshedAt"));
    assert_eq!(
        refreshed.len(),
        1,
        "refreshedAt remove 旧 + insert 新 = 单条"
    );
    assert_datetime(&refreshed[0]);
    assert_eq!(
        table.get(&meta.session_id).unwrap().snapshot_version,
        meta2.snapshot_version
    );

    // 未知会话：refresh/context → Err
    assert!(table.refresh(&ds, "s-nope").is_err());
    assert!(table.context("s-nope", &nn("http://ex/a"), 1, 10).is_err());

    // context BFS：a→b→c 链 + d 孤立（默认图——pinned 视图数据面）
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&triple_q("http://ex/a", "http://ex/link", "http://ex/b"))
            .expect("insert");
        tx.insert(&triple_q("http://ex/b", "http://ex/link", "http://ex/c"))
            .expect("insert");
        tx.insert(&Quad::triple(
            nnt("http://ex/d"),
            nn("http://ex/name"),
            lit("D"),
        ))
        .expect("insert");
        tx.commit().expect("commit");
    }
    // Wave 2 MVCC 升级后，MemoryDataset 默认图快照亦与磁盘引擎一致冻结：未 refresh 前新提交不可见
    let pre_refresh = table
        .context(&meta.session_id, &nn("http://ex/a"), 2, 10_000)
        .expect("context before refresh");
    assert!(
        pre_refresh.edges.is_empty(),
        "未 refresh 前旧 pinned 快照应冻结隔离新提交"
    );
    table
        .refresh(&ds, &meta.session_id)
        .expect("refresh before context");
    let res = table
        .context(&meta.session_id, &nn("http://ex/a"), 2, 10_000)
        .expect("context");
    assert!(!res.truncated);
    assert_eq!(res.edges.len(), 2, "a→b→c 两跳两边");
    let iris: Vec<String> = res
        .nodes
        .iter()
        .filter_map(|t| match t {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    for want in ["http://ex/a", "http://ex/b", "http://ex/c"] {
        assert!(iris.iter().any(|i| i == want), "BFS 收 {want}");
    }
    assert!(!iris.iter().any(|i| i == "http://ex/d"), "d 孤立不收");

    // depth > 3 → Err
    assert!(table
        .context(&meta.session_id, &nn("http://ex/a"), 4, 100)
        .is_err());
    // limit 越界 → Err（0 / 10_001）
    assert!(table
        .context(&meta.session_id, &nn("http://ex/a"), 1, 0)
        .is_err());
    assert!(table
        .context(&meta.session_id, &nn("http://ex/a"), 1, 10_001)
        .is_err());
    // limit 触发截断：1 边即停 + truncated
    let res = table
        .context(&meta.session_id, &nn("http://ex/a"), 2, 1)
        .expect("context");
    assert!(res.truncated, "limit=1 截断");
    assert_eq!(res.edges.len(), 1);

    // close：表摘除、session 图数据保留
    assert!(table.close(&meta.session_id));
    assert!(table.get(&meta.session_id).is_none());
    assert!(!table.close(&meta.session_id), "重复 close false");
    assert!(table.is_empty());
    assert!(
        graph_count(&ds, &session_g) >= 4,
        "close 后 session 图数据保留"
    );
}

#[test]
fn bw12b_close_dataset_removes_only_matching_sessions() {
    let wiki = MemoryDataset::new(1);
    let other = MemoryDataset::new(1);
    let table = AgentSessionTable::new();
    let w1 = table.open(&wiki, "wiki", "a1").expect("wiki session 1");
    let w2 = table.open(&wiki, "wiki", "a2").expect("wiki session 2");
    let o1 = table.open(&other, "other", "a3").expect("other session");
    assert_eq!(table.close_dataset("wiki").expect("close wiki"), 2);
    assert!(table.get(&w1.session_id).is_none());
    assert!(table.get(&w2.session_id).is_none());
    assert!(table.get(&o1.session_id).is_some());
    assert_eq!(
        table.close_dataset("wiki").expect("repeat close wiki"),
        0,
        "重复清理幂等"
    );
}

// ---------------------------------------------------------------------------
// 13. 批 BZ（ADR-BZ5）resume：未开过 Err + open→close→resume 全链
//     + drift 两态 + 幂等（内存引擎）
// ---------------------------------------------------------------------------

#[test]
fn bw13_resume_roundtrip_drift_idempotent() {
    let ds = MemoryDataset::new(1);
    let table = AgentSessionTable::new();

    // ① 未开过的会话 → Err「session not found / never opened」（resume 不
    //    是 open 的别名，不凭空造会话）
    let err = table.resume(&ds, "wiki", "s-never").unwrap_err();
    assert!(
        err.contains("session not found / never opened"),
        "实测错误：{err}"
    );

    // ② open → close（表摘除，session 图记录持久）→ resume：resumed=true
    //    + meta 与 open 逐字一致 + drift=None（无外部写——open 簿记提交
    //    恰 recorded+1，drift_of 吸收）
    let meta = table.open(&ds, "wiki", "agent-a").expect("open");
    assert!(table.close(&meta.session_id));
    let out = table.resume(&ds, "wiki", &meta.session_id).expect("resume");
    assert!(out.resumed, "表内缺席 → 本次重钉入表");
    assert_eq!(out.meta, meta, "resume 重建 meta 与 open 逐字一致");
    assert_eq!(out.drift, None, "无外部写 → 无 drift");
    assert_eq!(table.len(), 1, "resume 重钉入表");

    // ③ 幂等：连调第二次 resumed=false，meta/drift 不变
    let out2 = table
        .resume(&ds, "wiki", &meta.session_id)
        .expect("resume 幂等");
    assert!(!out2.resumed, "表内已活 → 幂等不重钉");
    assert_eq!(out2.meta, meta);
    assert_eq!(out2.drift, None);

    // ④ close → 外部写 commit → resume：drift=Some((recorded, current))
    //    且 current > recorded
    assert!(table.close(&meta.session_id));
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&triple_q("http://ex/x", "http://ex/p", "http://ex/y"))
            .expect("insert");
        tx.commit().expect("commit");
    }
    let out3 = table
        .resume(&ds, "wiki", &meta.session_id)
        .expect("resume drift");
    assert!(out3.resumed);
    let Some((Some(recorded), Some(current))) = out3.drift else {
        panic!(
            "外部写后 drift 应 Some((Some, Some))，实得 {:?}",
            out3.drift
        );
    };
    assert!(
        current > recorded,
        "current {current} > recorded {recorded}"
    );
    assert_eq!(recorded, meta.snapshot_version, "recorded = open 记录版本");
    assert_eq!(
        Some(current),
        ds.committed_version(),
        "current = 当前已提交版本"
    );

    // ⑤ drift 后幂等臂如实呈报：表内已活，drift 仍 Some（表内钉扎版本
    //    vs 当前 committed_version 同口径）
    let out4 = table
        .resume(&ds, "wiki", &meta.session_id)
        .expect("resume 幂等 drift");
    assert!(!out4.resumed);
    assert_eq!(out4.drift, out3.drift, "幂等臂 drift 与重钉臂同值");

    // 异 ds 名幂等 → Err（会话归属校验）
    let err = table.resume(&ds, "other", &meta.session_id).unwrap_err();
    assert!(err.contains("与请求 other 不符"), "实测错误：{err}");
}

// ---------------------------------------------------------------------------
// 14. 批 BZ（ADR-BZ5）resume：disk 引擎「模拟重启」——新会话表 + 同
//     dataset → resume 成功（跨进程语义锚）+ 钉扎冻结实效
// ---------------------------------------------------------------------------

#[test]
fn bw14_resume_disk_simulated_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("open");
    let (sid, meta0) = {
        let table1 = AgentSessionTable::new();
        let meta = table1.open(&ds, "wiki", "agent-a").expect("open");
        assert_eq!(table1.len(), 1);
        (meta.session_id.clone(), meta)
    }; // table1 drop（进程级钉扎全失——模拟重启；session 图记录持久在盘）

    // 新会话表 + 同 dataset → resume 跨「重启」重钉成功
    let table2 = AgentSessionTable::new();
    assert!(table2.is_empty(), "新表空态启动（钉扎不跨进程）");
    let out = table2.resume(&ds, "wiki", &sid).expect("resume 跨重启");
    assert!(out.resumed, "重启后表内缺席 → 重钉");
    assert_eq!(out.meta, meta0, "重建 meta 与重启前逐字一致");
    assert_eq!(out.drift, None, "无外部写 → 无 drift");

    // 「重启」后外部写 commit → 幂等臂 drift 如实 Some 且 current > recorded
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&triple_q(
            "http://ex/post-restart",
            "http://ex/p",
            "http://ex/v",
        ))
        .expect("insert");
        tx.commit().expect("commit");
    }
    let out2 = table2.resume(&ds, "wiki", &sid).expect("幂等 resume");
    assert!(!out2.resumed, "表内已活 → 幂等");
    let Some((Some(recorded), Some(current))) = out2.drift else {
        panic!("外部写后幂等臂 drift 应 Some，实得 {:?}", out2.drift);
    };
    assert!(
        current > recorded,
        "current {current} > recorded {recorded}"
    );

    // 钉扎冻结实效：重钉快照停在 resume 时刻——幂等臂不重钉，其后的
    // 新提交在会话钉扎视图上不可见（MVCC 结构共享冻结）
    let res = table2
        .context(&sid, &nn("http://ex/post-restart"), 1, 100)
        .expect("context");
    assert!(res.edges.is_empty(), "重钉快照冻结：resume 后的提交不可见");
    assert_eq!(res.nodes.len(), 1, "仅 seed 本身");

    // 重启后从未开过的会话仍 Err
    let err = table2.resume(&ds, "wiki", "s-ghost").unwrap_err();
    assert!(
        err.contains("session not found / never opened"),
        "实测错误：{err}"
    );
}
