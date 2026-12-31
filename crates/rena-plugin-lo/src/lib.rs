//! `rena-plugin-lo` — Living Ontology v2 (`lo/v1`) 官方 `rena-plugin/1` GVR 扩展插件。
//!
//! 严格定位于 `L6` 协议薄适配层：
//! - 零 `tokio` / 零网络出站 / 零 `rena-sparql` 依赖；
//! - 启动即通过 `SchemaEpochService::boot_self_check()`（Fail-Closed 门禁）；
//! - 将 `/v1/api/lo/v1[/datasets/{dataset}]/*`（与 `/v1/datasets/{dataset}/lo/*`）分派至纯内核算子；
//! - 通过解耦的 `lo_mcp_tools()` 向 `/mcp` 暴露 14 个结构化原语；
//! - 向 `DatasetRegistry::register_cleanup_hook` 注册删库即焚清理钩子，零悬垂 Pin 句柄。

pub mod branch_store;
pub mod handlers;
pub mod handlers_evolve;
pub mod handlers_explorer;
pub mod handlers_ledger;
pub mod handlers_proposals;
pub mod handlers_refs;
pub mod handlers_schema;
pub mod handlers_windtunnel;
pub mod mcp_tools;
pub mod refs_commit;
pub mod refs_ops;
pub mod runtime;
pub mod spec;

use handlers::dispatch_lo_request;
use mcp_tools::lo_mcp_tools;
use refs_ops::sweep_expired_for_dataset;
use rena_lo_engine::{
    DefaultOpenCollapseOp, LoAwakenService, RowSecurityEngine, SchemaEpochService,
};
use rena_lo_evolve::{LoEvolveService, SolverRegistry};
use rena_plugin_spi::{
    ApiExtensionPlugin, McpToolBinding, PluginError, PluginHealth, PluginKind, PluginManifest,
    PluginRequest, PluginResponse, PluginResult, RenaPlugin, ResourceSpec, PLUGIN_CONTRACT_V1,
};
use rena_storage::{Dataset, DatasetRegistry, MemoryDataset};
use runtime::LoRuntimeManager;
use serde_json::json;
use spec::lo_resources;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// `LivingOntologyPlugin` 官方稳定插件标识
pub const LO_PLUGIN_ID: &str = "rena.lo.v1";

/// 将 ON-HDS L5b 能力插件注册到统一网关 `PluginRegistry`（与遗留 `rena.causal.branches` 解耦，
/// 同时保持 L7 二进制根 `rena` 不直接依赖 `rena-world-*`）。
pub fn register_onhds_capability_plugins(
    registry: &mut rena_plugin_spi::PluginRegistry,
) -> Result<(), String> {
    rena_world_api::WorldEngine::open_rdf_memory()
        .register_capability_plugins(registry)
        .map_err(|e| format!("failed to register ON-HDS capability plugins: {e}"))
}

/// 暴露 `/v1/api/lo/v1[/datasets/{dataset}]/*` 与 14 个 `/mcp` 原语的 GVR 扩展插件
pub struct LivingOntologyPlugin<D: Dataset + Send + Sync + 'static>
where
    D::G: Send + Sync,
{
    registry: Arc<DatasetRegistry<D>>,
    awaken_service: Arc<LoAwakenService>,
    rls_engine: Arc<RowSecurityEngine>,
    evolve_service: Arc<LoEvolveService>,
    runtime_manager: Arc<LoRuntimeManager>,
}

impl<D: Dataset + Send + Sync + 'static> LivingOntologyPlugin<D>
where
    D::G: Send + Sync,
{
    /// 绑定平台共享 `DatasetRegistry<D>` 并立即执行 Fail-Closed 启动自检（Lock 3）
    pub fn try_from_registry(registry: Arc<DatasetRegistry<D>>) -> PluginResult<Self> {
        let epoch_service = Arc::new(SchemaEpochService::new());
        epoch_service.boot_self_check().map_err(|e| {
            PluginError::Internal(format!("Living Ontology boot self-check failed: {e}"))
        })?;
        let hook = Arc::new(DefaultOpenCollapseOp::new(Arc::clone(&epoch_service)));
        let awaken_service = Arc::new(
            LoAwakenService::new(Arc::clone(&epoch_service)).with_open_collapse_hook(hook),
        );
        let rls_engine = Arc::new(RowSecurityEngine::new());
        let solver_registry = Arc::new(
            SolverRegistry::with_builtin_deterministic_solvers().map_err(|e| {
                PluginError::Internal(format!("SolverRegistry boot self-check failed: {e}"))
            })?,
        );
        let runtime_manager = Arc::new(LoRuntimeManager::new());
        let evolve_service = Arc::new(LoEvolveService::new(
            epoch_service,
            Arc::clone(&awaken_service),
            Arc::clone(&rls_engine),
            solver_registry,
            Arc::clone(&runtime_manager),
        ));
        let evict_hook = Arc::clone(&awaken_service);
        let rls_hook = Arc::clone(&rls_engine);
        let rt_hook = Arc::clone(&runtime_manager);
        let evolve_hook = Arc::clone(&evolve_service);
        registry.register_cleanup_hook(Arc::new(move |ds_name| {
            evict_hook.evict_dataset(ds_name);
            rls_hook.evict_dataset(ds_name);
            rt_hook.evict_dataset(ds_name);
            evolve_hook.evict_dataset(ds_name);
        }));
        Ok(Self {
            registry,
            awaken_service,
            rls_engine,
            evolve_service,
            runtime_manager,
        })
    }

    pub fn evolve_service(&self) -> &Arc<LoEvolveService> {
        &self.evolve_service
    }

    pub fn awaken_service(&self) -> &Arc<LoAwakenService> {
        &self.awaken_service
    }

    /// 暴露 L1 依赖倒置行级安全端口（供 L7 `apiserver_wiring` 零越层注入 `rena-fuseki`）。
    pub fn row_security_port(&self) -> Arc<dyn rena_storage::rls::RowSecurityFilterPort> {
        Arc::clone(&self.rls_engine) as Arc<dyn rena_storage::rls::RowSecurityFilterPort>
    }

    /// 供 L7 宿主后台调度器调用的纯同步到期 TTL 清扫器（空闲库仅原子读，0 IO）
    pub fn sweep_expired_due(&self, now_ms: u64) -> usize {
        let due = self.runtime_manager.due_runtimes(now_ms);
        let mut total = 0usize;
        for (ds_name, rt) in due {
            if let Some(ds) = self.registry.get(&ds_name) {
                if let Ok(n) = sweep_expired_for_dataset(ds.as_ref(), &rt, now_ms) {
                    total = total.saturating_add(n);
                }
            }
        }
        total
    }
}

impl LivingOntologyPlugin<MemoryDataset> {
    /// 构建带 `"default"` 内存数据集的测试/嵌入式 `LivingOntologyPlugin`
    pub fn open_memory() -> PluginResult<Self> {
        let ds = Arc::new(MemoryDataset::new(1));
        let mut datasets = std::collections::HashMap::new();
        datasets.insert("default".to_string(), ds);
        let registry = Arc::new(DatasetRegistry::new(datasets, "default", None));
        Self::try_from_registry(registry)
    }
}

impl<D: Dataset + Send + Sync + 'static> RenaPlugin for LivingOntologyPlugin<D>
where
    D::G: Send + Sync,
{
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: LO_PLUGIN_ID.into(),
            group: "lo".into(),
            version: "v1".into(),
            kind: PluginKind::Extension,
            summary: "Living Ontology v2 (RDF 1.2 epochs, unified Ref, OP6 ripple wind-tunnel, monotonic feed, Mode U reconcile)".into(),
            capabilities: vec![
                "lo-schema-epoch".into(),
                "lo-epistemic-truth4".into(),
                "lo-srl-proofpath".into(),
                "lo-dual-focus-ppr".into(),
                "lo-unified-refs".into(),
                "lo-windtunnel-ripple".into(),
                "lo-monotonic-feed".into(),
                "lo-mode-u-reconcile".into(),
                "lo-open-collapse".into(),
                "lo-reclassify-assertions".into(),
                "lo-online-verify".into(),
                "lo-unified-evolve".into(),
                "lo-solver-discovery".into(),
                "lo-persistent-ledger".into(),
                "lo-epoch-proposals".into(),
            ],
            dependencies: Vec::new(),
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
            .with_detail("datasets_visible", json!(self.registry.list().len()))
            .with_detail("rmeta_boot_self_check", json!("passed"))
    }
}

impl<D: Dataset + Send + Sync + 'static> ApiExtensionPlugin for LivingOntologyPlugin<D>
where
    D::G: Send + Sync,
{
    fn resources(&self) -> Vec<ResourceSpec> {
        lo_resources()
    }

    fn mcp_tools(&self) -> Vec<McpToolBinding> {
        lo_mcp_tools()
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        self.handle_with_cancel(req, Arc::new(AtomicBool::new(false)))
    }

    fn handle_with_cancel(
        &self,
        req: PluginRequest,
        cancel: Arc<AtomicBool>,
    ) -> PluginResult<PluginResponse> {
        dispatch_lo_request(
            &self.registry,
            &self.awaken_service,
            &self.rls_engine,
            &self.evolve_service,
            &self.runtime_manager,
            req,
            Some(cancel.as_ref()),
        )
    }
}
