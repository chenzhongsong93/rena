//! 批 BY（ADR-BY1~BY3）行为锁：流式摄入管线——StreamSource trait /
//! StreamIngestor（游标同事务 exactly-once + 死信图 + 推理 hook）。
//! STO-130~136。核心用例（130/132）MemoryDataset/DiskDataset 双引擎各跑一遍
//! （仓内双引擎先例）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::stream::{
    control_graph_iri, cursor_node_iri, deadletter_graph_iri, deadletter_node_iri,
    MAX_DEADLETTER_PAYLOAD, P_DL_ERROR, P_DL_OFFSET, P_DL_PAYLOAD, P_DL_SOURCE_CURSOR, P_OFFSET,
    P_RECORDS, P_UPDATED_AT,
};
use rena_storage::{
    Dataset, DiskDataset, Graph, MemoryDataset, ReasoningHook, StreamFrom, StreamIngestor,
    StreamRecord, StreamSource, WriteTx,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

/// NT 形态单三元组载荷构造
fn nt_rec(offset: u64, s: &str, o: &str) -> StreamRecord {
    StreamRecord {
        cursor: "c0".into(),
        offset,
        payload: format!("<{s}> <http://ex/p> <{o}> .\n").into_bytes(),
    }
}

/// Turtle 形态单三元组载荷（TurtleStarParser 面覆盖——批 BY 双格式之一）
fn ttl_rec(offset: u64, s: &str, o: &str) -> StreamRecord {
    StreamRecord {
        cursor: "c0".into(),
        offset,
        payload: format!("@prefix ex: <http://ex/> .\nex:{s} ex:p ex:{o} .\n").into_bytes(),
    }
}

/// 内存假源：共享 Vec（测试侧可中途追加——模拟源持续推进）+ 内部消费位
/// （poll 游标内消费；源侧位置与引擎游标解耦，恢复点过滤语义的可控驱动件）
struct MemStreamSource {
    records: Arc<Mutex<Vec<StreamRecord>>>,
    pos: usize,
    latest: Option<u64>,
}

impl MemStreamSource {
    fn new(records: Arc<Mutex<Vec<StreamRecord>>>) -> Self {
        Self {
            records,
            pos: 0,
            latest: None,
        }
    }

    fn with_latest(mut self, latest: u64) -> Self {
        self.latest = Some(latest);
        self
    }
}

impl StreamSource for MemStreamSource {
    fn poll_batch(&mut self, max: usize) -> Result<Vec<StreamRecord>, String> {
        let records = self.records.lock().expect("mem source lock");
        let end = (self.pos + max).min(records.len());
        let out = records[self.pos..end].to_vec();
        self.pos = end;
        Ok(out)
    }

    fn describe(&self) -> String {
        format!("mem-stream pos={}", self.pos)
    }

    fn latest_offset(&self) -> Option<u64> {
        self.latest
    }
}

/// 缺省面源：不实现 latest_offset（trait 默认 None 语义钉版锚，STO-136）
struct BareSource {
    records: Vec<StreamRecord>,
    pos: usize,
}

impl StreamSource for BareSource {
    fn poll_batch(&mut self, max: usize) -> Result<Vec<StreamRecord>, String> {
        let end = (self.pos + max).min(self.records.len());
        let out = self.records[self.pos..end].to_vec();
        self.pos = end;
        Ok(out)
    }

    fn describe(&self) -> String {
        "bare-source".into()
    }
}

fn disk_ds() -> (tempfile::TempDir, DiskDataset) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("disk open");
    (dir, ds)
}

/// 控制图游标节点当前 quad 全列
fn cursor_props<D: Dataset>(ds: &D, name: &str) -> Vec<Quad> {
    let g = ds.default_graph().expect("graph");
    let cursor = Term::NamedNode(cursor_node_iri(name));
    g.quads_in_graph(&control_graph_iri(name), Some(&cursor), None, None)
        .collect()
}

/// 死信图当前 quad 全列
fn deadletter_props<D: Dataset>(ds: &D, name: &str) -> Vec<Quad> {
    let g = ds.default_graph().expect("graph");
    g.quads_in_graph(&deadletter_graph_iri(name), None, None, None)
        .collect()
}

/// 谓语 → u64 字面量值
fn prop_u64(quads: &[Quad], pred: &str) -> Option<u64> {
    quads.iter().find(|q| q.p.0 == pred).and_then(|q| {
        if let Term::Literal(l) = &q.o {
            l.lexical.parse::<u64>().ok()
        } else {
            None
        }
    })
}

/// 谓语 → 字符串字面量词法
fn prop_str<'a>(quads: &'a [Quad], pred: &str) -> Option<&'a str> {
    quads.iter().find(|q| q.p.0 == pred).and_then(|q| {
        if let Term::Literal(l) = &q.o {
            Some(l.lexical.as_str())
        } else {
            None
        }
    })
}

/// 默认图数据 quad 计数（sys 图不进默认图——数据面净口径）
fn data_len<D: Dataset>(ds: &D) -> usize {
    ds.default_graph()
        .expect("graph")
        .quads(None, None, None)
        .count()
}

// 覆盖：测试设计批 BY 段 STO-130——摄入全链（双引擎）：两条记录各 2 三元组
// → 4 quad 落库 + 控制图游标=2 同事务可见；stats 全字段钉版；零毒消息不建死信图
#[test]
fn sto130_ingest_end_to_end() {
    fn body<D: Dataset>(ds: &D) {
        let shared = Arc::new(Mutex::new(vec![
            StreamRecord {
                cursor: "c0".into(),
                offset: 0,
                payload: b"<http://ex/s0> <http://ex/p> <http://ex/o0> .\n<http://ex/s0> <http://ex/q> <http://ex/o1> .\n"
                    .to_vec(),
            },
            StreamRecord {
                cursor: "c0".into(),
                offset: 1,
                payload: b"<http://ex/s1> <http://ex/p> <http://ex/o2> .\n<http://ex/s1> <http://ex/q> \"lit\" .\n"
                    .to_vec(),
            },
        ]));
        let mut ing =
            StreamIngestor::<D>::new("st130", Box::new(MemStreamSource::new(shared))).expect("new");
        let st = ing.run_batch(ds).expect("run_batch");
        assert_eq!(
            (
                st.polled,
                st.parsed,
                st.deadlettered,
                st.committed,
                st.cursor_after
            ),
            (2, 2, 0, 4, 2),
            "stats 全字段"
        );
        // 数据面：4 quad 落库
        assert_eq!(data_len(ds), 4);
        // 控制图同事务可见：offset=2（最大 offset+1）/records=2/updatedAt 在
        let c = cursor_props(ds, "st130");
        assert_eq!(prop_u64(&c, P_OFFSET), Some(2), "游标=本批最大 offset+1");
        assert_eq!(prop_u64(&c, P_RECORDS), Some(2), "records 累计");
        assert!(c.iter().any(|q| q.p.0 == P_UPDATED_AT), "updatedAt 在");
        // 零毒消息不建死信图
        assert!(deadletter_props(ds, "st130").is_empty());
        // 空批零写（spec 验收面钉版）
        let st = ing.run_batch(ds).expect("run_batch 空批");
        assert_eq!(
            (
                st.polled,
                st.parsed,
                st.deadlettered,
                st.committed,
                st.cursor_after
            ),
            (0, 0, 0, 0, 2)
        );
    }
    body(&MemoryDataset::new(0));
    let (_dir, ds) = disk_ds();
    body(&ds);
}

// 覆盖：测试设计批 BY 段 STO-131——死信面：一好一坏 → 好行入库、坏行进
// 死信图（确定性节点 + offset/sourceCursor/error/payload 截断 512B 钉版）、
// 游标覆盖两条（坏行也推进——毒消息不阻断流）
#[test]
fn sto131_deadletter_path() {
    let ds = MemoryDataset::new(0);
    let poison = "x".repeat(MAX_DEADLETTER_PAYLOAD + 100); // 超长毒载荷（截断面覆盖）
    let shared = Arc::new(Mutex::new(vec![
        nt_rec(0, "http://ex/s0", "http://ex/o0"),
        StreamRecord {
            cursor: "c0".into(),
            offset: 1,
            payload: poison.into_bytes(),
        },
    ]));
    let mut ing =
        StreamIngestor::<MemoryDataset>::new("st131", Box::new(MemStreamSource::new(shared)))
            .expect("new");
    let st = ing.run_batch(&ds).expect("run_batch");
    assert_eq!(
        (
            st.polled,
            st.parsed,
            st.deadlettered,
            st.committed,
            st.cursor_after
        ),
        (2, 1, 1, 1, 2)
    );
    // 好行入库
    assert_eq!(data_len(&ds), 1);
    // 死信图：确定性节点四件组（offset/cursor/error/payload 截断 512B）
    let dl = deadletter_props(&ds, "st131");
    let node = Term::NamedNode(deadletter_node_iri("st131", 1));
    assert_eq!(dl.len(), 4, "死信条目四元组条数");
    assert!(dl.iter().all(|q| q.s == node), "同条目节点");
    assert!(
        dl.iter()
            .all(|q| q.g == Some(deadletter_graph_iri("st131"))),
        "死信图归属"
    );
    assert_eq!(prop_u64(&dl, P_DL_OFFSET), Some(1));
    assert_eq!(prop_str(&dl, P_DL_SOURCE_CURSOR), Some("c0"));
    assert!(
        prop_str(&dl, P_DL_ERROR).is_some_and(|e| e.contains("RDF parse")),
        "error 钉版"
    );
    let payload = prop_str(&dl, P_DL_PAYLOAD).expect("payload");
    assert_eq!(
        payload.len(),
        MAX_DEADLETTER_PAYLOAD,
        "payload 词法截断 512B"
    );
    assert!(payload.chars().all(|c| c == 'x'), "截断保前缀");
    // 游标覆盖两条（坏行也推进）
    assert_eq!(prop_u64(&cursor_props(&ds, "st131"), P_OFFSET), Some(2));
}

// 覆盖：测试设计批 BY 段 STO-132——游标恢复（双引擎）：ingestor A 跑两批后
// drop，新 ingestor B 同 dataset 同 name + 源从头再喂 → 低于游标行滤除零写
// （重放幂等：不重不漏），源推进后续传
#[test]
fn sto132_cursor_recovery_replay_idempotent() {
    fn body<D: Dataset>(ds: &D) {
        let all: Vec<StreamRecord> = (0..4u64)
            .map(|i| nt_rec(i, &format!("http://ex/s{i}"), &format!("http://ex/o{i}")))
            .collect();
        // ingestor A：batch=2 两批消费 0..4
        let mut ing_a = StreamIngestor::<D>::new(
            "st132",
            Box::new(MemStreamSource::new(Arc::new(Mutex::new(all.clone())))),
        )
        .expect("new")
        .with_batch_size(2);
        assert_eq!(ing_a.run_batch(ds).expect("A batch1").cursor_after, 2);
        assert_eq!(ing_a.run_batch(ds).expect("A batch2").cursor_after, 4);
        assert_eq!(data_len(ds), 4);
        drop(ing_a);
        // ingestor B：同 dataset 同 name，源从头再喂（模拟源侧无 seek 的重启）
        let shared_b = Arc::new(Mutex::new(all));
        let mut ing_b =
            StreamIngestor::<D>::new("st132", Box::new(MemStreamSource::new(shared_b.clone())))
                .expect("new")
                .with_batch_size(2);
        // 两批全滤除（游标=4）：零写——重放幂等钉版（数据零重复/游标不动/records 不涨）
        let st = ing_b.run_batch(ds).expect("B batch1");
        assert_eq!(
            (
                st.polled,
                st.parsed,
                st.deadlettered,
                st.committed,
                st.cursor_after
            ),
            (2, 0, 0, 0, 4)
        );
        let st = ing_b.run_batch(ds).expect("B batch2");
        assert_eq!((st.polled, st.committed, st.cursor_after), (2, 0, 4));
        assert_eq!(data_len(ds), 4, "重放零重复");
        let c = cursor_props(ds, "st132");
        assert_eq!(prop_u64(&c, P_OFFSET), Some(4), "游标不动");
        assert_eq!(prop_u64(&c, P_RECORDS), Some(4), "滤除行不计 records");
        // 续传不漏：源推进 offset=4 → 恰一条入库
        shared_b
            .lock()
            .expect("push")
            .push(nt_rec(4, "http://ex/s4", "http://ex/o4"));
        let st = ing_b.run_batch(ds).expect("B batch3");
        assert_eq!(
            (st.polled, st.parsed, st.committed, st.cursor_after),
            (1, 1, 1, 5)
        );
        assert_eq!(data_len(ds), 5);
        assert_eq!(prop_u64(&cursor_props(ds, "st132"), P_RECORDS), Some(5));
    }
    body(&MemoryDataset::new(0));
    let (_dir, ds) = disk_ds();
    body(&ds);
}

// 覆盖：测试设计批 BY 段 STO-133——from=Latest：源已有 5 条 latest_offset=5 →
// 首批全滤除零数据 + 跳过点持久化钉死（游标=5 落图），第 6 条起消费
#[test]
fn sto133_from_latest() {
    let ds = MemoryDataset::new(0);
    let shared = Arc::new(Mutex::new(
        (0..5u64)
            .map(|i| nt_rec(i, &format!("http://ex/s{i}"), &format!("http://ex/o{i}")))
            .collect::<Vec<_>>(),
    ));
    let src = MemStreamSource::new(shared.clone()).with_latest(5);
    let mut ing = StreamIngestor::<MemoryDataset>::new("st133", Box::new(src))
        .expect("new")
        .with_from(StreamFrom::Latest);
    // 首批：0..4 全滤除（低于 latest=5）——零数据；from=Latest 首决断持久化
    let st = ing.run_batch(&ds).expect("batch1");
    assert_eq!(
        (
            st.polled,
            st.parsed,
            st.deadlettered,
            st.committed,
            st.cursor_after
        ),
        (5, 0, 0, 0, 5)
    );
    assert_eq!(data_len(&ds), 0, "历史跳过零数据");
    let c = cursor_props(&ds, "st133");
    assert_eq!(prop_u64(&c, P_OFFSET), Some(5), "跳过点钉死");
    assert_eq!(prop_u64(&c, P_RECORDS), Some(0), "滤除行不计");
    // 第 6 条（offset=5）起消费
    shared
        .lock()
        .expect("push")
        .push(nt_rec(5, "http://ex/s5", "http://ex/o5"));
    let st = ing.run_batch(&ds).expect("batch2");
    assert_eq!(
        (st.polled, st.parsed, st.committed, st.cursor_after),
        (1, 1, 1, 6)
    );
    assert_eq!(data_len(&ds), 1);
    assert_eq!(prop_u64(&cursor_props(&ds, "st133"), P_RECORDS), Some(1));
}

// 覆盖：测试设计批 BY 段 STO-134——推理 hook 同事务：hook 收恰为本批合法
// quad（del 恒空）；hook 内写标记 quad 随批提交（commit 前调用证明面）；
// hook Err → 整批 abort 零残留（数据/死信/游标/标记全无）
#[test]
fn sto134_reasoning_hook_in_same_tx() {
    /// 标记 quad（hook 内写入——随批提交 = hook 在 commit 前被调的证明面）
    fn marker_quad() -> Quad {
        Quad {
            g: None,
            s: Term::NamedNode(nn("urn:marker:hook")),
            p: nn("urn:marker:p"),
            o: Term::NamedNode(nn("urn:marker:o")),
        }
    }

    /// hook 工厂（闭包不可 Clone——两段各持一份捕获同 Arc 的新闭包）
    /// 批 BY 装配轮：hook 签名增 dataset 首参（apply_reasoning_write 消费位）
    fn make_hook(
        seen: Arc<Mutex<Vec<Vec<Quad>>>>,
        fail: Arc<AtomicBool>,
    ) -> ReasoningHook<MemoryDataset> {
        Box::new(
            move |_ds: &MemoryDataset,
                  tx: &mut dyn WriteTx,
                  del: &[Quad],
                  ins: &[Quad]|
                  -> Result<(), String> {
                assert!(del.is_empty(), "流负载纯插入——del 恒空切片");
                tx.insert(&marker_quad()).map_err(|e| e.to_string())?;
                seen.lock().expect("seen").push(ins.to_vec());
                if fail.load(Ordering::SeqCst) {
                    return Err("hook injected failure".into());
                }
                Ok(())
            },
        )
    }

    let ds = MemoryDataset::new(0);
    let records = vec![
        StreamRecord {
            cursor: "c0".into(),
            offset: 0,
            payload: b"<http://ex/s0> <http://ex/p> <http://ex/o0> .\n<http://ex/s0> <http://ex/q> <http://ex/o1> .\n"
                .to_vec(),
        },
        nt_rec(1, "http://ex/s1", "http://ex/o2"),
    ];
    let seen: Arc<Mutex<Vec<Vec<Quad>>>> = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(AtomicBool::new(true));
    // ① hook Err → 整批 abort：数据/游标/标记零残留
    let mut ing = StreamIngestor::<MemoryDataset>::new(
        "st134",
        Box::new(MemStreamSource::new(Arc::new(Mutex::new(records.clone())))),
    )
    .expect("new")
    .with_reasoning_hook(make_hook(seen.clone(), fail.clone()));
    let e = ing.run_batch(&ds).expect_err("hook Err 必整批失败");
    assert!(e.contains("hook injected failure"));
    assert_eq!(data_len(&ds), 0, "abort 数据零残留（含标记 quad 同滚）");
    assert!(cursor_props(&ds, "st134").is_empty(), "abort 游标不动");
    assert_eq!(seen.lock().expect("seen").len(), 1, "hook 已被调一次");
    // ② 重放（新源同记录 + hook 翻 Ok）→ 数据 + 标记同提交
    fail.store(false, Ordering::SeqCst);
    let mut ing = StreamIngestor::<MemoryDataset>::new(
        "st134",
        Box::new(MemStreamSource::new(Arc::new(Mutex::new(records)))),
    )
    .expect("new")
    .with_reasoning_hook(make_hook(seen.clone(), fail));
    let st = ing.run_batch(&ds).expect("重放成功");
    assert_eq!(
        (st.polled, st.parsed, st.committed, st.cursor_after),
        (2, 2, 3, 2)
    );
    // 数据 3 quad + 标记 1 quad（hook 产物随批提交——commit 前调用的行为锁）
    assert_eq!(data_len(&ds), 4, "3 数据 quad + 1 标记 quad");
    let g = ds.default_graph().expect("graph");
    assert_eq!(
        g.quads(Some(&Term::NamedNode(nn("urn:marker:hook"))), None, None)
            .count(),
        1,
        "标记 quad 在库"
    );
    // hook 收到的 ins 恰为本批合法 quad（3 条，解析序）
    let calls = seen.lock().expect("seen");
    assert_eq!(calls.len(), 2, "两批各调一次");
    let expect_quads: Vec<Quad> = vec![
        Quad {
            g: None,
            s: Term::NamedNode(nn("http://ex/s0")),
            p: nn("http://ex/p"),
            o: Term::NamedNode(nn("http://ex/o0")),
        },
        Quad {
            g: None,
            s: Term::NamedNode(nn("http://ex/s0")),
            p: nn("http://ex/q"),
            o: Term::NamedNode(nn("http://ex/o1")),
        },
        Quad {
            g: None,
            s: Term::NamedNode(nn("http://ex/s1")),
            p: nn("http://ex/p"),
            o: Term::NamedNode(nn("http://ex/o2")),
        },
    ];
    assert_eq!(calls[1], expect_quads, "ins 切片恰为本批合法 quad");
}

// 覆盖：测试设计批 BY 段 STO-135——batch 上限：源 7 条 batch=3 → 三次
// run_batch 游标 3/6/7 逐批推进（第四次空批）；Turtle 格式面同场覆盖
#[test]
fn sto135_batch_size_pacing() {
    let ds = MemoryDataset::new(0);
    let shared = Arc::new(Mutex::new(
        (0..7u64)
            .map(|i| ttl_rec(i, &format!("s{i}"), &format!("o{i}")))
            .collect::<Vec<_>>(),
    ));
    let mut ing =
        StreamIngestor::<MemoryDataset>::new("st135", Box::new(MemStreamSource::new(shared)))
            .expect("new")
            .with_format(rena_storage::StreamFormat::Turtle)
            .with_batch_size(3);
    let st = ing.run_batch(&ds).expect("batch1");
    assert_eq!((st.polled, st.committed, st.cursor_after), (3, 3, 3));
    let st = ing.run_batch(&ds).expect("batch2");
    assert_eq!((st.polled, st.committed, st.cursor_after), (3, 3, 6));
    let st = ing.run_batch(&ds).expect("batch3");
    assert_eq!((st.polled, st.committed, st.cursor_after), (1, 1, 7));
    let st = ing.run_batch(&ds).expect("batch4 空批");
    assert_eq!((st.polled, st.committed, st.cursor_after), (0, 0, 7));
    assert_eq!(data_len(&ds), 7, "Turtle 解析 7 三元组落库");
    let c = cursor_props(&ds, "st135");
    assert_eq!(prop_u64(&c, P_OFFSET), Some(7));
    assert_eq!(prop_u64(&c, P_RECORDS), Some(7));
}

// 覆盖：测试设计批 BY 段 STO-136——缺省面钉版：未实现 latest_offset 的源
// （trait 默认 None）+ from=Latest → 从 0 起消费；StreamFrom 缺省 Earliest；
// describe 文本面
#[test]
fn sto136_default_semantics() {
    assert_eq!(
        StreamFrom::default(),
        StreamFrom::Earliest,
        "from 缺省诚实口径"
    );
    let ds = MemoryDataset::new(0);
    let src = BareSource {
        records: (0..3u64)
            .map(|i| nt_rec(i, &format!("http://ex/s{i}"), &format!("http://ex/o{i}")))
            .collect(),
        pos: 0,
    };
    let mut ing = StreamIngestor::<MemoryDataset>::new("st136", Box::new(src))
        .expect("new")
        .with_from(StreamFrom::Latest);
    // 源不支持 latest_offset → 缺省语义退化 0：from=Latest 也从源起点全量消费
    let st = ing.run_batch(&ds).expect("run_batch");
    assert_eq!(
        (st.polled, st.parsed, st.committed, st.cursor_after),
        (3, 3, 3, 3)
    );
    assert_eq!(data_len(&ds), 3);
}
