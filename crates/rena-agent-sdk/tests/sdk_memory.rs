//! rena-agent-sdk 集成锁（批 BW2，ADR-BW2-5——AGSDK 编号段启用）。
//!
//! spec：`specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md` §3。
//! 覆盖面：AGSDK-001~005 = 批 BW oag 语义用例随迁（turn 逐 quad 布局 /
//! episodic 归档 / recall 窗口与过滤——断言内容逐字保留，**测试资产零废弃**）；
//! AGSDK-006~008 = 批 BW2 新增机制/权限咬合锁（SDK 走同一机制面存储通道）。

use rena_agent_sdk::memory::{
    append_turn, recall, RecallKind, RecallQuery, TurnInput, DEFAULT_RECALL_K,
    DEFAULT_RECALL_WINDOW,
};
use rena_agent_sdk::vocab as sv;
use rena_oag::memory::{
    draft_upsert, memory_graph_iri, submit_promote, AgentSessionMeta, AgentSessionTable, MemoryKind,
};
use rena_oag::permission::{write_target_allowed, AgentPermissions, AgentScope};
use rena_oag::vocab::{self, agent};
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
    agent(local)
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
// AGSDK-001：turn 逐 quad 布局（批 BW bw3 前半随迁——断言逐字保留）
// ---------------------------------------------------------------------------

/// 两次 append_turn：session 图逐 quad 断言（type/inSession/agentId/
/// turnIndex=1,2 递增/observation/at + turn IRI `{session 图 IRI}:turn-{n}`
/// 钉版；decision 缺席时不写该 quad）
#[test]
fn agsdk_001_turn_quad_layout() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-3-0");
    let session_g = nn("urn:rena:agent:wiki:session:s-3-0");

    let t1 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "观察城主府大门".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("turn1");
    assert_eq!(t1.0, "urn:rena:agent:wiki:session:s-3-0:turn-1");
    let t1_term = nnt(&t1.0);
    assert_eq!(
        objects(&ds, &session_g, &t1_term, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#AgentTurn")],
        "type quad"
    );
    assert_eq!(
        objects(&ds, &session_g, &t1_term, &ag(sv::P_IN_SESSION)),
        vec![nnt("urn:rena:agent:wiki:session:s-3-0")],
        "inSession = session 图 IRI"
    );
    assert_eq!(
        objects(&ds, &session_g, &t1_term, &ag("agentId")),
        vec![lit("agent-a")],
        "agentId 简单字面量"
    );
    let idx = objects(&ds, &session_g, &t1_term, &ag(sv::P_TURN_INDEX));
    assert_eq!(idx.len(), 1);
    assert_int(&idx[0], 1);
    assert_eq!(
        objects(&ds, &session_g, &t1_term, &ag(sv::P_OBSERVATION)),
        vec![lit("观察城主府大门")],
        "observation"
    );
    assert!(
        objects(&ds, &session_g, &t1_term, &ag(sv::P_DECISION)).is_empty(),
        "decision 缺席 → 不写该 quad"
    );
    let at = objects(&ds, &session_g, &t1_term, &ag(vocab::P_AT));
    assert_eq!(at.len(), 1);
    assert_datetime(&at[0]);

    // turn 2：带 decision
    let t2 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "发现密道".into(),
            decision: Some("标记待查".into()),
            archive_episodic: false,
        },
    )
    .expect("turn2");
    assert_eq!(t2.0, "urn:rena:agent:wiki:session:s-3-0:turn-2");
    let t2_term = nnt(&t2.0);
    let idx2 = objects(&ds, &session_g, &t2_term, &ag(sv::P_TURN_INDEX));
    assert_eq!(idx2.len(), 1);
    assert_int(&idx2[0], 2);
    assert_eq!(
        objects(&ds, &session_g, &t2_term, &ag(sv::P_DECISION)),
        vec![lit("标记待查")],
        "decision 存在时写入"
    );
}

// ---------------------------------------------------------------------------
// AGSDK-002：archive_episodic=true 双图落（批 BW bw3 后半随迁）
// ---------------------------------------------------------------------------

/// archive_episodic=true → session 图 turn + episodic 图 EpisodicEvent 同事务
/// 落（事件 IRI = `{turn IRI}:event`）
#[test]
fn agsdk_002_episodic_archive() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-3b-0");
    let session_g = nn("urn:rena:agent:wiki:session:s-3b-0");
    append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "观察城主府大门".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("turn1");
    append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "发现密道".into(),
            decision: Some("标记待查".into()),
            archive_episodic: false,
        },
    )
    .expect("turn2");

    // turn 3：archive_episodic=true → episodic 图同事务落 EpisodicEvent
    assert_eq!(graph_count(&ds, &nn("urn:rena:agent:wiki:episodic")), 0);
    let t3 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "击退守卫".into(),
            decision: None,
            archive_episodic: true,
        },
    )
    .expect("turn3");
    let episodic_g = nn("urn:rena:agent:wiki:episodic");
    let event = nnt(&format!("{}:event", t3.0));
    assert_eq!(
        objects(&ds, &episodic_g, &event, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#EpisodicEvent")],
        "事件 IRI = turn IRI:event"
    );
    assert_eq!(
        objects(&ds, &episodic_g, &event, &ag(sv::P_IN_SESSION)),
        vec![nnt("urn:rena:agent:wiki:session:s-3b-0")]
    );
    assert_eq!(
        objects(&ds, &episodic_g, &event, &ag(sv::P_OBSERVATION)),
        vec![lit("击退守卫")]
    );
    assert_eq!(objects(&ds, &episodic_g, &event, &ag(vocab::P_AT)).len(), 1);
    // session 图三 turn 齐备
    let turn_type_count = ds
        .default_graph()
        .expect("default_graph")
        .quads_in_graph(
            &session_g,
            None,
            Some(&nn(RDF_TYPE)),
            Some(&nnt("https://rena.dev/agent#AgentTurn")),
        )
        .count();
    assert_eq!(turn_type_count, 3);
}

// ---------------------------------------------------------------------------
// AGSDK-003：recall session 段最近 window 倒序（批 BW bw4 段①随迁）
// ---------------------------------------------------------------------------

/// 3 turn：q=None window=2 取最近 2（倒序：t3 先），命中输出 observation quad
#[test]
fn agsdk_003_recall_session_window() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-4-0");
    let session_g = nn("urn:rena:agent:wiki:session:s-4-0");
    append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "观察城主府".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("t1");
    let t2 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "发现焰纹剑线索".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("t2");
    let t3 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "确认目标".into(),
            decision: Some("准备撤离".into()),
            archive_episodic: false,
        },
    )
    .expect("t3");

    // q=None window=2 → 最近 2（倒序：t3 先）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: None,
            kinds: vec![],
            k: 0,
            window: 2,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 2, "窗口 2 只取最近 2 turn");
    assert_eq!(
        hits[0].turn.as_ref().expect("turn 字段").0,
        t3.0,
        "最近优先"
    );
    assert_eq!(hits[1].turn.as_ref().expect("turn 字段").0, t2.0);
    assert_eq!(hits[0].graph, session_g);
    assert_eq!(hits[0].object, lit("确认目标"), "命中输出 observation quad");
}

// ---------------------------------------------------------------------------
// AGSDK-004：recall q 子串匹配（observation/decision 命中）+ kinds 过滤与
// 去重（批 BW bw4 段②③随迁 + decision 命中/重复 kinds 去重扩面）
// ---------------------------------------------------------------------------

#[test]
fn agsdk_004_recall_q_and_kinds() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-4-0");
    let session_g = nn("urn:rena:agent:wiki:session:s-4-0");
    append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "观察城主府".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("t1");
    let t2 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "发现焰纹剑线索".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("t2");
    let t3 = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "确认目标".into(),
            decision: Some("准备撤离".into()),
            archive_episodic: false,
        },
    )
    .expect("t3");

    // q=Some("焰纹剑") window=10 → 只命中 t2（其余 turn obs/dec 均不含关键词）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: Some("焰纹剑".into()),
            kinds: vec![],
            k: 0,
            window: 10,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 1, "关键词只命中 t2");
    assert_eq!(hits[0].turn.as_ref().unwrap().0, t2.0);
    assert_eq!(hits[0].subject, nnt(&t2.0), "subject = turn IRI");

    // q=Some("撤离") → decision 命中 t3（observation 不含关键词）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: Some("撤离".into()),
            kinds: vec![],
            k: 0,
            window: 10,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 1, "decision 子串命中 t3");
    assert_eq!(hits[0].turn.as_ref().unwrap().0, t3.0);

    // kinds=[Semantic]：手工塞 2 条（一条 object 字面量含关键词）
    let sem_g = nn("urn:rena:agent:wiki:semantic");
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&Quad {
            g: Some(sem_g.clone()),
            ..triple_q("http://ex/s1", "http://ex/p", "http://ex/o1")
        })
        .expect("insert");
        tx.insert(&Quad {
            g: Some(sem_g.clone()),
            s: nnt("http://ex/s2"),
            p: nn("http://ex/name"),
            o: lit("焰纹剑图谱"),
        })
        .expect("insert");
        tx.commit().expect("commit");
    }
    // kinds 重复声明去重（Semantic 两回 = 扫一次）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: Some("焰纹剑".into()),
            kinds: vec![RecallKind::Semantic, RecallKind::Semantic],
            k: 10,
            window: 10,
        },
    )
    .expect("recall");
    // session 段恒含（t2 命中 1）+ semantic 段（s2 字面量命中 1；s1 全 IRI 不含）
    assert_eq!(hits.len(), 2, "session 段 + semantic 段各 1（kinds 去重）");
    assert_eq!(hits[0].graph, session_g, "session 段先出（稳定序）");
    assert_eq!(hits[1].graph, sem_g);
    assert_eq!(hits[1].subject, nnt("http://ex/s2"));
    assert_eq!(hits[1].object, lit("焰纹剑图谱"));
    assert_eq!(hits[1].turn, None, "记忆图段无 turn 字段");

    // kinds 空 + q=None → 仅 session 段（semantic 不进）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: None,
            kinds: vec![],
            k: 0,
            window: 10,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 3, "kinds 为空 → 仅 session 段（3 turn 全收）");
}

// ---------------------------------------------------------------------------
// AGSDK-005：recall k 上限截断 + k=0/window=0 缺省 50/10（批 BW bw4 段④
// 随迁 + 缺省常量钉版）
// ---------------------------------------------------------------------------

#[test]
fn agsdk_005_recall_k_and_defaults() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-4-0");
    for obs in ["观察城主府", "发现焰纹剑线索", "确认目标"] {
        append_turn(
            &ds,
            &meta,
            TurnInput {
                observation: obs.into(),
                decision: None,
                archive_episodic: false,
            },
        )
        .expect("turn");
    }
    let sem_g = nn("urn:rena:agent:wiki:semantic");
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&Quad {
            g: Some(sem_g.clone()),
            ..triple_q("http://ex/s1", "http://ex/p", "http://ex/o1")
        })
        .expect("insert");
        tx.commit().expect("commit");
    }

    // k=1 截断（总上限）
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: None,
            kinds: vec![RecallKind::Semantic],
            k: 1,
            window: 10,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 1, "k=1 总上限");

    // k=0/window=0 → 缺省 DEFAULT_RECALL_K=50 / DEFAULT_RECALL_WINDOW=10
    //（3 turn + 1 semantic 全收——缺省上限远大于数据量时零截断）
    assert_eq!(DEFAULT_RECALL_K, 50, "缺省 k 钉版");
    assert_eq!(DEFAULT_RECALL_WINDOW, 10, "缺省 window 钉版");
    let hits = recall(
        &ds,
        &meta,
        &RecallQuery {
            q: None,
            kinds: vec![RecallKind::Semantic],
            k: 0,
            window: 0,
        },
    )
    .expect("recall");
    assert_eq!(hits.len(), 4, "缺省 k/window：3 turn + semantic 1 条全收");
}

// ---------------------------------------------------------------------------
// AGSDK-006：机制咬合——SDK append_turn 与机制层同一存储面（实现注记：
// `Graph::quads()` = 默认图段投影〔mem `graphs.get(&None)` / disk
// `snap.default_ix`〕，context BFS 不跨命名图——「钉扎视图可见 turn 节点」
// 经 context 不可观测，咬合锁落为：SDK 按机制层 IRI 单源（memory_graph_iri）
// 写 session 图，经机制层钉扎的同一 `D::G` 视图族（default_graph()
// .quads_in_graph）可读回 + 机制面 context 在同一 dataset 上存活）
// ---------------------------------------------------------------------------

#[test]
fn agsdk_006_mechanism_context_engagement() {
    let ds = MemoryDataset::new(1);
    // 默认图锚点（context BFS 消费面——机制层原语在同一 dataset 存活）
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&triple_q("http://ex/a", "http://ex/link", "http://ex/b"))
            .expect("insert");
        tx.commit().expect("commit");
    }
    let table = AgentSessionTable::new();
    let meta = table.open(&ds, "wiki", "agent-a").expect("open");
    let session_g = memory_graph_iri(
        "wiki",
        &MemoryKind::Session {
            session_id: meta.session_id.clone(),
        },
    );

    // SDK 语义写（走同一 begin_write 存储通道 + 机制层 IRI 布局单源）
    let turn = append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "机制咬合锚".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("append_turn");

    // 同一 `D::G` 视图族（机制层钉扎的就是 default_graph() 视图）读回 SDK
    // 写入的 session 图 turn——存储面同一性锁
    let g = ds.default_graph().expect("default_graph");
    let turn_term = Term::NamedNode(turn.clone());
    let types: Vec<Term> = g
        .quads_in_graph(&session_g, Some(&turn_term), Some(&nn(RDF_TYPE)), None)
        .map(|q| q.o)
        .collect();
    assert_eq!(
        types,
        vec![nnt("https://rena.dev/agent#AgentTurn")],
        "SDK 写入经机制层同一视图族可读回（session 图 = memory_graph_iri 单源）"
    );
    let idx: Vec<Term> = g
        .quads_in_graph(
            &session_g,
            Some(&turn_term),
            Some(&ag(sv::P_TURN_INDEX)),
            None,
        )
        .map(|q| q.o)
        .collect();
    assert_eq!(idx.len(), 1);
    assert_int(&idx[0], 1);
    drop(g);

    // 机制面 context 在同一 dataset 存活（默认图锚点 BFS——批 BW bw12 同型）
    let res = table
        .context(&meta.session_id, &nn("http://ex/a"), 1, 100)
        .expect("context");
    assert!(!res.truncated);
    assert_eq!(res.edges.len(), 1, "a→b 一跳一边");
    assert!(
        res.nodes.contains(&nnt("http://ex/b")),
        "机制面 context BFS 存活：{:?}",
        res.nodes
    );
}

// ---------------------------------------------------------------------------
// AGSDK-007：权限咬合——SDK 路径写 session 图后，write_target_allowed 对
// 直写 semantic 图仍拒（防线不受 SDK 影响——图粒度权限 = 机制面）
// ---------------------------------------------------------------------------

#[test]
fn agsdk_007_permission_engagement() {
    let ds = MemoryDataset::new(1);
    let meta = meta_of("wiki", "agent-a", "s-7-0");
    // SDK 写 session 图（合法路径——session 图不经 write_target_allowed）
    append_turn(
        &ds,
        &meta,
        TurnInput {
            observation: "权限咬合锚".into(),
            decision: None,
            archive_episodic: false,
        },
    )
    .expect("append_turn");
    let session_g = nn("urn:rena:agent:wiki:session:s-7-0");
    assert!(
        graph_count(&ds, &session_g) >= 5,
        "SDK 写入 session 图成立（type/inSession/agentId/turnIndex/observation/at）"
    );

    // 直写 semantic 图防线：三种权限形态恒拒（SDK 存在不改变机制面判定）
    let sem_g = memory_graph_iri("wiki", &MemoryKind::Semantic);
    let baseline = AgentPermissions::baseline();
    let mut explicit = AgentPermissions::baseline();
    explicit.grant("agent-a", [AgentScope::WriteDraft]);
    assert!(
        !write_target_allowed(None, "agent-a", "wiki", &sem_g),
        "基线 None 拒 semantic 直写"
    );
    assert!(!write_target_allowed(
        Some(&baseline),
        "agent-a",
        "wiki",
        &sem_g
    ));
    assert!(!write_target_allowed(
        Some(&explicit),
        "agent-a",
        "wiki",
        &sem_g
    ));
    // 自己 draft 图仍放行（机制面判定不受 SDK 语义写影响）
    let own_draft = memory_graph_iri(
        "wiki",
        &MemoryKind::Draft {
            agent_id: "agent-a".into(),
            command_id: "c1".into(),
        },
    );
    assert!(write_target_allowed(None, "agent-a", "wiki", &own_draft));
}

// ---------------------------------------------------------------------------
// AGSDK-008：跨句柄重启续读——DiskDataset tempdir 关重开，turn + proposal
// 记录可读回（oag_bw_memory bw10 跨句柄用例同型写法）
// ---------------------------------------------------------------------------

#[test]
fn agsdk_008_survives_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (turn_iri, pid) = {
        let ds = DiskDataset::open(dir.path(), 1).expect("open");
        let meta = meta_of("wiki", "agent-a", "s-8-0");
        let turn = append_turn(
            &ds,
            &meta,
            TurnInput {
                observation: "跨重启观察".into(),
                decision: Some("跨重启决策".into()),
                archive_episodic: true,
            },
        )
        .expect("append_turn");
        let (g, _) = draft_upsert(
            &ds,
            None,
            &meta,
            "cmd-1",
            vec![triple_q("http://ex/s1", "http://ex/p", "http://ex/o1")],
        )
        .expect("draft");
        let pid = submit_promote(&ds, None, &meta, &g, "跨重启提案").expect("submit");
        (turn, pid)
    }; // 句柄关闭（「重启」）

    let ds2 = DiskDataset::open(dir.path(), 1).expect("reopen");
    let meta = meta_of("wiki", "agent-a", "s-8-0");
    // turn 逐 quad 读回（session 图）
    let session_g = nn("urn:rena:agent:wiki:session:s-8-0");
    let turn_term = nnt(&turn_iri.0);
    assert_eq!(
        objects(&ds2, &session_g, &turn_term, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#AgentTurn")],
        "重开后 turn type 可读回"
    );
    assert_eq!(
        objects(&ds2, &session_g, &turn_term, &ag(sv::P_OBSERVATION)),
        vec![lit("跨重启观察")]
    );
    assert_eq!(
        objects(&ds2, &session_g, &turn_term, &ag(sv::P_DECISION)),
        vec![lit("跨重启决策")]
    );
    // episodic 归档可读回
    let episodic_g = nn("urn:rena:agent:wiki:episodic");
    let event = nnt(&format!("{}:event", turn_iri.0));
    assert_eq!(
        objects(&ds2, &episodic_g, &event, &nn(RDF_TYPE)),
        vec![nnt("https://rena.dev/agent#EpisodicEvent")],
        "重开后 episodic 事件可读回"
    );
    // recall 跨重启可命中（语义面检索在同一持久存储面）
    let hits = recall(
        &ds2,
        &meta,
        &RecallQuery {
            q: Some("跨重启".into()),
            kinds: vec![RecallKind::Episodic],
            k: 0,
            window: 0,
        },
    )
    .expect("recall");
    assert!(
        hits.iter().any(|h| h.turn.as_ref() == Some(&turn_iri)),
        "重开后 recall 命中 turn：{hits:?}"
    );
    // proposal 记录持久在 audit 图（机制面——跨重启续查，bw10 同型）
    let audit_g = nn("urn:rena:agent:wiki:audit");
    let pid_term = nnt(&pid.0);
    assert_eq!(
        objects(&ds2, &audit_g, &pid_term, &ag("state")),
        vec![nnt("https://rena.dev/agent#Pending")],
        "重开后 proposal Pending 可读回"
    );
}
