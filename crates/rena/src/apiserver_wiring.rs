use axum::http::HeaderMap;
use axum::Router;
use rena_apiserver::{ApiAuthenticator, ApiAuthorizer, ApiCallerIdentity, ApiServerState};
#[cfg(feature = "legacy-causal")]
use rena_plugin_causal::CausalBranchesPlugin;
use rena_plugin_lo::{register_onhds_capability_plugins, LivingOntologyPlugin, LO_PLUGIN_ID};
use rena_plugin_spi::{
    ApiOp, BackupDatasetRequest, CallerPrincipalKind, CreateDatasetRequest, DatasetAdminPort,
    DatasetGcReport, DatasetGcRequest, DatasetOpReceipt, DatasetQuotaPatch, DatasetQuotaView,
    DatasetRecord, McpProfile, PluginError, PluginHealth, PluginKind, PluginManifest,
    PluginRegistry, PluginResult, RenaPlugin, PLUGIN_CONTRACT_V1,
};
use rena_storage::{Dataset, DatasetInfo, DatasetRegistry, DatasetRegistryError};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

const FUSEKI_COMPAT_ID: &str = "rena.compat.fuseki";
#[cfg(feature = "legacy-causal")]
const CAUSAL_BRANCHES_ID: &str = "rena.causal.branches";

/// Configuration for `rena-apiserver` unified HTTP/MCP gateway and hosted plugins.
#[derive(Clone)]
pub struct ApiServerWiringOptions {
    pub compat_fuseki: bool,
    pub disable_plugins: Vec<String>,
    pub acl_raw_text: Option<String>,
    pub mcp_allowed_hosts: Vec<String>,
    #[cfg_attr(not(feature = "legacy-causal"), allow(dead_code))]
    pub max_branches_per_dataset: usize,
    #[cfg_attr(not(feature = "legacy-causal"), allow(dead_code))]
    pub max_active_proposals_per_branch: usize,
    #[cfg_attr(not(feature = "legacy-causal"), allow(dead_code))]
    pub max_causal_payload_bytes: usize,
    pub gc_interval_secs: u64,
}

/// Built `rena-apiserver` router plus resolved compatibility flag.
pub struct BuiltApiServer {
    pub router: Router,
    pub compat_fuseki_mounted: bool,
    pub plugin_count: usize,
    pub api_group_count: usize,
    pub mcp_tool_count: usize,
    pub dataset_admin: Arc<dyn DatasetAdminPort>,
    pub lo_gc_sweeper: Option<Arc<dyn Fn(u64) -> usize + Send + Sync>>,
    pub lo_rls_port: Option<Arc<dyn rena_storage::rls::RowSecurityFilterPort>>,
}

/// Manifest descriptor registering legacy Fuseki compatibility mode in `/v1/plugins`.
pub struct FusekiCompatPlugin;

impl RenaPlugin for FusekiCompatPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: FUSEKI_COMPAT_ID.into(),
            group: "compat-fuseki".into(),
            version: "v1".into(),
            kind: PluginKind::Compat,
            summary: "Apache Jena Fuseki / W3C SPARQL 1.1 & 1.2 Protocol / GSP 1.2 / Service Description / SHACL 1.2 / SPARQL 1.2 RL / legacy dataset MCP compatibility mount".into(),
            capabilities: vec![
                "fuseki-http".into(),
                "sparql-1.1-protocol".into(),
                "gsp".into(),
                "legacy-dataset-mcp".into(),
                "sparql-1.2-protocol".into(),
                "gsp-1.2".into(),
                "sparql-1.2-service-description".into(),
                "shacl-1.2".into(),
                "sparql-1.2-rl".into(),
            ],
            dependencies: Vec::new(),
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

struct CliAuthenticator {
    policy: Arc<dyn rena_fuseki::auth::AuthPolicy>,
}

impl ApiAuthenticator for CliAuthenticator {
    fn authenticate(&self, headers: &HeaderMap) -> Result<ApiCallerIdentity, String> {
        let vu = self.policy.authenticate(headers)?;
        let (kind, profile) = self.policy.caller_profile(&vu.tenant, &vu.user);
        let principal_kind = match kind {
            rena_fuseki::auth::AuthPrincipalKind::AutonomousAgent => {
                CallerPrincipalKind::AutonomousAgent
            }
            rena_fuseki::auth::AuthPrincipalKind::HumanAuthor => CallerPrincipalKind::HumanAuthor,
            rena_fuseki::auth::AuthPrincipalKind::TrustedPlatformProxy => {
                CallerPrincipalKind::TrustedPlatformProxy
            }
            rena_fuseki::auth::AuthPrincipalKind::SystemAdmin => CallerPrincipalKind::SystemAdmin,
        };
        let max_mcp_profile = match profile {
            rena_fuseki::auth::AuthMcpProfile::Agent => McpProfile::Agent,
            rena_fuseki::auth::AuthMcpProfile::Author => McpProfile::Author,
            rena_fuseki::auth::AuthMcpProfile::Admin => McpProfile::Admin,
        };
        let (allow_markings, deny_markings) = self.policy.caller_markings(&vu.tenant, &vu.user);
        Ok(ApiCallerIdentity {
            tenant: vu.tenant,
            user: vu.user,
            principal_kind,
            max_mcp_profile,
            allow_markings,
            deny_markings,
        })
    }
}

#[derive(Debug, Clone)]
struct AclPrincipalMatcher {
    tenant: Option<String>,
    user: Option<String>,
}

struct CliAuthorizer {
    policy: Arc<dyn rena_fuseki::auth::AclPolicy>,
    discovery_matchers: Vec<AclPrincipalMatcher>,
}

impl CliAuthorizer {
    fn new(policy: Arc<dyn rena_fuseki::auth::AclPolicy>, acl_raw_text: Option<&str>) -> Self {
        let discovery_matchers = acl_raw_text
            .map(parse_discovery_matchers)
            .unwrap_or_default();
        Self {
            policy,
            discovery_matchers,
        }
    }
}

impl ApiAuthorizer for CliAuthorizer {
    fn authorize(&self, tenant: &str, user: &str, scope: &str, op: ApiOp) -> bool {
        let fuseki_op = match op {
            ApiOp::Read => rena_fuseki::auth::Op::Read,
            ApiOp::Write => rena_fuseki::auth::Op::Write,
            ApiOp::Admin => rena_fuseki::auth::Op::Admin,
        };
        self.policy.authorize(tenant, user, scope, fuseki_op)
    }

    fn authorize_discovery(&self, tenant: &str, user: &str) -> bool {
        if self.discovery_matchers.is_empty() {
            return self
                .policy
                .authorize(tenant, user, "*", rena_fuseki::auth::Op::Read)
                || self
                    .policy
                    .authorize(tenant, user, "default", rena_fuseki::auth::Op::Read);
        }
        self.discovery_matchers.iter().any(|m| {
            m.tenant.as_deref().is_none_or(|t| t == tenant)
                && m.user.as_deref().is_none_or(|u| u == user)
        })
    }
}

fn parse_discovery_matchers(text: &str) -> Vec<AclPrincipalMatcher> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((user_part, _rest)) = line.split_once('=') else {
            continue;
        };
        let user_part = user_part.trim();
        let (tenant_raw, user_raw) = match user_part.split_once(':') {
            Some((t, u)) => (t.trim(), u.trim()),
            None => (rena_fuseki::auth::DEFAULT_TENANT, user_part),
        };
        out.push(AclPrincipalMatcher {
            tenant: (tenant_raw != "*").then(|| tenant_raw.to_string()),
            user: (user_raw != "*").then(|| user_raw.to_string()),
        });
    }
    out
}

struct RegistryDatasetAdmin<D: Dataset + Send + Sync + 'static>
where
    D::G: Send + Sync,
{
    registry: Arc<DatasetRegistry<D>>,
    #[cfg(feature = "legacy-causal")]
    causal_plugin: Option<Arc<CausalBranchesPlugin<D>>>,
}

impl<D: Dataset + Send + Sync + 'static> RegistryDatasetAdmin<D>
where
    D::G: Send + Sync,
{
    fn map_record(info: DatasetInfo) -> DatasetRecord {
        DatasetRecord {
            name: info.name,
            db_type: info.db_type,
            union_default_graph: info.union_default_graph,
            active_branches: info.active_branches,
            created_at: info.created_at_ms,
        }
    }

    fn map_err(err: DatasetRegistryError) -> PluginError {
        match err {
            DatasetRegistryError::InvalidName(m)
            | DatasetRegistryError::InvalidEngine(m)
            | DatasetRegistryError::InvalidArgument(m) => PluginError::BadRequest(m),
            DatasetRegistryError::NotFound(m) => PluginError::NotFound(m),
            DatasetRegistryError::AlreadyExists(m)
            | DatasetRegistryError::Retiring(m)
            | DatasetRegistryError::Conflict(m)
            | DatasetRegistryError::NotLeader(m) => PluginError::Conflict(m),
            DatasetRegistryError::QuotaExceeded { .. } => {
                PluginError::TooManyRequests(err.to_string())
            }
            DatasetRegistryError::NoFactory(m)
            | DatasetRegistryError::BackupNotConfigured(m)
            | DatasetRegistryError::Unsupported(m) => PluginError::ServiceUnavailable(m),
            DatasetRegistryError::Internal(m) => PluginError::Internal(m),
        }
    }
}

impl<D: Dataset + Send + Sync + 'static> DatasetAdminPort for RegistryDatasetAdmin<D>
where
    D::G: Send + Sync,
{
    fn default_dataset(&self) -> &str {
        self.registry.default_dataset()
    }

    fn exists(&self, dataset: &str) -> bool {
        self.registry.exists(dataset)
    }

    fn list(&self) -> PluginResult<Vec<DatasetRecord>> {
        Ok(self
            .registry
            .list()
            .into_iter()
            .map(Self::map_record)
            .collect())
    }

    fn get(&self, dataset: &str) -> PluginResult<DatasetRecord> {
        self.registry
            .get_info(dataset)
            .map(Self::map_record)
            .map_err(Self::map_err)
    }

    fn create(&self, req: CreateDatasetRequest) -> PluginResult<DatasetRecord> {
        self.registry
            .create(&req.name, req.db_type.as_deref(), req.union_default_graph)
            .map(Self::map_record)
            .map_err(Self::map_err)
    }

    fn delete(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        self.registry.delete(dataset).map_err(Self::map_err)?;
        Ok(DatasetOpReceipt {
            dataset: dataset.to_string(),
            operation: "delete".into(),
            status: "deleted".into(),
            details: Value::Null,
        })
    }

    fn compact(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        let out = self.registry.compact(dataset).map_err(Self::map_err)?;
        Ok(DatasetOpReceipt {
            dataset: out.dataset,
            operation: "compact".into(),
            status: "compacted".into(),
            details: Value::Null,
        })
    }

    fn backup(&self, dataset: &str, req: BackupDatasetRequest) -> PluginResult<DatasetOpReceipt> {
        let out = self
            .registry
            .backup(dataset, req.filename.as_deref())
            .map_err(Self::map_err)?;
        Ok(DatasetOpReceipt {
            dataset: out.dataset,
            operation: "backup".into(),
            status: "backed_up".into(),
            details: json!({
                "file": out.file,
                "max_txid": out.max_txid,
            }),
        })
    }

    fn get_quota(&self, _dataset: &str) -> PluginResult<DatasetQuotaView> {
        #[cfg(feature = "legacy-causal")]
        {
            let Some(ref causal) = self.causal_plugin else {
                return Err(PluginError::ServiceUnavailable(
                    "causal branches plugin is disabled".into(),
                ));
            };
            causal.quota_view(_dataset)
        }
        #[cfg(not(feature = "legacy-causal"))]
        {
            Err(PluginError::ServiceUnavailable(
                "causal branches plugin is disabled (feature 'legacy-causal' is not enabled)"
                    .into(),
            ))
        }
    }

    fn set_quota(
        &self,
        _dataset: &str,
        _patch: DatasetQuotaPatch,
    ) -> PluginResult<DatasetQuotaView> {
        #[cfg(feature = "legacy-causal")]
        {
            let Some(ref causal) = self.causal_plugin else {
                return Err(PluginError::ServiceUnavailable(
                    "causal branches plugin is disabled".into(),
                ));
            };
            causal.update_quota(_dataset, _patch)
        }
        #[cfg(not(feature = "legacy-causal"))]
        {
            Err(PluginError::ServiceUnavailable(
                "causal branches plugin is disabled (feature 'legacy-causal' is not enabled)"
                    .into(),
            ))
        }
    }

    fn run_gc(&self, _dataset: &str, _req: DatasetGcRequest) -> PluginResult<DatasetGcReport> {
        #[cfg(feature = "legacy-causal")]
        {
            let Some(ref causal) = self.causal_plugin else {
                return Err(PluginError::ServiceUnavailable(
                    "causal branches plugin is disabled".into(),
                ));
            };
            causal.run_gc(_dataset, _req)
        }
        #[cfg(not(feature = "legacy-causal"))]
        {
            Err(PluginError::ServiceUnavailable(
                "causal branches plugin is disabled (feature 'legacy-causal' is not enabled)"
                    .into(),
            ))
        }
    }
}

/// Builds the unified `rena-apiserver` router with registered capability, causal, and compat plugins.
pub fn build_apiserver_router<D>(
    options: &ApiServerWiringOptions,
    dataset_registry: Arc<DatasetRegistry<D>>,
    auth: Option<Arc<dyn rena_fuseki::auth::AuthPolicy>>,
    acl: Option<Arc<dyn rena_fuseki::auth::AclPolicy>>,
    oag_state: Option<rena_fuseki::state::AppState<D>>,
) -> Result<BuiltApiServer, Box<dyn Error>>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let disabled: HashSet<&str> = options.disable_plugins.iter().map(String::as_str).collect();
    let mut registry = PluginRegistry::new();

    // Decoupled from legacy `rena.causal.branches` (#234): always register ON-HDS L5b
    // capability plugins once via `rena-plugin-lo` so disabling or compiling out
    // `legacy-causal` never drops core capability plugins from `/v1/plugins`, while
    // keeping L7 binary root `rena` free of direct `rena-world-*` dependencies (#236).
    register_onhds_capability_plugins(&mut registry)?;

    #[cfg(feature = "legacy-causal")]
    let mut causal_plugin: Option<Arc<CausalBranchesPlugin<D>>> = None;
    #[cfg(feature = "legacy-causal")]
    if !disabled.contains(CAUSAL_BRANCHES_ID) {
        let causal = Arc::new(
            CausalBranchesPlugin::from_registry_with_limits(
                Arc::clone(&dataset_registry),
                options.max_branches_per_dataset,
                options.max_active_proposals_per_branch,
                options.max_causal_payload_bytes,
            )
            .map_err(|e| format!("invalid causal branch quota configuration: {e}"))?,
        );
        registry
            .register_extension(Arc::clone(&causal) as Arc<dyn rena_plugin_spi::ApiExtensionPlugin>)
            .map_err(|e| format!("failed to register causal extension plugin: {e}"))?;
        causal_plugin = Some(causal);
    }

    let mut lo_gc_sweeper: Option<Arc<dyn Fn(u64) -> usize + Send + Sync>> = None;
    let mut lo_rls_port: Option<Arc<dyn rena_storage::rls::RowSecurityFilterPort>> = None;
    if !disabled.contains(LO_PLUGIN_ID) {
        let lo_plugin = Arc::new(
            LivingOntologyPlugin::try_from_registry(Arc::clone(&dataset_registry))
                .map_err(|e| format!("failed to initialize Living Ontology plugin: {e}"))?,
        );
        lo_rls_port = Some(lo_plugin.row_security_port());
        registry
            .register_extension(
                Arc::clone(&lo_plugin) as Arc<dyn rena_plugin_spi::ApiExtensionPlugin>
            )
            .map_err(|e| format!("failed to register Living Ontology extension plugin: {e}"))?;
        let lo_for_gc = Arc::clone(&lo_plugin);
        lo_gc_sweeper = Some(Arc::new(move |now_ms| lo_for_gc.sweep_expired_due(now_ms)));
    }

    if !disabled.contains(crate::oag_mcp_plugin::OAG_TOOLS_PLUGIN_ID) {
        if let Some(oag_st) = oag_state {
            if oag_st.oag_tools.is_some() {
                let oag_plugin = crate::oag_mcp_plugin::OagToolsPlugin::try_new(oag_st)
                    .map_err(|e| format!("failed to initialize OAG MCP plugin: {e}"))?;
                registry
                    .register_extension(Arc::new(oag_plugin))
                    .map_err(|e| format!("failed to register OAG MCP extension plugin: {e}"))?;
            }
        }
    }

    let compat_fuseki_mounted = options.compat_fuseki && !disabled.contains(FUSEKI_COMPAT_ID);
    if compat_fuseki_mounted {
        registry
            .register_plugin(Arc::new(FusekiCompatPlugin))
            .map_err(|e| format!("failed to register Fuseki compat plugin: {e}"))?;
    }

    let plugin_count = registry.list_plugins().len();
    let api_group_count = registry.list_api_groups().len();
    let mcp_tool_count = registry.list_mcp_tools().len();

    let dataset_admin: Arc<dyn DatasetAdminPort> = Arc::new(RegistryDatasetAdmin {
        registry: dataset_registry,
        #[cfg(feature = "legacy-causal")]
        causal_plugin,
    });
    let mut state = ApiServerState::try_new(registry)
        .map_err(|e| format!("apiserver plugin dependency check failed: {e}"))?
        .with_dataset_admin(Some(Arc::clone(&dataset_admin)))
        .with_mcp_allowed_hosts(options.mcp_allowed_hosts.clone());

    if let Some(auth_policy) = auth {
        state = state.with_authenticator(Some(Arc::new(CliAuthenticator {
            policy: auth_policy,
        })));
    }
    if let Some(acl_policy) = acl {
        state = state.with_authorizer(Some(Arc::new(CliAuthorizer::new(
            acl_policy,
            options.acl_raw_text.as_deref(),
        ))));
    }

    Ok(BuiltApiServer {
        router: rena_apiserver::router(state),
        compat_fuseki_mounted,
        plugin_count,
        api_group_count,
        mcp_tool_count,
        dataset_admin,
        lo_gc_sweeper,
        lo_rls_port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_storage::MemoryDataset;
    use std::collections::HashMap;

    const EXPECTED_CAPABILITY_PLUGINS: &[&str] = &[
        "rena.store.rdf",
        "rena.dynamics.ode",
        "rena.epistemic.truth4",
        "rena.epistemic.grounder",
        "rena.planner.beam",
        "rena.policy.utility-lookahead",
        "rena.policy.rule-baseline",
        "rena.policy.pointwise-calibrated",
        "rena.compiler.progressive",
    ];

    #[tokio::test]
    async fn capability_plugins_stay_registered_without_causal_branches() {
        let mut datasets = HashMap::new();
        datasets.insert("default".to_string(), Arc::new(MemoryDataset::new(1)));
        let registry = Arc::new(DatasetRegistry::new(datasets, "default", None));
        let options = ApiServerWiringOptions {
            compat_fuseki: false,
            disable_plugins: vec!["rena.causal.branches".to_string()],
            acl_raw_text: None,
            mcp_allowed_hosts: Vec::new(),
            max_branches_per_dataset: 64,
            max_active_proposals_per_branch: 256,
            max_causal_payload_bytes: 2 * 1024 * 1024,
            gc_interval_secs: 0,
        };
        let built = build_apiserver_router(&options, registry, None, None, None)
            .expect("build_apiserver_router succeeds without causal plugin");
        assert!(matches!(
            built.dataset_admin.get_quota("default"),
            Err(PluginError::ServiceUnavailable(_))
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, built.router).await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let plugins: Value = client
            .get(format!("http://{addr}/v1/plugins"))
            .send()
            .await
            .expect("GET /v1/plugins")
            .json()
            .await
            .expect("plugins json");
        server.abort();

        let ids: Vec<&str> = plugins["plugins"]
            .as_array()
            .expect("plugins array")
            .iter()
            .filter_map(|p| p["manifest"]["id"].as_str())
            .collect();
        for cap_id in EXPECTED_CAPABILITY_PLUGINS {
            assert!(
                ids.contains(cap_id),
                "capability plugin '{cap_id}' missing from /v1/plugins: {ids:?}"
            );
        }
        assert!(ids.contains(&LO_PLUGIN_ID), "rena.lo.v1 missing: {ids:?}");
        assert!(
            !ids.contains(&"rena.causal.branches"),
            "rena.causal.branches should not be registered: {ids:?}"
        );
    }
}
