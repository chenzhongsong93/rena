//! Living Ontology v2 控制面：`SchemaEpochService`（`T-01, T-12, T-17`）。
//! 含启动自检（$S_{\text{ttl}} \triangle S_{\text{rust}} = \emptyset$ + 元 SHACL 探针）、门外五道安检与单事务 CAS 不可变纪元提交、无损 TriG 1.2 回导。

use crate::feed::append_feed_events_in_tx_with_floor;
use crate::schema_epoch_io::{
    bool_true_lit, cached_rmeta_quads, cached_rmeta_shapes, compile_index_and_shapes,
    compile_srl_rules_from_quads, compute_quads_digest, non_neg_int_lit, parse_payload_quads,
    read_authority_mode_explicit, read_canonical_graphs, read_control_state_from_graph,
    read_epoch_quads_from_dataset, read_epoch_quads_from_graph, reject_rmeta_subject_writes,
    run_meta_shacl, serialize_epoch_quads, validate_canonical_graphs,
    write_authority_and_canonical_graphs, LO_SYS_EPOCH_REGISTERED, RDF_TYPE,
};
use crate::sparql_bridge::LoSparqlBridge;
use crate::{tx_insert_quad, tx_replace_control_prop};
use rena_lo_ops::{check_mode_immutable, dedup_quads_canonical, MetaOntologyIndex};
use rena_lo_spi::{
    removed_rmeta_replacement_hint, schema_epoch_graph_iri, AuthorityMode, LoError,
    LoFeedEventPayload, LoResult, SchemaEpochSnapshot, ALL_RMETA_VOCAB_IRIS, LO_CONTROL_GRAPH,
    LO_SYS_ACTIVE_EPOCH, LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN, RMETA_EPOCH, RMETA_NS,
    RMETA_SUPERSEDES,
};
use rena_owl::srl::ast::SrlRuleSet;
use rena_owl::srl::Stratum;
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::CoreValidator;
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_compiler::{compile_meta_bindings_checked, detect_removed_rmeta_primitive};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// `PUT/PATCH /lo/schema` 发布选项（主权模式一次锁定与正典多命名图配置）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaLoadOptions {
    pub authority_mode: Option<AuthorityMode>,
    pub canonical_graphs: Option<Vec<String>>,
    pub require_precondition: bool,
}

/// 纪元预编译规则与快照缓存条目
#[derive(Debug, Clone)]
pub struct CompiledEpochEntry {
    pub snapshot: SchemaEpochSnapshot,
    pub raw_quads: Arc<Vec<Quad>>,
    pub ruleset: Option<Arc<SrlRuleSet>>,
    pub strata: Arc<Vec<Stratum>>,
    pub rule_iris: Arc<Vec<String>>,
    pub ontology_index: Arc<MetaOntologyIndex>,
    pub user_shapes: Option<Arc<ShapesGraph>>,
}

/// 纯同步 Schema 纪元管理服务（per-dataset 内存缓存，严禁持锁做存储写入）
pub struct SchemaEpochService {
    bridge: Arc<LoSparqlBridge>,
    cache: RwLock<BTreeMap<(usize, String), Arc<CompiledEpochEntry>>>,
}

impl Default for SchemaEpochService {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemaEpochService {
    pub fn new() -> Self {
        Self {
            bridge: Arc::new(LoSparqlBridge::new()),
            cache: RwLock::new(BTreeMap::new()),
        }
    }

    /// 进程启动期 Fail-Closed 双向闭合与元形状自检（Lock 3）
    pub fn boot_self_check(&self) -> LoResult<()> {
        let rmeta_quads = cached_rmeta_quads()?;
        let shapes = cached_rmeta_shapes()?;

        // 1. S_ttl Δ S_rust == ∅ 双向闭合核验
        let mut ttl_subjects = BTreeSet::new();
        for q in rmeta_quads.iter() {
            if let Term::NamedNode(n) = &q.s {
                if n.0.starts_with(RMETA_NS) {
                    ttl_subjects.insert(n.0.as_str());
                }
            }
        }
        let rust_subjects: BTreeSet<&str> = ALL_RMETA_VOCAB_IRIS.iter().copied().collect();
        if ttl_subjects != rust_subjects {
            let only_ttl: Vec<_> = ttl_subjects.difference(&rust_subjects).collect();
            let only_rust: Vec<_> = rust_subjects.difference(&ttl_subjects).collect();
            return Err(LoError::BootSelfCheckFailed(format!(
                "rmeta.ttl and ALL_RMETA_VOCAB_IRIS mismatch: only_ttl={only_ttl:?}, only_rust={only_rust:?}"
            )));
        }

        // 2. 元形状正检：rmeta.ttl 自身必须 conforms == true
        let validator = CoreValidator::with_sparql_evaluator(self.bridge.clone());
        let ok_report = run_meta_shacl(&validator, shapes, &[], rmeta_quads)?;
        if !ok_report.conforms {
            return Err(LoError::BootSelfCheckFailed(format!(
                "rmeta.ttl failed self-validation against rmeta-shapes.ttl: {} violations",
                ok_report.results.len()
            )));
        }

        // 3. 四组负向自检探针，确保 Core 形状与 sh:SPARQLConstraint 桥真实通电而非空跑
        let pfx = "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n@prefix ex: <https://example.org/probe#> .\n";
        let probes = [
            (
                "missing_perspective_domain",
                "ex:badExp rdfs:subPropertyOf rmeta:coPresence .\n",
            ),
            (
                "invalid_belief_truth_value",
                "ex:b1 a rmeta:Belief ; rdf:reifies <<( ex:s ex:p ex:o )>> ; rmeta:holder ex:h ; rmeta:truthValue ex:InvalidTruth .\n",
            ),
            ("missing_valid_from", "ex:rule1 a rmeta:Rule .\n"),
            (
                "open_slot_missing_candidate",
                "ex:slot1 a rmeta:Open ; rmeta:about ex:s ; rmeta:onProperty ex:p .\n",
            ),
        ];
        for (probe_name, body) in probes {
            let probe_quads =
                parse_payload_quads(format!("{pfx}{body}").as_bytes(), RdfFormat::Turtle)?;
            if run_meta_shacl(&validator, shapes, &probe_quads, rmeta_quads)?.conforms {
                return Err(LoError::BootSelfCheckFailed(format!(
                    "negative meta-SHACL probe '{probe_name}' unexpectedly conformed"
                )));
            }
        }
        Ok(())
    }

    /// `PUT /lo/schema`（全量替换新纪元）或 `PATCH /lo/schema`（基于当前纪元合并增量生成新不可变纪元）
    #[allow(clippy::too_many_arguments)]
    pub fn publish_epoch<D: Dataset>(
        &self,
        dataset: &D,
        dataset_incarnation: usize,
        dataset_name: &str,
        payload: &[u8],
        format: RdfFormat,
        is_patch: bool,
        expected_epoch: Option<u64>,
    ) -> LoResult<Arc<CompiledEpochEntry>> {
        let opts = SchemaLoadOptions::default();
        self.publish_epoch_with_options(
            dataset,
            dataset_incarnation,
            dataset_name,
            payload,
            format,
            is_patch,
            expected_epoch,
            &opts,
        )
    }

    /// 带主权模式锁定与正典命名图配置选项的 Schema 纪元发布（Wave 2）
    #[allow(clippy::too_many_arguments)]
    pub fn publish_epoch_with_options<D: Dataset>(
        &self,
        dataset: &D,
        dataset_incarnation: usize,
        dataset_name: &str,
        payload: &[u8],
        format: RdfFormat,
        is_patch: bool,
        expected_epoch: Option<u64>,
        options: &SchemaLoadOptions,
    ) -> LoResult<Arc<CompiledEpochEntry>> {
        self.publish_epoch_with_floor(
            dataset,
            dataset_incarnation,
            dataset_name,
            payload,
            format,
            is_patch,
            expected_epoch,
            options,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn publish_epoch_with_floor<D: Dataset>(
        &self,
        dataset: &D,
        dataset_incarnation: usize,
        dataset_name: &str,
        payload: &[u8],
        format: RdfFormat,
        is_patch: bool,
        expected_epoch: Option<u64>,
        options: &SchemaLoadOptions,
        min_feed_gen_floor: u64,
    ) -> LoResult<Arc<CompiledEpochEntry>> {
        if options.require_precondition && is_patch && expected_epoch.is_none() {
            return Err(LoError::PreconditionRequired(
                "PATCH /lo/schema requires If-Match or expected_epoch precondition".into(),
            ));
        }
        if let Some(cg) = &options.canonical_graphs {
            validate_canonical_graphs(cg)?;
        }

        // 门外单快照采样当前版本与活跃纪元（并发规范 §5，严禁跨提交拼装）
        let v_before = dataset.committed_version();
        let pre_snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
        let current_epoch = read_control_state_from_graph(&pre_snap)?.map_or(0, |(ep, _)| ep);
        check_mode_immutable(
            read_authority_mode_explicit(&pre_snap)?,
            options.authority_mode,
        )?;
        if let Some(exp) = expected_epoch.filter(|&e| e != current_epoch) {
            return Err(LoError::EpochConflict {
                expected: exp,
                actual: current_epoch,
            });
        }

        // Gate 1: 解析外部规则包、拦截 0.12.0 (D2-B) 已移除词项并阻断越权修改 rmeta: 只读命名空间
        let incoming = parse_payload_quads(payload, format)?;
        reject_removed_rmeta_primitives(&incoming)?;
        reject_rmeta_subject_writes(&incoming)?;

        let mut candidate_quads = if is_patch && current_epoch > 0 {
            let mut merged = read_epoch_quads_from_graph(&pre_snap, current_epoch)?;
            merged.extend(incoming);
            merged
        } else {
            incoming
        };
        drop(pre_snap);
        // 归一化所有 schema 四元组为默认图视图并集合去重，保证热冷摘要 100% 一致
        for q in &mut candidate_quads {
            q.g = None;
        }
        dedup_quads_canonical(&mut candidate_quads);

        // Gate 2..4: 门外执行元 SHACL、MetaBindings、SRL 分层无环安检与本体索引编译
        let next_epoch = current_epoch + 1;
        let mut prepared = self.prepare_compiled_entry(next_epoch, candidate_quads)?;

        // Gate 5: 持单写者写门执行 CAS 复核 + 单事务提交不可变 :schema:epoch:{n+1} 与 :control
        let new_state_gen = {
            let mut tx = dataset
                .begin_write_wait(std::time::Duration::from_secs(5))
                .map_err(|e| {
                    let msg = e.to_string();
                    let low = msg.to_ascii_lowercase();
                    if low.contains("conflict") || low.contains("busy") {
                        LoError::WriteConflict(format!("schema publish write conflict: {msg}"))
                    } else {
                        LoError::Storage(format!("begin_write failed: {msg}"))
                    }
                })?;
            let live_snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(format!("read live snapshot failed: {e}")))?;
            let v_now = dataset.committed_version();
            let live_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
            if expected_epoch.is_some_and(|exp| exp != live_epoch) || live_epoch != current_epoch {
                return Err(LoError::EpochConflict {
                    expected: expected_epoch.unwrap_or(current_epoch),
                    actual: live_epoch,
                });
            }
            let _ = v_before;
            let (activated_gen, _) = Self::commit_prepared_epoch_in_tx(
                tx.as_mut(),
                &live_snap,
                current_epoch,
                &prepared,
                options,
                min_feed_gen_floor,
                v_now.unwrap_or(0) + 1,
            )?;
            drop(live_snap);
            tx.commit()
                .map_err(|e| LoError::Storage(format!("commit epoch failed: {e}")))?;
            activated_gen
        };
        prepared.snapshot.activated_at_state_gen = new_state_gen;
        let entry = Arc::new(prepared);
        self.record_committed_epoch_monotonic(dataset_incarnation, dataset_name, &entry);
        Ok(entry)
    }

    /// 在已有写事务内原子写入 `:schema:epoch:{N+1}`、`:control`、`:open_facts` 与 `:feed`。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_prepared_epoch_in_tx<G: Graph>(
        tx: &mut dyn WriteTx,
        live_snap: &G,
        current_epoch: u64,
        prepared: &CompiledEpochEntry,
        options: &SchemaLoadOptions,
        min_feed_gen_floor: u64,
        fallback_txid: u64,
    ) -> LoResult<(u64, Vec<u64>)> {
        let next_epoch = prepared.snapshot.epoch;
        let epoch_graph = NamedNode::new(schema_epoch_graph_iri(next_epoch));
        let control_graph = NamedNode::new(LO_CONTROL_GRAPH);
        if live_snap
            .quads_in_graph(&epoch_graph, None, None, None)
            .next()
            .is_some()
        {
            return Err(LoError::Storage(format!(
                "refusing to overwrite existing immutable epoch graph {}",
                epoch_graph.0
            )));
        }
        let live_mode = read_authority_mode_explicit(live_snap)?;
        check_mode_immutable(live_mode, options.authority_mode)?;
        let effective_mode = live_mode
            .or(options.authority_mode)
            .unwrap_or(AuthorityMode::Upstream);
        let activated_gen = tx.pending_txid().unwrap_or(fallback_txid);
        for q in &prepared.raw_quads[..] {
            tx_insert_quad(tx, &epoch_graph, &q.s, &q.p, q.o.clone())?;
        }
        for (p, o) in [
            (LO_SYS_ACTIVE_EPOCH, non_neg_int_lit(next_epoch)),
            (
                LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN,
                non_neg_int_lit(activated_gen),
            ),
        ] {
            tx_replace_control_prop(tx, live_snap, p, o)?;
        }
        write_authority_and_canonical_graphs(
            tx,
            live_snap,
            effective_mode,
            options.canonical_graphs.as_deref(),
        )?;
        let epoch_node = Term::NamedNode(epoch_graph);
        let mut ep_quads = vec![
            (RDF_TYPE, Term::NamedNode(NamedNode::new(RMETA_EPOCH))),
            (LO_SYS_EPOCH_REGISTERED, bool_true_lit()),
        ];
        if current_epoch > 0 {
            ep_quads.push((
                RMETA_SUPERSEDES,
                Term::NamedNode(NamedNode::new(schema_epoch_graph_iri(current_epoch))),
            ));
        }
        for (p, o) in ep_quads {
            tx_insert_quad(tx, &control_graph, &epoch_node, &NamedNode::new(p), o)?;
        }
        crate::open_op4::promote_open_facts_on_epoch_switch(
            tx,
            live_snap,
            next_epoch,
            &prepared.ontology_index,
        )?;
        let fgens = append_feed_events_in_tx_with_floor(
            tx,
            live_snap,
            activated_gen,
            None,
            rena_lo_spi::now_epoch_ms(),
            &[LoFeedEventPayload::EpochSwitched {
                new_epoch: next_epoch,
                previous_epoch: current_epoch,
                activated_at_state_gen: activated_gen,
            }],
            min_feed_gen_floor,
        )?;
        Ok((activated_gen, fgens))
    }

    pub fn record_committed_epoch_monotonic(
        &self,
        inc: usize,
        ds_name: &str,
        entry: &Arc<CompiledEpochEntry>,
    ) {
        self.update_cache_monotonic((inc, ds_name.to_string()), entry);
    }

    pub fn prepare_compiled_entry_checked(
        &self,
        epoch: u64,
        raw_quads: Vec<Quad>,
    ) -> LoResult<CompiledEpochEntry> {
        self.prepare_compiled_entry(epoch, raw_quads)
    }

    pub fn cached_entry(
        &self,
        dataset_incarnation: usize,
        dataset_name: &str,
    ) -> Option<Arc<CompiledEpochEntry>> {
        self.cache
            .read()
            .ok()?
            .get(&(dataset_incarnation, dataset_name.to_string()))
            .cloned()
    }

    fn update_cache_monotonic(&self, key: (usize, String), entry: &Arc<CompiledEpochEntry>) {
        if let Ok(mut guard) = self.cache.write() {
            let should_update = guard
                .get(&key)
                .is_none_or(|cur| entry.snapshot.epoch > cur.snapshot.epoch);
            if should_update {
                guard.insert(key, entry.clone());
            }
        }
    }

    /// 读取持久化控制面元信息（authority_mode, canonical_graphs, active_epoch）
    pub fn control_metadata<D: Dataset>(
        &self,
        dataset: &D,
    ) -> LoResult<(AuthorityMode, Vec<String>, u64)> {
        let snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
        Ok((
            read_authority_mode_explicit(&snap)?.unwrap_or(AuthorityMode::Upstream),
            read_canonical_graphs(&snap),
            read_control_state_from_graph(&snap)?.map_or(0, |(ep, _)| ep),
        ))
    }

    /// 清理已删除数据集的纪元内存缓存条目（防删库后残留）
    pub fn evict_dataset(&self, dataset_name: &str) {
        if let Ok(mut guard) = self.cache.write() {
            guard.retain(|(_, name), _| name != dataset_name);
        }
    }

    /// 冷重启恢复或读取当前活跃纪元（单快照原子读 + 单调缓存校验，绝不跨提交拼装或倒退）
    pub fn active_epoch<D: Dataset>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
    ) -> LoResult<Option<Arc<CompiledEpochEntry>>> {
        let key = (inc, ds_name.to_string());
        let snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
        let Some((epoch_num, activated_gen)) = read_control_state_from_graph(&snap)? else {
            return Ok(None);
        };
        if let Ok(guard) = self.cache.read() {
            if let Some(hit) = guard.get(&key) {
                if hit.snapshot.epoch == epoch_num {
                    return Ok(Some(hit.clone()));
                }
            }
        }
        let mut raw_quads = read_epoch_quads_from_graph(&snap, epoch_num)?;
        drop(snap);
        for q in &mut raw_quads {
            q.g = None;
        }
        dedup_quads_canonical(&mut raw_quads);
        let mut prepared = self.prepare_compiled_entry(epoch_num, raw_quads)?;
        prepared.snapshot.activated_at_state_gen = activated_gen;
        let entry = Arc::new(prepared);
        self.update_cache_monotonic(key, &entry);
        Ok(Some(entry))
    }

    pub fn export_epoch_trig<D: Dataset>(&self, dataset: &D, epoch: u64) -> LoResult<String> {
        self.export_epoch_with_format(dataset, epoch, RdfFormat::TriG)
    }

    pub fn export_epoch_with_format<D: Dataset>(
        &self,
        dataset: &D,
        epoch: u64,
        format: RdfFormat,
    ) -> LoResult<String> {
        serialize_epoch_quads(read_epoch_quads_from_dataset(dataset, epoch)?, format)
    }

    pub fn compile_ephemeral_epoch(
        &self,
        base_entry: Option<&CompiledEpochEntry>,
        patch_quads: &[Quad],
    ) -> LoResult<CompiledEpochEntry> {
        reject_removed_rmeta_primitives(patch_quads)?;
        reject_rmeta_subject_writes(patch_quads)?;
        let mut combined = base_entry
            .map(|e| e.raw_quads.as_ref().clone())
            .unwrap_or_default();
        combined.extend(patch_quads.iter().cloned());
        for q in &mut combined {
            q.g = None;
        }
        dedup_quads_canonical(&mut combined);
        let next_epoch = base_entry.map_or(1, |e| e.snapshot.epoch.saturating_add(1));
        self.prepare_compiled_entry(next_epoch, combined)
    }

    fn prepare_compiled_entry(
        &self,
        epoch: u64,
        raw_quads: Vec<Quad>,
    ) -> LoResult<CompiledEpochEntry> {
        reject_removed_rmeta_primitives(&raw_quads)?;
        let (rmeta_quads, shapes) = (cached_rmeta_quads()?, cached_rmeta_shapes()?);
        let validator = CoreValidator::with_sparql_evaluator(self.bridge.clone());
        let report = run_meta_shacl(&validator, shapes, &raw_quads, rmeta_quads)?;
        if !report.conforms {
            let violations: Vec<String> = report
                .results
                .iter()
                .map(|r| {
                    format!(
                        "{:?}: {}",
                        r.focus_node,
                        r.messages
                            .first()
                            .map_or("violation", |m| m.lexical.as_str())
                    )
                })
                .collect();
            return Err(LoError::SchemaShaclViolation {
                message: format!(
                    "schema failed rmeta-shapes.ttl ({} violations)",
                    violations.len()
                ),
                violations,
            });
        }
        let mut combined = Vec::with_capacity(rmeta_quads.len() + raw_quads.len());
        combined.extend_from_slice(rmeta_quads);
        combined.extend_from_slice(&raw_quads);
        let bindings = compile_meta_bindings_checked(&combined).map_err(|msg| {
            LoError::SchemaShaclViolation {
                message: format!("meta bindings validation failed: {msg}"),
                violations: vec![msg],
            }
        })?;
        let (ruleset, strata, warnings, rule_iris) = compile_srl_rules_from_quads(&raw_quads)?;
        let (ontology_index, user_shapes) = compile_index_and_shapes(&raw_quads);
        let schema_digest = compute_quads_digest(&raw_quads);
        Ok(CompiledEpochEntry {
            snapshot: SchemaEpochSnapshot {
                epoch,
                activated_at_state_gen: 0,
                schema_digest,
                bindings: Arc::new(bindings),
                warnings,
            },
            raw_quads: Arc::new(raw_quads),
            ruleset: ruleset.map(Arc::new),
            strata: Arc::new(strata),
            rule_iris: Arc::new(rule_iris),
            ontology_index,
            user_shapes,
        })
    }
}

fn reject_removed_rmeta_primitives(quads: &[Quad]) -> LoResult<()> {
    let Some((iri, local)) = detect_removed_rmeta_primitive(quads) else {
        return Ok(());
    };
    let hint = removed_rmeta_replacement_hint(local);
    Err(LoError::Structured {
        status: 422,
        code: "removed_rmeta_primitive".into(),
        message: format!("rmeta:{local} was removed in 0.12.0 (D2-B); {hint}"),
        details: serde_json::json!({
            "pointer": "/payload",
            "removed_term": iri,
            "local_name": local,
            "replacement_hint": hint,
        }),
    })
}
