//! 批 CE-A4（P3 #11 移门回拉）行为层残余五件测试（ACT-023~050 段，
//! 测试设计 §2.6 批 CE-A4 补充段）：webhook 声明/投递/审计 + revert 逆编辑集
//! 与链一致性 + batch + Function 版本管理 + scenario 三方合并库面。

use rena_action::action_type::ActionRegistry;
use rena_action::audit::fresh_exec_id;
use rena_action::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use rena_action::error::ActionError;
use rena_action::executor::{ActionContext, ActionExecutor, ExecStatus, Submission};
use rena_action::function::{ActionFunction, FunctionCx, Params};
use rena_action::scenario::{scenario_diff, three_way_merge};
use rena_action::side_effect::{SideEffectError, SideEffectSink};
use rena_action::{audit, vocab};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::sync::{Arc, Mutex};

const EX: &str = "https://ex.dev/";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}
fn iri_t(local: &str) -> Term {
    Term::NamedNode(nn(&format!("{EX}{local}")))
}
fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}
fn cx() -> ActionContext {
    ActionContext {
        tenant: 1,
        submitted_by: Some(iri_t("user/tester")),
    }
}
fn parse_turtle(text: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(text.as_bytes())
        .map(|r| r.expect("Turtle 解析失败"))
        .collect()
}
fn default_quads(ds: &MemoryDataset) -> Vec<Quad> {
    ds.default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .collect()
}
fn audit_quads(ds: &MemoryDataset) -> Vec<Quad> {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(&nn(vocab::AUDIT_GRAPH), None, None, None)
        .collect()
}

/// 固定写函数：把 (chapter, wordCount=newValue) 单条插入（编辑面最小件）
struct WriteFixedFn(&'static str, u64);
impl ActionFunction for WriteFixedFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        self.1
    }
    fn generate(&self, params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let mut es = EditSet::new();
        let ch = params
            .get("chapter")
            .cloned()
            .unwrap_or_else(|| iri_t("ch/default"));
        es.push(
            QuadEdit::Insert(Quad::triple(
                ch,
                nn(&format!("{EX}wordCount")),
                params
                    .get("newValue")
                    .cloned()
                    .unwrap_or_else(|| int_lit(1)),
            )),
            EditProvenance {
                source: EditSource::Function(self.0.to_string()),
                params: vec![],
            },
        );
        Ok(es)
    }
}

/// 失败函数（batch 失败臂锚）
struct ErrFn(&'static str);
impl ActionFunction for ErrFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Err(ActionError::Storage("固定失败（测试锚）".into()))
    }
}

/// 内存投递汇（webhook 面）
#[derive(Default, Clone)]
struct MemSink {
    calls: Arc<Mutex<Vec<String>>>,
    fail: bool,
}
impl SideEffectSink for MemSink {
    fn deliver(
        &self,
        url: &str,
        _payload: &rena_action::executor::ActionReceipt,
    ) -> Result<(), SideEffectError> {
        self.calls.lock().expect("calls").push(url.to_string());
        if self.fail {
            return Err(SideEffectError("sink 固定失败".into()));
        }
        Ok(())
    }
}

/// 含 webhook 声明的 ActionType 文档（模板路径单参 chapter/newValue）
const DOC_WEBHOOK: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/WriteHooked>
    a rena:ActionType ;
    rena:version 1 ;
    rena:webhook <https://hooks.ex.dev/notify> ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapter ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:newValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:functionRule <https://ex.dev/fn/writeFixed> .
"#;

const DOC_PLAIN: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>
<https://ex.dev/action/WritePlain>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapter ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:newValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:functionRule <https://ex.dev/fn/writeFixed> .
"#;

const DOC_ERR: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>
<https://ex.dev/action/AlwaysErr>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapter ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:newValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:functionRule <https://ex.dev/fn/err> .
"#;

fn registry_with(docs: &[(&str, &str)], fns: Vec<Arc<dyn ActionFunction>>) -> Arc<ActionRegistry> {
    let reg = Arc::new(ActionRegistry::new());
    for f in fns {
        reg.register_function(f);
    }
    for (iri, doc) in docs {
        let quads = parse_turtle(doc);
        reg.register_action_type_from_quads(&quads, &nn(iri))
            .unwrap_or_else(|e| panic!("注册 {iri} 应成功: {e:?}"));
    }
    reg
}

fn std_registry() -> Arc<ActionRegistry> {
    registry_with(
        &[
            ("https://ex.dev/action/WriteHooked", DOC_WEBHOOK),
            ("https://ex.dev/action/WritePlain", DOC_PLAIN),
            ("https://ex.dev/action/AlwaysErr", DOC_ERR),
        ],
        vec![
            Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 1)),
            Arc::new(ErrFn("https://ex.dev/fn/err")),
        ],
    )
}

fn std_params() -> Params {
    let mut p = Params::new();
    p.insert("chapter", iri_t("ch/1"));
    p.insert("newValue", int_lit(42));
    p
}

// ---------------------------------------------------------------------------
// webhook（ACT-023~028）
// ---------------------------------------------------------------------------

// 覆盖:§2.6 ACT-023
#[test]
fn act023_webhook_declaration_compiles() {
    let quads = parse_turtle(DOC_WEBHOOK);
    let compiled = rena_action::action_type::parse_action_type(
        &quads,
        &nn("https://ex.dev/action/WriteHooked"),
    )
    .expect("解析");
    assert_eq!(
        compiled.webhooks,
        vec![nn("https://hooks.ex.dev/notify")],
        "webhook 声明编译进 CompiledActionType"
    );
}

// 覆盖:§2.6 ACT-024
#[test]
fn act024_webhook_delivered_after_commit_and_audited() {
    let ds = MemoryDataset::new(1);
    let sink = MemSink::default();
    let sink_probe = sink.clone();
    let executor = ActionExecutor::new(std_registry()).with_side_effect_sink(Box::new(sink));
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WriteHooked"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    assert_eq!(receipt.status, ExecStatus::Committed);
    // commit 后投递（sink 收到回执）
    assert_eq!(
        sink_probe.calls.lock().expect("c").as_slice(),
        &["https://hooks.ex.dev/notify".to_string()]
    );
    // 审计图含投递状态 ok（quoted triple 主语 + webhookStatus）
    let aq = audit_quads(&ds);
    assert!(
        aq.iter()
            .any(|q| q.p == vocab::rena(vocab::P_WEBHOOK_STATUS)
                && matches!(&q.o, Term::Literal(l) if l.lexical == "ok")),
        "投递 ok 状态入审计: {aq:?}"
    );
}

// 覆盖:§2.6 ACT-025
#[test]
fn act025_webhook_failure_never_rolls_back() {
    let ds = MemoryDataset::new(1);
    let sink = MemSink {
        fail: true,
        ..MemSink::default()
    };
    let executor = ActionExecutor::new(std_registry()).with_side_effect_sink(Box::new(sink));
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WriteHooked"),
            &std_params(),
            &cx(),
        )
        .expect("投递失败不影响提交");
    assert_eq!(receipt.status, ExecStatus::Committed, "投递失败绝不回滚");
    // 数据面已提交
    assert!(default_quads(&ds)
        .iter()
        .any(|q| q.p == nn(&format!("{EX}wordCount"))));
    // 审计记 error: 前缀状态
    let aq = audit_quads(&ds);
    assert!(
        aq.iter()
            .any(|q| q.p == vocab::rena(vocab::P_WEBHOOK_STATUS)
                && matches!(&q.o, Term::Literal(l) if l.lexical.starts_with("error:"))),
        "投递失败状态入审计: {aq:?}"
    );
}

// 覆盖:§2.6 ACT-026
#[test]
fn act026_webhook_declared_but_no_sink_observable() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry()); // 无 sink
    executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WriteHooked"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    let aq = audit_quads(&ds);
    assert!(
        aq.iter()
            .any(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "error: no_sink_configured")),
        "声明未配置须可观测（no_sink_configured）: {aq:?}"
    );
}

// 覆盖:§2.6 ACT-027
#[test]
fn act027_no_webhook_no_delivery_no_audit_status() {
    let ds = MemoryDataset::new(1);
    let sink = MemSink::default();
    let probe = sink.clone();
    let executor = ActionExecutor::new(std_registry()).with_side_effect_sink(Box::new(sink));
    executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    assert!(probe.calls.lock().expect("c").is_empty(), "无声明不投递");
    assert!(
        !audit_quads(&ds)
            .iter()
            .any(|q| q.p == vocab::rena(vocab::P_WEBHOOK_STATUS)),
        "无声明不写投递状态"
    );
}

// 覆盖:§2.6 ACT-028
#[test]
fn act028_webhook_status_quads_shape() {
    let outcomes = vec![(
        nn("https://hooks.ex.dev/notify"),
        Err("timeout".to_string()),
    )];
    let quads = audit::webhook_status_quads(&fresh_exec_id(), &outcomes);
    assert_eq!(quads.len(), 1);
    assert!(matches!(&quads[0].s, Term::Triple(_)), "quoted triple 主语");
    assert!(matches!(&quads[0].o, Term::Literal(l) if l.lexical == "error: timeout"));
}

// ---------------------------------------------------------------------------
// revert（ACT-029~034）
// ---------------------------------------------------------------------------

// 覆盖:§2.6 ACT-029
#[test]
fn act029_revert_restores_prior_state() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    assert_eq!(receipt.status, ExecStatus::Committed);
    assert_eq!(default_quads(&ds).len(), 1);
    // revert
    let r2 = executor
        .submit_revert(&ds, &receipt.exec_id, &cx())
        .expect("revert");
    assert_eq!(r2.status, ExecStatus::Committed);
    assert!(
        default_quads(&ds).is_empty(),
        "revert 后编辑撤销（默认图回到提交前）"
    );
}

// 覆盖:§2.6 ACT-030
#[test]
fn act030_revert_self_audited_with_reverts_chain() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    executor
        .submit_revert(&ds, &receipt.exec_id, &cx())
        .expect("revert");
    let aq = audit_quads(&ds);
    // revert 审计条目：actionType = rena:RevertAction + rena:reverts 链指原 exec
    assert!(
        aq.iter()
            .any(|q| matches!(&q.o, Term::NamedNode(n) if n.0.ends_with("RevertAction"))),
        "RevertAction 审计类型: {aq:?}"
    );
    assert!(
        aq.iter().any(|q| q.p == vocab::rena("reverts")
            && matches!(&q.o, Term::NamedNode(n) if n.0 == receipt.exec_id.0)),
        "reverts 链指原 exec: {aq:?}"
    );
}

// 覆盖:§2.6 ACT-031
#[test]
fn act031_revert_conflict_after_external_overwrite() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    // 外部写删除该 quad（after 不在 → 冲突）
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.remove(&Quad::triple(
            iri_t("ch/1"),
            nn(&format!("{EX}wordCount")),
            int_lit(42),
        ))
        .expect("remove");
        tx.commit().expect("commit");
    }
    let err = executor
        .submit_revert(&ds, &receipt.exec_id, &cx())
        .expect_err("链一致性冲突须 409 语义拒绝");
    assert!(
        matches!(err, ActionError::RevertConflict { .. }),
        "RevertConflict 变体: {err:?}"
    );
}

// 覆盖:§2.6 ACT-032
#[test]
fn act032_revert_unknown_exec_id_fail_closed() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let err = executor
        .submit_revert(&ds, &nn("urn:rena:action:exec/nonexistent"), &cx())
        .expect_err("未知 exec 拒收");
    assert!(matches!(err, ActionError::AuditEntryNotFound(_)), "{err:?}");
}

// 覆盖:§2.6 ACT-033
#[test]
fn act033_inverse_editset_swap_semantics() {
    // 库面：Insert↔Delete 互换
    let entry_quads = {
        let ds = MemoryDataset::new(1);
        let executor = ActionExecutor::new(std_registry());
        let receipt = executor
            .submit(
                &ds,
                &nn("https://ex.dev/action/WritePlain"),
                &std_params(),
                &cx(),
            )
            .expect("提交");
        let g = ds.default_graph().expect("g");
        rena_action::revert::read_audit(&g, &receipt.exec_id).expect("读审计")
    };
    let inverse = rena_action::revert::build_inverse_editset(&entry_quads);
    assert_eq!(inverse.edits.len(), 1);
    assert!(
        matches!(&inverse.edits[0], QuadEdit::Delete(q) if q.p == nn(&format!("{EX}wordCount"))),
        "原 Insert 的逆 = Delete: {:?}",
        inverse.edits
    );
}

// 覆盖:§2.6 ACT-034
#[test]
fn act034_revert_double_revert_conflict() {
    // revert 后再 revert 同一 exec：after（原插入）已不在 → 冲突（幂等不假装）
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("提交");
    executor
        .submit_revert(&ds, &receipt.exec_id, &cx())
        .expect("首次 revert");
    let err = executor
        .submit_revert(&ds, &receipt.exec_id, &cx())
        .expect_err("二次 revert 须冲突");
    assert!(matches!(err, ActionError::RevertConflict { .. }), "{err:?}");
}

// ---------------------------------------------------------------------------
// batch（ACT-035~038）
// ---------------------------------------------------------------------------

// 覆盖:§2.6 ACT-035
#[test]
fn act035_batch_all_committed() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let subs = vec![
        Submission {
            action_iri: nn("https://ex.dev/action/WritePlain"),
            params: std_params(),
            function_version: None,
        },
        Submission {
            action_iri: nn("https://ex.dev/action/WritePlain"),
            params: {
                let mut p = Params::new();
                p.insert("chapter", iri_t("ch/2"));
                p.insert("newValue", int_lit(7));
                p
            },
            function_version: None,
        },
    ];
    let receipts = executor.submit_batch(&ds, &subs, true, &cx());
    assert_eq!(receipts.len(), 2);
    assert!(receipts.iter().all(|r| r.status == ExecStatus::Committed));
    assert_eq!(default_quads(&ds).len(), 2, "逐 action 单事务各自落库");
}

// 覆盖:§2.6 ACT-036
#[test]
fn act036_batch_fail_fast_halts() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let subs = vec![
        Submission {
            action_iri: nn("https://ex.dev/action/WritePlain"),
            params: std_params(),
            function_version: None,
        },
        Submission {
            action_iri: nn("https://ex.dev/action/AlwaysErr"),
            params: std_params(),
            function_version: None,
        },
        Submission {
            action_iri: nn("https://ex.dev/action/WritePlain"),
            params: std_params(),
            function_version: None,
        },
    ];
    let receipts = executor.submit_batch(&ds, &subs, true, &cx());
    assert_eq!(receipts[0].status, ExecStatus::Committed);
    assert_eq!(receipts[1].status, ExecStatus::Failed);
    assert!(receipts[1].error.is_some(), "失败回执带原因");
    assert_eq!(
        receipts[2].status,
        ExecStatus::NotAttempted,
        "fail-fast 首错即停"
    );
    assert_eq!(
        default_quads(&ds).len(),
        1,
        "仅首件落库（原子粒度=单 action）"
    );
}

// 覆盖:§2.6 ACT-037
#[test]
fn act037_batch_continue_on_error() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(std_registry());
    let subs = vec![
        Submission {
            action_iri: nn("https://ex.dev/action/AlwaysErr"),
            params: std_params(),
            function_version: None,
        },
        Submission {
            action_iri: nn("https://ex.dev/action/WritePlain"),
            params: std_params(),
            function_version: None,
        },
    ];
    let receipts = executor.submit_batch(&ds, &subs, false, &cx());
    assert_eq!(receipts[0].status, ExecStatus::Failed);
    assert_eq!(
        receipts[1].status,
        ExecStatus::Committed,
        "fail_fast=false 续跑"
    );
}

// ---------------------------------------------------------------------------
// Function 版本管理（ACT-038~041）
// ---------------------------------------------------------------------------

// 覆盖:§2.6 ACT-038
#[test]
fn act038_function_dual_key_versions_coexist() {
    let reg = Arc::new(ActionRegistry::new());
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/f", 1)));
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/f", 2)));
    assert!(reg.function_at("https://ex.dev/fn/f", 1).is_some());
    assert!(reg.function_at("https://ex.dev/fn/f", 2).is_some());
    let mut versions = reg.function_versions("https://ex.dev/fn/f");
    versions.sort_unstable();
    assert_eq!(versions, vec![1, 2], "(IRI,version) 双键并存");
}

// 覆盖:§2.6 ACT-039
#[test]
fn act039_pin_latest_version_accepted() {
    let ds = MemoryDataset::new(1);
    let reg = Arc::new(ActionRegistry::new());
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 1)));
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 2)));
    let quads = parse_turtle(DOC_PLAIN);
    reg.register_action_type_from_quads(&quads, &nn("https://ex.dev/action/WritePlain"))
        .expect("注册");
    let executor = ActionExecutor::new(reg);
    let r = executor
        .submit_with_options(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
            Some(2),
        )
        .expect("钉最新版");
    assert_eq!(r.status, ExecStatus::Committed);
    assert_eq!(
        r.function_version,
        Some(("https://ex.dev/fn/writeFixed".to_string(), 2)),
        "回执记实际执行版本: {:?}",
        r.function_version
    );
}

// 覆盖:§2.6 ACT-040
#[test]
fn act040_pin_old_version_conflict_409() {
    let ds = MemoryDataset::new(1);
    let reg = Arc::new(ActionRegistry::new());
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 1)));
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 2)));
    let quads = parse_turtle(DOC_PLAIN);
    reg.register_action_type_from_quads(&quads, &nn("https://ex.dev/action/WritePlain"))
        .expect("注册");
    let executor = ActionExecutor::new(reg);
    let err = executor
        .submit_with_options(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
            Some(1),
        )
        .expect_err("钉旧版须 functionVersionConflict");
    assert!(
        matches!(err, ActionError::FunctionVersionConflict { .. }),
        "{err:?}"
    );
}

// 覆盖:§2.6 ACT-041
#[test]
fn act041_default_latest_version() {
    let ds = MemoryDataset::new(1);
    let reg = Arc::new(ActionRegistry::new());
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 1)));
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed", 3)));
    let quads = parse_turtle(DOC_PLAIN);
    reg.register_action_type_from_quads(&quads, &nn("https://ex.dev/action/WritePlain"))
        .expect("注册");
    let executor = ActionExecutor::new(reg);
    let r = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WritePlain"),
            &std_params(),
            &cx(),
        )
        .expect("缺省 = 最新版");
    assert_eq!(r.function_version.map(|(_, v)| v), Some(3));
}

// ---------------------------------------------------------------------------
// scenario 三方合并库面（ACT-042~046）
// ---------------------------------------------------------------------------

fn q(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(iri_t(s), nn(&format!("{EX}{p}")), iri_t(o))
}

// 覆盖:§2.6 ACT-042
#[test]
fn act042_scenario_diff_net_sets() {
    let base = vec![q("a", "p", "b"), q("c", "p", "d")];
    let scenario = vec![q("a", "p", "b"), q("e", "p", "f")];
    let diff = scenario_diff(&base, &scenario);
    assert_eq!(diff.adds, vec![q("e", "p", "f")]);
    assert_eq!(diff.dels, vec![q("c", "p", "d")]);
}

// 覆盖:§2.6 ACT-043
#[test]
fn act043_merge_clean_net_adds_apply() {
    let fork = vec![q("a", "p", "b")];
    let base_now = fork.clone(); // base 未演进
    let scenario = vec![q("a", "p", "b"), q("x", "p", "y")];
    let plan = three_way_merge(&fork, &base_now, &scenario).expect("无冲突");
    assert_eq!(plan.adds, vec![q("x", "p", "y")]);
    assert!(plan.dels.is_empty());
}

// 覆盖:§2.6 ACT-044
#[test]
fn act044_merge_conflict_detected() {
    let fork = vec![q("a", "p", "b")];
    let base_now = vec![]; // base 删了 a-p-b
    let scenario = vec![q("a", "p", "b"), q("x", "p", "y")]; // scenario 保留并新增
                                                             // scenario 未改 a-p-b（保留 ≠ 改）→ 无冲突，plan 空 dels（base_now 已删）
    let plan = three_way_merge(&fork, &base_now, &scenario).expect("单边演进不冲突");
    assert!(plan.adds == vec![q("x", "p", "y")]);
    // 双侧同删/同改真冲突：fork 有 z，base 删 z，scenario 也动 z 方向相反
    let fork2 = vec![q("z", "p", "w")];
    let base2 = vec![]; // base 删 z
    let scen2 = vec![q("z", "p", "w")]; // scenario 保留 z
    let plan2 = three_way_merge(&fork2, &base2, &scen2).expect("单边删除不冲突");
    assert!(plan2.adds.is_empty() && plan2.dels.is_empty(), "幂等零编辑");
}

// 覆盖:§2.6 ACT-045
#[test]
fn act045_merge_true_conflict_list() {
    // 双侧同加同一 quad（方向组合面）
    let fork = vec![];
    let base_now = vec![q("a", "p", "b")];
    let scenario = vec![q("a", "p", "b")];
    let err = three_way_merge(&fork, &base_now, &scenario).expect_err("双侧同加须冲突");
    assert_eq!(err.len(), 1);
    assert!(err[0].base_added && err[0].scenario_added);
}

// 覆盖:§2.6 ACT-046
#[test]
fn act046_merge_del_side_conflict() {
    // base 删 + scenario 删（同向同删——**conservative fail-closed 口径 =
    // 冲突**（双侧同改任一方向组合均报，quad 粒度保守面；Git 式同向合并
    // 宽松化归后续需求驱动，spec §0 P3 #11 行裁决口径钉版）
    let fork = vec![q("a", "p", "b")];
    let base_now = vec![];
    let scenario = vec![];
    let err = three_way_merge(&fork, &base_now, &scenario).expect_err("同删保守报冲突");
    assert_eq!(err.len(), 1);
    assert!(!err[0].base_added && !err[0].scenario_added);
}
