//! 执行管线（批 AN，ADR-AN3；深查 01 §7 论证 2 七阶段 + §5.4 TOCTOU 口径）。
//!
//! 同步七阶段（v2 无 async——深查 §10.2 trait 草案的同步化裁剪，真超时归 v3 tokio 化）：
//!
//! ```text
//! ①参数 SHACL 校验【事务外——结构校验与数据无关，无 TOCTOU（深查 §5.4）】
//! ②开写事务（Dataset::begin_write）
//! ③提交准则重估【事务内——sh:select 在事务读视图上执行（TOCTOU 消除，§5.4）】
//! ④编辑集生成（两路合流：函数路径 Function 产出 / 模板路径参数驱动实例化）
//! ⑤EditSet 校验（合法性 + 上限，ADR-AN1）
//! ⑥应用（tx 先删后插——SPARQL §3.1.3 / Jena 三段式，深查 §2.2）
//! ⑦审计写入【同事务，失败同滚（§6.2）】→ commit → ActionReceipt
//! ```
//!
//! 任一阶段失败 → **不 commit**（rena-storage `WriteTx` 无显式 rollback——错误路径
//! drop 不提交即回滚，批 A MVCC 先例）→ `ActionError`；数据与审计零残留（ACT-010）。
//!
//! 空编辑集 → `status=NoOp` **合法提交**（审计记 NoOp，深查 §6.1 no-op 边界）。
//!
//! ## 模板路径过渡裁决（ADR-AN3 台账落档）——批 AT 归口清偿
//!
//! v2 模板路径 = **程序化构造 QuadPat 编辑集**（参数驱动实例化），不走
//! `execute_update`——execute_update 逐操作独立事务且无从执行面拿回 EditSet，
//! 「编辑集先全量收集可检查」不可达（深查 §2.4.5 staged writes 语义要求）。
//!
//! **批 AT 双路径分派（ADR-AT1/AT2）**：
//! - **WHERE 为空**（`WHERE {}`/INSERT DATA/DELETE DATA/多操作合并）→ 参数驱动
//!   路径**逐字保留**：模板变量全部须有参数绑定（未绑定 →
//!   `TemplateUnbound` fail-closed，不静默跳过）；
//! - **WHERE 非空**（恰一个 DELETE/INSERT ... WHERE 操作）→ **WHERE 物化路径**
//!   （本批新增，批 AN 裁决原文明确的后续批正道）：以「编辑集先收集」形态重接
//!   rena-sparql update.rs WHERE 求值器——`materialize_modify_edits` +
//!   参数预绑定（`?param` → Term 经 prebound 代入机制注入 WHERE 求值）→
//!   `(del, ins)` quad 集 → EditSet{先删后插}。与 execute_update 的 Modify 臂
//!   逐字同构（公共内函数单源），INSERT bnode 行级 fresh 语义随源。
//!
//! **未绑定变量语义两道关（ADR-AT3，关键裁决）**：
//! - 编译期：模板全部变量 ⊆ 参数集 ∪ WHERE 输出变量集——违例加载即拒
//!   （action_type.rs 5b 校验，拼写错误防静默）；
//! - 运行期：编译期合法但该行未绑定（OPTIONAL 缺席等）→ **Jena/SPARQL §3.1.3
//!   标准语义：该 quad 跳过**（instantiate_row 既有行为，复用即得）。与批 AN
//!   「静默跳过不可接受」裁决的差异：彼时无 WHERE 物化兜底（跳过 = 静默数据
//!   损坏面），此时有 WHERE 物化语义支撑（跳过 = 规范定义的 upsert 行为，
//!   深查 §9.2 场景正依赖它：无旧值时 DELETE 侧 ?oldW 未绑定 → 跳过 = 纯插入）。

use crate::action_type::{ActionRegistry, ActionTypeKind, CompiledActionType, ModifyWhereSpec};
use crate::audit::{audit_quads, fresh_exec_id};
use crate::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use crate::error::ActionError;
use crate::function::{ActionFunction, FunctionCx, Params};
use crate::revert;
use crate::side_effect::SideEffectSink;
use crate::vocab;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::report::ValidationReport;
use rena_shacl::shape::{sh, ShapesGraph};
use rena_shacl::sparql_eval::SnapshotDataset;
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::ast::{PathExpr, PredicatePat, QuadPat, TermPat};
use rena_sparql::exec::prebound::lint_prebound_query;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_sparql::update::materialize_modify_edits;
use rena_sparql::QueryError;
use rena_storage::{Dataset, Graph, StorageError, TenantId, WriteTx};
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 模板路径 INSERT bnode fresh 全局序号（同操作内同标签共享同一 fresh bnode——
/// update.rs freshen_data_bnode 同语义；跨请求/跨执行唯一）
static ACT_BNODE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 执行状态（审计 rena:status 个体同源）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStatus {
    /// 成功提交（含非空编辑集）
    Committed,
    /// 空编辑集合法提交（深查 §6.1：no-op 合法，审计记 NoOp）
    NoOp,
    /// 批 CE（P3 #11 回拉③批量面）：执行失败（submit_batch 逐项回执标记——
    /// 失败不产生审计/数据残留，批 AN 铁律；单 submit 路径恒经 Err 返回，
    /// 本变体仅批量回执使用）
    Failed,
    /// 批 CE（批量面）：fail-fast 截断后未尝试（已提交项不回滚——原子性
    /// 粒度 = 单 action，任务书钉版）
    NotAttempted,
}

/// Action 执行回执
#[derive(Debug, Clone, PartialEq)]
pub struct ActionReceipt {
    /// 执行 IRI（审计条目主语，`urn:rena:action:exec/{nanos}-{seq}`）；
    /// 批量面 Failed/NotAttempted 回执的 exec_id 为形态占位（无对应审计条目）
    pub exec_id: NamedNode,
    /// 执行状态
    pub status: ExecStatus,
    /// 应用编辑条数（Insert + Delete 合计；NoOp/Failed/NotAttempted = 0）
    pub edits_applied: usize,
    /// 批 CE（批量面）：失败原因（status=Failed 时 Some；其余 None）
    pub error: Option<String>,
    /// 批 CE（P3 #11 回拉④监控面）：函数路径实际执行的 (函数 IRI, 版本)——
    /// Prometheus `rena_action_function_calls_total{function,version}` 计数
    /// 标签源（fuseki 装配侧消费）；模板路径/revert/批量失败回执 = None
    pub function_version: Option<(String, u64)>,
}

/// Action 执行上下文（v2 字段集——深查 §10.2 ActionContext 裁剪：
/// roles/scenario/trace 归 v3；租户一致性由调用方保证——executor 不与
/// `Dataset::tenant()` 比对，多数据集装配面归协议层后续批）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionContext {
    /// 租户（不变量 5：租户上下文全链路——审计 rena:tenant 与函数 FunctionCx 消费）
    pub tenant: TenantId,
    /// 提交者（审计 rena:submittedBy 与函数 FunctionCx 消费；None = 匿名）
    pub submitted_by: Option<Term>,
}

/// Action 执行器（同步七阶段管线；装配 = ActionRegistry 共享句柄）
pub struct ActionExecutor {
    registry: Arc<ActionRegistry>,
    /// 批 AX（ADR-AX2）：写后物化 hook（None = 零行为变化；fuseki 推理装配
    /// 注入——编辑集应用后 commit 前调用，del/ins = 编辑集双面）
    post_write_hook: Option<Arc<PostWriteHookFn>>,
    /// 批 CE（P3 #11 回拉①）：副作用投递汇（webhook——commit 成功后逐声明
    /// 投递；None = 未配置，声明了 webhook 的 Action 投递记审计
    /// `error: no_sink_configured` 可观测不静默）
    side_effect_sink: Option<Box<dyn SideEffectSink>>,
}

/// 批 AX：action 写后 hook 形态（del = Delete 面 / ins = Insert 面——调用方
/// 自行过滤图位语义，见 fuseki reasoning_http::apply_reasoning_write）
pub type PostWriteHookFn =
    dyn Fn(&mut dyn WriteTx, &[Quad], &[Quad]) -> Result<(), ActionError> + Send + Sync;

/// 批 CE（P3 #11 回拉③批量面）：单条批量提交项
#[derive(Debug, Clone, PartialEq)]
pub struct Submission {
    /// ActionType IRI
    pub action_iri: NamedNode,
    /// 参数集
    pub params: Params,
    /// 函数版本钉版（None = 最新；钉旧版且非最新 → 409 语义逐条 Failed）
    pub function_version: Option<u64>,
}

impl ActionExecutor {
    pub fn new(registry: Arc<ActionRegistry>) -> Self {
        Self {
            registry,
            post_write_hook: None,
            side_effect_sink: None,
        }
    }

    /// 批 AX（ADR-AX2）：注入写后物化 hook（builder 形态）
    pub fn with_post_write_hook(mut self, hook: Arc<PostWriteHookFn>) -> Self {
        self.post_write_hook = Some(hook);
        self
    }

    /// 批 CE（P3 #11 回拉①）：注入副作用投递汇（builder 形态；任务书签名
    /// `Box<dyn SideEffectSink>`——fuseki 侧 Arc 共享经 ArcSink 适配）
    pub fn with_side_effect_sink(mut self, sink: Box<dyn SideEffectSink>) -> Self {
        self.side_effect_sink = Some(sink);
        self
    }

    /// 提交执行一次 Action（七阶段；见模块文档）。等价
    /// `submit_with_options(ds, iri, params, cx, None)`（不钉版 = 最新函数版）
    pub fn submit<D: Dataset>(
        &self,
        ds: &D,
        action_iri: &NamedNode,
        params: &Params,
        cx: &ActionContext,
    ) -> Result<ActionReceipt, ActionError> {
        self.submit_with_options(ds, action_iri, params, cx, None)
    }

    /// 提交执行一次 Action（钉版面——批 CE P3 #11 回拉④）。
    ///
    /// 有效钉版 = 参数 `function_version`（HTTP `?version=` 面）优先，缺省回
    /// 退 ActionType 定义面 `rena:functionVersion` 声明，再缺省 = 最新版。
    /// 钉版语义：**钉旧版且非最新 → `FunctionVersionConflict`（409，报
    /// latest）**；钉版命中最新 = 正常执行（乐观并发面：双键注册表下
    /// function_at(pin) 解析不受注册竞态影响）；模板路径钉版 → 400 语义
    /// （InvalidDefinition——模板无函数版本面）。
    pub fn submit_with_options<D: Dataset>(
        &self,
        ds: &D,
        action_iri: &NamedNode,
        params: &Params,
        cx: &ActionContext,
        function_version: Option<u64>,
    ) -> Result<ActionReceipt, ActionError> {
        let compiled = self
            .registry
            .action_type(&action_iri.0)
            .ok_or_else(|| ActionError::UnknownActionType(action_iri.0.clone()))?;

        if matches!(compiled.kind, ActionTypeKind::SimulationOnly) {
            return Err(ActionError::Unsupported(format!(
                "ActionType '{}' 为仅仿真切面（SimulationOnly），不支持由 ActionExecutor 执行写事务",
                compiled.iri.0
            )));
        }

        // 钉版解析（提交期策略门——执行期 function_at 精确解析消注册竞态）
        let effective_pin = function_version.or(compiled.function_version_pin);
        if let Some(pin) = effective_pin {
            match &compiled.kind {
                ActionTypeKind::Function { iri } => {
                    let latest = self
                        .registry
                        .function(&iri.0)
                        .ok_or_else(|| ActionError::UnknownFunction(iri.0.clone()))?
                        .version();
                    if pin != latest {
                        return Err(ActionError::FunctionVersionConflict {
                            function: iri.0.clone(),
                            requested: pin,
                            latest,
                        });
                    }
                }
                ActionTypeKind::Template { .. } => {
                    return Err(ActionError::InvalidDefinition(
                        "版本钉版仅适用于函数路径 Action（模板路径无函数版本面）".into(),
                    ));
                }
                ActionTypeKind::SimulationOnly => {
                    return Err(ActionError::Unsupported(
                        "SimulationOnly ActionType 不支持版本钉版或执行".into(),
                    ));
                }
            }
        }

        // ① 参数 SHACL 校验【事务外】
        let focus = NamedNode::new(vocab::ACTION_FOCUS);
        let param_bindings = resolve_param_bindings(&compiled, params)?;
        let report = self.validate_params(&compiled, &focus, &param_bindings)?;
        if !report.conforms {
            return Err(ActionError::ParamValidation { report });
        }

        // ② 开写事务（失败路径 = drop 不 commit 即回滚）
        let mut tx = ds
            .begin_write()
            .map_err(|e| ActionError::Storage(e.to_string()))?;
        match self.stages_in_tx(
            ds,
            &compiled,
            params,
            cx,
            &param_bindings,
            effective_pin,
            &mut *tx,
        ) {
            Ok(receipt) => {
                tx.commit()
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
                // 批 CE（P3 #11 回拉①）：webhook 投递在 commit 后——失败绝不
                // 回滚已提交事务（任务书铁律；结果独立小事务回写审计图）
                self.deliver_webhooks(ds, &compiled, &receipt);
                Ok(receipt)
            }
            Err(e) => Err(e), // tx drop → 数据与审计零残留
        }
    }

    /// ① 参数 SHACL 校验：参数装配为临时焦点节点 quads（焦点 =
    /// `urn:rena:action:focus`，各参数 path IRI 作谓语），参数 shape 闭包注入
    /// `sh:targetNode` 焦点后经 rena-shacl CoreValidator 校验——SHACL Core 标准
    /// 报告结构化传播；SPARQL 组件面无委托忽略 + WARN（批 N ADR-N4 现状口径，
    /// 准则独立走 rena:submissionCriteria）
    fn validate_params(
        &self,
        compiled: &CompiledActionType,
        focus: &NamedNode,
        param_bindings: &[(NamedNode, Term)],
    ) -> Result<ValidationReport, ActionError> {
        let Some(shape_root) = &compiled.shape_root else {
            // 无参数 shape：空参数 Action（深查 §6.1 合法）——参数集非空时已在
            // resolve_param_bindings 以 UnknownParam 拒绝，此处无可校验面
            return Ok(ValidationReport {
                conforms: true,
                ..ValidationReport::default()
            });
        };
        let focus_term = Term::NamedNode(focus.clone());
        // 焦点节点临时数据图（永不落库——本地 Vec 生命周期）
        let data = QuadVecGraph(
            param_bindings
                .iter()
                .map(|(p, v)| Quad::triple(focus_term.clone(), p.clone(), v.clone()))
                .collect(),
        );
        // shapes = 闭包 + sh:targetNode 焦点注入（target 展开入口；编译期已过
        // from_quads 良构校验，运行期再失败按不可达防御映射）
        let mut shape_quads = compiled.shape_closure.clone();
        shape_quads.push(Quad::triple(
            shape_root.clone(),
            sh("targetNode"),
            focus_term,
        ));
        let shapes = ShapesGraph::from_quads(&shape_quads).map_err(|e| {
            ActionError::InvalidDefinition(format!(
                "运行期 shapes 解析失败（编译期已过——不可达防御）: {e}"
            ))
        })?;
        CoreValidator::new()
            .validate(&data, &shapes)
            .map_err(|e| ActionError::Sparql(format!("参数校验求值失败: {e}")))
    }

    /// ③~⑦ 事务内五阶段（任一失败 → Err → 调用方 drop tx）。
    /// 批 CE：`fn_pin` = 有效函数版本钉版（Some 时函数路径经
    /// `function_at(iri, pin)` 精确解析——双键注册表下钉版确定性执行）
    #[allow(clippy::too_many_arguments)]
    fn stages_in_tx<D: Dataset>(
        &self,
        ds: &D,
        compiled: &CompiledActionType,
        params: &Params,
        cx: &ActionContext,
        param_bindings: &[(NamedNode, Term)],
        fn_pin: Option<u64>,
        tx: &mut dyn WriteTx,
    ) -> Result<ActionReceipt, ActionError> {
        // 事务读视图（准则重估 + 函数只读访问共用 = 已提交态；函数内无
        // read-after-write——v2 限化，深查 §7 论证 2 PoC 项 3）
        let graph = ds
            .default_graph()
            .map_err(|e| ActionError::Storage(e.to_string()))?;

        // ③ 提交准则重估【事务内】：$this = 参数焦点节点 + 各参数按名预绑；
        // SELECT 返回行 = 违反（SHACL-SPARQL 标准极性，ADR-AN2 钉版）
        let focus = Term::NamedNode(NamedNode::new(vocab::ACTION_FOCUS));
        let mut prebound: HashMap<String, Term> = HashMap::new();
        prebound.insert("this".to_string(), focus);
        for (name, value) in params.iter() {
            prebound.insert(name.to_string(), value.clone());
        }
        for crit in &compiled.criteria {
            let rows = run_criteria_select(ds, &graph, &crit.select, &prebound)?;
            if !rows.is_empty() {
                return Err(ActionError::CriteriaFailed {
                    message: crit
                        .message
                        .clone()
                        .unwrap_or_else(|| "提交准则不满足".to_string()),
                });
            }
        }

        // ④ 编辑集生成（两路合流 EditSet，ADR-AN1；模板路径批 AT 双分派：
        // WHERE 非空 → WHERE 物化 / WHERE 空 → 参数驱动逐字保留）。
        // 批 CE：函数路径记录实际执行版本（回执 function_version + 审计
        // rena:functionVersion 同源——calls 档版本面）
        let mut executed_fn_version: Option<(String, u64)> = None;
        let edit_set = match &compiled.kind {
            ActionTypeKind::Function { iri } => {
                let f: Arc<dyn ActionFunction> = match fn_pin {
                    Some(pin) => self
                        .registry
                        .function_at(&iri.0, pin)
                        .ok_or_else(|| ActionError::UnknownFunction(iri.0.clone()))?,
                    None => self
                        .registry
                        .function(&iri.0)
                        .ok_or_else(|| ActionError::UnknownFunction(iri.0.clone()))?,
                };
                executed_fn_version = Some((iri.0.clone(), f.version()));
                let fcx = FunctionCx {
                    graph: &graph,
                    tenant: cx.tenant,
                    submitted_by: cx.submitted_by.clone(),
                };
                f.generate(params, &fcx)?
            }
            ActionTypeKind::Template {
                delete,
                insert,
                where_spec,
            } => match where_spec {
                Some(spec) => materialize_where_template(ds, &graph, delete, insert, spec, params)?,
                None => instantiate_template(delete, insert, params)?,
            },
            ActionTypeKind::SimulationOnly => {
                return Err(ActionError::Unsupported(format!(
                    "ActionType '{}' 为 SimulationOnly，不支持事务写入",
                    compiled.iri.0
                )));
            }
        };

        // ⑤ EditSet 校验（合法性 + 上限 + provenance 对齐）
        edit_set.validate()?;

        // ⑥ 应用（同事务先删后插；remove/insert 返回值 bool 丢弃——SPARQL 集合
        // 语义：DELETE 不存在/INSERT 已存在 = 幂等 no-op）
        for e in &edit_set.edits {
            if let QuadEdit::Delete(q) = e {
                tx.remove(q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
        }
        for e in &edit_set.edits {
            if let QuadEdit::Insert(q) = e {
                tx.insert(q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
        }

        // 批 AX（ADR-AX2）：写后物化 hook（推理装配注入；编辑集双面传参——
        // 图位过滤在 hook 实现侧）
        if let Some(hook) = &self.post_write_hook {
            let del: Vec<Quad> = edit_set
                .edits
                .iter()
                .filter_map(|e| match e {
                    QuadEdit::Delete(q) => Some(q.clone()),
                    _ => None,
                })
                .collect();
            let ins: Vec<Quad> = edit_set
                .edits
                .iter()
                .filter_map(|e| match e {
                    QuadEdit::Insert(q) => Some(q.clone()),
                    _ => None,
                })
                .collect();
            hook(tx, &del, &ins)?;
        }

        // ⑦ 审计写入【同事务】；空编辑集 → NoOp 合法提交（深查 §6.1）
        let status = if edit_set.is_empty() {
            ExecStatus::NoOp
        } else {
            ExecStatus::Committed
        };
        let exec_id = fresh_exec_id();
        for q in audit_quads(
            &exec_id,
            &compiled.iri,
            compiled.version,
            cx,
            param_bindings,
            &edit_set,
            &status,
            executed_fn_version.as_ref().map(|(_, v)| *v),
        ) {
            tx.insert(&q)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }

        Ok(ActionReceipt {
            exec_id,
            status,
            edits_applied: edit_set.len(),
            error: None,
            function_version: executed_fn_version,
        })
    }

    /// 批 CE（P3 #11 回拉①）：webhook 投递（commit 成功后逐声明；失败绝不
    /// 回滚已提交事务）。投递结果回写审计图（**独立小事务**——投递面故障
    /// 不影响已提交数据；审计写入自身失败仅 WARN 日志，不再升格）。
    fn deliver_webhooks<D: Dataset>(
        &self,
        ds: &D,
        compiled: &CompiledActionType,
        receipt: &ActionReceipt,
    ) {
        if compiled.webhooks.is_empty() {
            return;
        }
        let outcomes: Vec<(NamedNode, Result<(), String>)> = match &self.side_effect_sink {
            Some(sink) => compiled
                .webhooks
                .iter()
                .map(|url| {
                    let r = sink.deliver(&url.0, receipt).map_err(|e| e.0);
                    (url.clone(), r)
                })
                .collect(),
            // 声明了 webhook 但未配置 sink——可观测不静默（投递状态如实记
            // no_sink_configured；装配面配置注入归收口）
            None => compiled
                .webhooks
                .iter()
                .map(|url| (url.clone(), Err("no_sink_configured".to_string())))
                .collect(),
        };
        for (url, r) in &outcomes {
            if let Err(reason) = r {
                tracing::warn!(
                    exec = %receipt.exec_id.0,
                    url = %url.0,
                    reason = %reason,
                    "webhook 投递失败（已提交事务不回滚，状态记审计）"
                );
            }
        }
        let status_quads = crate::audit::webhook_status_quads(&receipt.exec_id, &outcomes);
        let write = || -> Result<(), ActionError> {
            let mut tx = ds
                .begin_write()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            for q in &status_quads {
                tx.insert(q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
            tx.commit().map_err(|e| ActionError::Storage(e.to_string()))
        };
        if let Err(e) = write() {
            tracing::warn!(
                exec = %receipt.exec_id.0,
                error = %e,
                "webhook 投递状态审计写入失败（数据面不受影响）"
            );
        }
    }

    /// 批 CE（P3 #11 回拉③）：revert——审计自足逆编辑集 + 链一致性 + 单
    /// 事务应用 + revert 自身入审计。
    ///
    /// **并发模式（并发规范 §5 一票否决面——write_quads_validated 等价）**：
    /// 乐观重试循环（批 BO 热修版同构），「编辑 = 持门时刻最新已提交状态的
    /// 函数」按下列不变量成立：
    /// 1. `v0 = committed_version()` **先于**链校验物化（read_audit +
    ///    build_inverse + check_chain_consistency）；
    /// 2. `begin_write`（持门，退避重试）后复核版本：`!= v0` → 物化期间有
    ///    并发提交插队 → **释放门、丢弃、门外重物化重试**（预算 64 轮——
    ///    write_quads_validated 同值）；
    /// 3. 版本不变 → 校验基于的状态覆盖 [v0, 持门] 全程无提交（v0 先于校验
    ///    读取，门内复核截断后窗）→ 链校验结论对持门时刻状态有效；
    /// 4. 应用 → hook → 审计 → commit。
    ///
    /// 引擎无版本观测（committed_version = None）时保守退化为两步形态
    /// （write_quads_validated 同口径——嵌入式单线程调用方无并发面）。
    ///
    /// 语义面：revert 自身入审计（actionType = rena:RevertAction +
    /// rena:reverts 链 + submittedBy 继承 cx）；**不做** webhook 投递
    /// （RevertAction 是合成类型无声明面——原文外）。
    pub fn submit_revert<D: Dataset>(
        &self,
        ds: &D,
        exec_id: &NamedNode,
        cx: &ActionContext,
    ) -> Result<ActionReceipt, ActionError> {
        let mut remaining_retries = 64u32;
        loop {
            let graph = revert::default_graph_of(ds)?;
            // ① 版本锚先于物化（见函数文档不变量 1）
            let v0 = ds.committed_version();
            // ② 读审计 → 逆编辑集 → 链一致性（冲突 → 409 语义直接上抛不重试——
            //    冲突是状态面判定非竞态，重试无收敛期望）
            let (entry, inverse) = revert::rematerialize_revert(&graph, exec_id)?;
            // ③ 持门（退避重试——并发规范 §2 CAS 判据 + §3.5 退避纪律）
            let mut tx = begin_write_backoff(ds)?;
            // ④ 门内复核：插队 → 释门重物化
            if v0.is_some_and(|v| ds.committed_version() != Some(v)) {
                drop(tx);
                remaining_retries -= 1;
                if remaining_retries == 0 {
                    return Err(ActionError::Storage(
                        "revert 写乐观重试预算耗尽（64 轮版本验证未收敛——并发写竞争异常形态）"
                            .into(),
                    ));
                }
                continue;
            }
            // ⑤ 应用逆编辑集（先删后插——管线第⑥阶段同序）
            for e in &inverse.edits {
                if let QuadEdit::Delete(q) = e {
                    tx.remove(q)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                }
            }
            for e in &inverse.edits {
                if let QuadEdit::Insert(q) = e {
                    if let Some(gn) = &q.g {
                        let _ = tx.create_graph(gn);
                    }
                    tx.insert(q)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                }
            }
            // ⑥ 写后物化 hook（推理装配同源——revert 是写路径，物化即时性
            //    与 submit 同要求）
            if let Some(hook) = &self.post_write_hook {
                let del: Vec<Quad> = inverse
                    .edits
                    .iter()
                    .filter_map(|e| match e {
                        QuadEdit::Delete(q) => Some(q.clone()),
                        _ => None,
                    })
                    .collect();
                let ins: Vec<Quad> = inverse
                    .edits
                    .iter()
                    .filter_map(|e| match e {
                        QuadEdit::Insert(q) => Some(q.clone()),
                        _ => None,
                    })
                    .collect();
                hook(tx.as_mut(), &del, &ins)?;
            }
            // ⑦ revert 自身入审计（同事务——失败同滚零残留铁律保持）
            let status = if inverse.is_empty() {
                ExecStatus::NoOp
            } else {
                ExecStatus::Committed
            };
            let new_exec_id = fresh_exec_id();
            for q in revert::revert_audit_quads(&new_exec_id, &entry, cx, &inverse, &status) {
                tx.insert(&q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            return Ok(ActionReceipt {
                exec_id: new_exec_id,
                status,
                edits_applied: inverse.len(),
                error: None,
                function_version: None,
            });
        }
    }

    /// 批 CE（P3 #11 回拉③批量面）：批量提交——**逐 action 独立单事务**
    /// （原子性粒度 = 单 action，任务书钉版：已提交不回滚）。
    ///
    /// - 每项经 `submit_with_options` 完整七阶段（含 webhook 投递面）；
    /// - `fail_fast = true`：首错即停——后续项回执标 `NotAttempted`（已
    ///   提交项不回滚）；`false`：逐项独立成败（Failed 回执携带原因串）；
    /// - 回执数组与提交数组**等长同序**（index 对齐——HTTP 面逐项状态
    ///   呈现的契约）。
    pub fn submit_batch<D: Dataset>(
        &self,
        ds: &D,
        submissions: &[Submission],
        fail_fast: bool,
        cx: &ActionContext,
    ) -> Vec<ActionReceipt> {
        let mut out: Vec<ActionReceipt> = Vec::with_capacity(submissions.len());
        let mut halted = false;
        for sub in submissions {
            if halted {
                out.push(ActionReceipt {
                    exec_id: fresh_exec_id(), // 形态占位（无审计条目——注释见 Receipt 字段）
                    status: ExecStatus::NotAttempted,
                    edits_applied: 0,
                    error: None,
                    function_version: None,
                });
                continue;
            }
            match self.submit_with_options(
                ds,
                &sub.action_iri,
                &sub.params,
                cx,
                sub.function_version,
            ) {
                Ok(r) => out.push(r),
                Err(e) => {
                    out.push(ActionReceipt {
                        exec_id: fresh_exec_id(),
                        status: ExecStatus::Failed,
                        edits_applied: 0,
                        error: Some(e.to_string()),
                        function_version: None,
                    });
                    if fail_fast {
                        halted = true;
                    }
                }
            }
        }
        out
    }
}

/// 单写者门冲突退避（并发规范 §2/§3.5 判据——rena-sparql update.rs
/// begin_write_backoff 同形：10ms × 200 = 2s 预算；WriteConflict 可重试
/// 信号消隐自旋，预算耗尽上抛可辨识错误）。Tx 关联类型无 'static 保证——
/// 借用 ds 生命周期。
fn begin_write_backoff<D: Dataset>(ds: &D) -> Result<Box<D::Tx>, ActionError> {
    let mut remaining_tries = 200u32;
    loop {
        match ds.begin_write() {
            Ok(tx) => return Ok(tx),
            Err(StorageError::WriteConflict) if remaining_tries > 0 => {
                remaining_tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(ActionError::Storage(e.to_string())),
        }
    }
}

/// 参数 → (path IRI, 值) 解析：参数名 = sh:path 本地名（ADR-AN2 约定）；
/// 未声明参数名 fail-closed 拒绝（UnknownParam）
fn resolve_param_bindings(
    compiled: &CompiledActionType,
    params: &Params,
) -> Result<Vec<(NamedNode, Term)>, ActionError> {
    let mut out = Vec::with_capacity(params.len());
    for (name, value) in params.iter() {
        let path = compiled
            .param_paths
            .get(name)
            .ok_or_else(|| ActionError::UnknownParam(name.to_string()))?;
        out.push((path.clone(), value.clone()));
    }
    Ok(out)
}

/// 准则 SELECT 执行（事务读视图 + prebound；批 N SparqlEvaluator 生产桥 run 同构：
/// parse → translate → 形态校验 → prebound lint → execute_algebra_with_config）
fn run_criteria_select<D: Dataset>(
    ds: &D,
    graph: &D::G,
    select: &str,
    prebound: &HashMap<String, Term>,
) -> Result<Vec<Bindings>, ActionError> {
    let q = parse_query(select).map_err(|e| ActionError::Sparql(format!("准则查询解析: {e}")))?;
    let alg =
        algebra::translate(&q).map_err(|e| ActionError::Sparql(format!("准则查询翻译: {e}")))?;
    if !matches!(alg.form, QueryForm::Select { .. }) {
        return Err(ActionError::Sparql(
            "准则查询非 SELECT 形态（编译期已校验——不可达防御）".into(),
        ));
    }
    let pb_keys: HashSet<String> = prebound.keys().cloned().collect();
    lint_prebound_query(&alg.pattern, &pb_keys)
        .map_err(|e| ActionError::Sparql(format!("准则查询 prebound lint 拒绝: {e}")))?;
    let snapshot = SnapshotDataset::new(graph, ds.tenant());
    let cfg = ExecConfig {
        union_default: false,
        prebound: if prebound.is_empty() {
            None
        } else {
            Some(prebound.clone())
        },
        custom_fn: None,
        embedding_index: None,
        // 批 AQ（ADR-AQ3）：rena-sparql ExecConfig 加字段的机械编译修复
        //（准则求值面无神经打分注入——零行为改动；台账 batchAQ 边界注记）
        score_registry: None,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
    };
    execute_algebra_with_config(&snapshot, &alg, &cfg)
        .map_err(|e| ActionError::Sparql(format!("准则查询执行: {e}")))
}

/// Vec<Quad> → Graph 适配（参数焦点节点临时数据图——rena-shacl validate 需要
/// `&dyn ReadOnlySnapshot`，blanket impl 经 Graph 生效；rena-shacl w3c runner 同型）
struct QuadVecGraph(Vec<Quad>);

impl Graph for QuadVecGraph {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        // s/p/o 克隆入闭包（三参生命周期独立，`+ '_` 统一约束下借用不可达——
        // owned 化是本形态标准解）
        let s = s.cloned();
        let p = p.cloned();
        let o = o.cloned();
        Box::new(
            self.0
                .iter()
                .filter(move |q| {
                    s.as_ref().is_none_or(|t| &q.s == t)
                        && p.as_ref().is_none_or(|pn| &q.p == pn)
                        && o.as_ref().is_none_or(|t| &q.o == t)
                })
                .cloned(),
        )
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        // 参数临时图恒默认图（焦点节点 quads 的 g=None）
        Box::new(std::iter::empty())
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

/// QuadPat 内变量名收集（provenance.params 用；排序去重确定性）
fn pat_param_names(qp: &QuadPat) -> Vec<String> {
    let mut vars: Vec<String> = Vec::new();
    fn term_vars(t: &TermPat, vars: &mut Vec<String>) {
        if let TermPat::Var(v) = t {
            vars.push(v.clone());
        }
        // TripleTerm/Reified 模板项在 instantiate_term 一律 Unsupported 拒绝，
        // 其内部变量无需收集
    }
    if let Some(g) = &qp.g {
        term_vars(g, &mut vars);
    }
    term_vars(&qp.triple.s, &mut vars);
    term_vars(&qp.triple.o, &mut vars);
    if let PredicatePat::Path(PathExpr::Iri(v)) = &qp.triple.p {
        if let Some(var) = v.strip_prefix('?') {
            vars.push(var.to_string());
        }
    }
    vars.sort();
    vars.dedup();
    vars
}

/// 模板路径 WHERE 物化（批 AT，ADR-AT1/AT2）：参数预绑定（`?param` → Term，
/// prebound 代入机制——批 N ADR-N2' 同源）注入 rena-sparql update.rs WHERE
/// 求值器 → `(del, ins)` quad 集 → EditSet{先删后插序}。
///
/// - WHERE 求值读视图 = 准则同款事务读视图（SnapshotDataset）——Jena 三段式
///   「WHERE 对原图求值」（深查 §2.2/§3.4）：编辑集在应用（第⑥阶段）前不落图，
///   物化时刻读视图即原快照；
/// - prebound 形态 lint 拒绝（MINUS/VALUES/SERVICE 等代入不支持面——WHERE
///   pattern 与参数集均静态、拒绝确定）映射 `Unsupported`（400 语义）；
///   其余求值错误映射 `Sparql`；
/// - provenance = `Template` + **提交参数名全集**：WHERE 物化行由「参数 ×
///   WHERE 绑定」共同驱动，扁平 (del, ins) 无法恢复逐 quad 的模板归因——
///   参数值已由审计参数区（quoted triple）完整记录，此处记驱动参数名集；
/// - 运行期行内未绑定变量（OPTIONAL 缺席等）→ Jena/SPARQL §3.1.3 跳过该
///   quad（materialize_modify_edits/instantiate_row 源语义——ADR-AT3 两道关
///   的运行期关，见模块文档）。
fn materialize_where_template<D: Dataset>(
    ds: &D,
    graph: &D::G,
    delete: &[QuadPat],
    insert: &[QuadPat],
    spec: &ModifyWhereSpec,
    params: &Params,
) -> Result<EditSet, ActionError> {
    let mut prebound: Bindings = HashMap::new();
    for (name, value) in params.iter() {
        prebound.insert(name.to_string(), value.clone());
    }
    let snapshot = SnapshotDataset::new(graph, ds.tenant());
    let (del, ins) = materialize_modify_edits(
        &snapshot,
        spec.with.as_deref(),
        delete,
        insert,
        &spec.pattern,
        &spec.using,
        &spec.using_named,
        &prebound,
    )
    .map_err(|e| match e {
        QueryError::Unsupported(msg) => {
            ActionError::Unsupported(format!("模板 WHERE 形态不支持参数代入: {msg}"))
        }
        other => ActionError::Sparql(format!("模板 WHERE 物化失败: {other}")),
    })?;
    let mut out = EditSet::new();
    let prov = EditProvenance {
        source: EditSource::Template,
        params: params.iter().map(|(n, _)| n.to_string()).collect(),
    };
    for q in del {
        out.push(QuadEdit::Delete(q), prov.clone());
    }
    for q in ins {
        out.push(QuadEdit::Insert(q), prov.clone());
    }
    Ok(out)
}

/// 模板路径编辑集实例化（ADR-AN3 过渡裁决：参数驱动——见模块文档；批 AT 起
/// 仅为 WHERE 为空路径的实例化面）
fn instantiate_template(
    delete: &[QuadPat],
    insert: &[QuadPat],
    params: &Params,
) -> Result<EditSet, ActionError> {
    let mut out = EditSet::new();
    // bnode fresh 表跨 delete/insert 共享：delete 模板解析期已拒 bnode（批 E C2），
    // 实际只有 insert 侧写入；同执行内同标签共享同一 fresh bnode
    let mut bnode_map: HashMap<String, String> = HashMap::new();
    for qp in delete {
        let q = instantiate_quad_pat(qp, params, &mut bnode_map, false)?;
        out.push(
            QuadEdit::Delete(q),
            EditProvenance {
                source: EditSource::Template,
                params: pat_param_names(qp),
            },
        );
    }
    for qp in insert {
        let q = instantiate_quad_pat(qp, params, &mut bnode_map, true)?;
        out.push(
            QuadEdit::Insert(q),
            EditProvenance {
                source: EditSource::Template,
                params: pat_param_names(qp),
            },
        );
    }
    Ok(out)
}

/// 单条 QuadPat → Quad（参数驱动实例化；未绑定变量 fail-closed）
fn instantiate_quad_pat(
    qp: &QuadPat,
    params: &Params,
    bnode_map: &mut HashMap<String, String>,
    is_insert: bool,
) -> Result<Quad, ActionError> {
    let g = match &qp.g {
        None => None,
        Some(TermPat::Iri(i)) => Some(NamedNode::new(i.clone())),
        Some(TermPat::Var(v)) => match params.get(v) {
            Some(Term::NamedNode(n)) => Some(n.clone()),
            Some(other) => {
                return Err(ActionError::IllegalEdit(format!(
                    "模板图名参数 ?{v} 绑定非 IRI: {other:?}"
                )))
            }
            None => return Err(ActionError::TemplateUnbound { var: v.clone() }),
        },
        Some(other) => {
            return Err(ActionError::Unsupported(format!(
                "模板图名仅支持 IRI/参数变量: {other:?}"
            )))
        }
    };
    let p = match &qp.triple.p {
        PredicatePat::Iri(s) => NamedNode::new(s.clone()),
        // 变量谓语占位（update.rs instantiate_row 同形态识别：Path(Iri("?v"))）
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            let var = v.strip_prefix('?').unwrap_or(v);
            match params.get(var) {
                Some(Term::NamedNode(n)) => n.clone(),
                Some(other) => {
                    return Err(ActionError::IllegalEdit(format!(
                        "模板谓语参数 ?{var} 绑定非 IRI: {other:?}"
                    )))
                }
                None => {
                    return Err(ActionError::TemplateUnbound {
                        var: var.to_string(),
                    })
                }
            }
        }
        other => {
            return Err(ActionError::Unsupported(format!(
                "模板谓语仅支持 IRI/参数变量（属性路径模板归后续批）: {other:?}"
            )))
        }
    };
    let s = instantiate_term(&qp.triple.s, params, bnode_map, is_insert)?;
    let o = instantiate_term(&qp.triple.o, params, bnode_map, is_insert)?;
    Ok(Quad { g, s, p, o })
}

/// 模板项实例化：Var 查参数（未绑定 → TemplateUnbound fail-closed）；
/// INSERT bnode → 执行级 fresh（`__act_{全局序号}_{标签}`）；DELETE bnode →
/// 防御拒绝（解析期已拒，正常不可达）；triple term/reified 模板项 → v2 Unsupported
fn instantiate_term(
    t: &TermPat,
    params: &Params,
    bnode_map: &mut HashMap<String, String>,
    is_insert: bool,
) -> Result<Term, ActionError> {
    match t {
        TermPat::Iri(s) => Ok(Term::NamedNode(NamedNode::new(s.clone()))),
        TermPat::Literal(lex, dt, lang, dir) => Ok(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::Var(v) => params
            .get(v)
            .cloned()
            .ok_or_else(|| ActionError::TemplateUnbound { var: v.clone() }),
        TermPat::BlankNode(b) => {
            if is_insert {
                let fresh = bnode_map.entry(b.clone()).or_insert_with(|| {
                    format!(
                        "__act_{}_{b}",
                        ACT_BNODE_SEQ.fetch_add(1, Ordering::Relaxed)
                    )
                });
                Ok(Term::BlankNode(fresh.clone()))
            } else {
                Err(ActionError::IllegalEdit(format!(
                    "DELETE 模板含 bnode（解析期应已拒绝——不可达防御）: {b}"
                )))
            }
        }
        TermPat::TripleTerm(_) | TermPat::Reified(_) => Err(ActionError::Unsupported(
            "模板 triple term/reified 项归后续批（v2 参数驱动限化）".into(),
        )),
    }
}
