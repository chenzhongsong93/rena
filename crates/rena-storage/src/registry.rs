//! Platform-wide shared `DatasetRegistry<D>` (DEC-021, pure `std::sync` for `wasm32` compatibility).

use crate::dataset::{epoch_millis, Dataset};
pub use crate::registry_types::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock, Weak};

/// Shared pure-`std::sync` dataset registry unifying `rena-apiserver`, `rena-fuseki`, and `rena-plugin-causal`.
pub struct DatasetRegistry<D: Dataset> {
    datasets: Arc<RwLock<HashMap<String, Arc<D>>>>,
    db_types: RwLock<HashMap<String, String>>,
    union_default_graphs: Arc<RwLock<HashSet<String>>>,
    retired_datasets: Arc<Mutex<HashMap<String, Weak<D>>>>,
    created_at_ms: RwLock<HashMap<String, u64>>,
    admin_lock: Arc<Mutex<()>>,
    default_dataset: String,
    default_db_type: RwLock<Option<String>>,
    dynamic_union_default: RwLock<bool>,
    max_datasets: RwLock<Option<usize>>,
    backup_dir: RwLock<Option<PathBuf>>,
    dataset_factory: RwLock<Option<RegistryDatasetFactory<D>>>,
    cleanup_hooks: RwLock<Vec<DatasetCleanupHook>>,
    delete_guard_hooks: RwLock<Vec<DatasetDeleteGuardHook>>,
    compact_hook: RwLock<Option<DatasetCompactHook<D>>>,
    backup_hook: RwLock<Option<DatasetBackupHook<D>>>,
}

impl<D: Dataset> DatasetRegistry<D> {
    pub fn new(
        datasets: HashMap<String, Arc<D>>,
        default_dataset: impl Into<String>,
        default_db_type: Option<String>,
    ) -> Self {
        Self::with_options(datasets, HashSet::new(), default_dataset, default_db_type)
    }

    pub fn with_options(
        datasets: HashMap<String, Arc<D>>,
        union_default_graphs: HashSet<String>,
        default_dataset: impl Into<String>,
        default_db_type: Option<String>,
    ) -> Self {
        let now = epoch_millis();
        let engine_label = default_db_type
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let mut db_types = HashMap::with_capacity(datasets.len());
        let mut created = HashMap::with_capacity(datasets.len());
        for name in datasets.keys() {
            db_types.insert(name.clone(), engine_label.clone());
            created.insert(name.clone(), now);
        }
        Self {
            datasets: Arc::new(RwLock::new(datasets)),
            db_types: RwLock::new(db_types),
            union_default_graphs: Arc::new(RwLock::new(union_default_graphs)),
            retired_datasets: Arc::new(Mutex::new(HashMap::new())),
            created_at_ms: RwLock::new(created),
            admin_lock: Arc::new(Mutex::new(())),
            default_dataset: default_dataset.into(),
            default_db_type: RwLock::new(default_db_type),
            dynamic_union_default: RwLock::new(false),
            max_datasets: RwLock::new(None),
            backup_dir: RwLock::new(None),
            dataset_factory: RwLock::new(None),
            cleanup_hooks: RwLock::new(Vec::new()),
            delete_guard_hooks: RwLock::new(Vec::new()),
            compact_hook: RwLock::new(None),
            backup_hook: RwLock::new(None),
        }
    }

    pub fn datasets_arc(&self) -> Arc<RwLock<HashMap<String, Arc<D>>>> {
        Arc::clone(&self.datasets)
    }
    pub fn union_default_graphs_arc(&self) -> Arc<RwLock<HashSet<String>>> {
        Arc::clone(&self.union_default_graphs)
    }
    pub fn retired_datasets_arc(&self) -> Arc<Mutex<HashMap<String, Weak<D>>>> {
        Arc::clone(&self.retired_datasets)
    }
    pub fn default_dataset(&self) -> &str {
        &self.default_dataset
    }

    pub fn set_default_db_type(&self, db_type: Option<String>) {
        if let Ok(mut g) = self.default_db_type.write() {
            *g = db_type;
        }
    }
    pub fn set_factory(&self, factory: Option<RegistryDatasetFactory<D>>) {
        if let Ok(mut g) = self.dataset_factory.write() {
            *g = factory;
        }
    }
    pub fn has_factory(&self) -> bool {
        self.dataset_factory
            .read()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }
    pub fn set_dynamic_union_default(&self, enabled: bool) {
        if let Ok(mut g) = self.dynamic_union_default.write() {
            *g = enabled;
        }
    }
    pub fn dynamic_union_default(&self) -> bool {
        self.dynamic_union_default
            .read()
            .map(|g| *g)
            .unwrap_or(false)
    }
    pub fn set_max_datasets(&self, max: Option<usize>) {
        if let Ok(mut g) = self.max_datasets.write() {
            *g = max;
        }
    }
    pub fn max_datasets(&self) -> Option<usize> {
        self.max_datasets.read().ok().and_then(|g| *g)
    }
    pub fn set_backup_dir(&self, dir: Option<PathBuf>) {
        if let Ok(mut g) = self.backup_dir.write() {
            *g = dir;
        }
    }
    pub fn backup_dir(&self) -> Option<PathBuf> {
        self.backup_dir.read().ok().and_then(|g| g.clone())
    }
    pub fn set_compact_hook(&self, hook: Option<DatasetCompactHook<D>>) {
        if let Ok(mut g) = self.compact_hook.write() {
            *g = hook;
        }
    }
    pub fn set_backup_hook(&self, hook: Option<DatasetBackupHook<D>>) {
        if let Ok(mut g) = self.backup_hook.write() {
            *g = hook;
        }
    }
    pub fn register_cleanup_hook(&self, hook: DatasetCleanupHook) {
        if let Ok(mut g) = self.cleanup_hooks.write() {
            g.push(hook);
        }
    }
    pub fn register_delete_guard_hook(&self, hook: DatasetDeleteGuardHook) {
        if let Ok(mut g) = self.delete_guard_hooks.write() {
            g.push(hook);
        }
    }

    pub fn exists(&self, name: &str) -> bool {
        self.datasets
            .read()
            .map(|reg| reg.contains_key(name))
            .unwrap_or(false)
    }
    pub fn get(&self, name: &str) -> Option<Arc<D>> {
        self.datasets
            .read()
            .ok()
            .and_then(|reg| reg.get(name).cloned())
    }

    pub fn list(&self) -> Vec<DatasetInfo> {
        let pairs: Vec<(String, Arc<D>)> = {
            let Ok(reg) = self.datasets.read() else {
                return Vec::new();
            };
            let mut items: Vec<(String, Arc<D>)> = reg
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items
        };
        pairs
            .into_iter()
            .map(|(name, ds)| self.build_info(&name, &ds))
            .collect()
    }

    pub fn get_info(&self, name: &str) -> Result<DatasetInfo, DatasetRegistryError> {
        let ds = self
            .get(name)
            .ok_or_else(|| DatasetRegistryError::NotFound(name.to_string()))?;
        Ok(self.build_info(name, &ds))
    }

    fn build_info(&self, name: &str, ds: &Arc<D>) -> DatasetInfo {
        let fallback_type = self
            .default_db_type
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "unknown".into());
        let db_type = self
            .db_types
            .read()
            .ok()
            .and_then(|m| m.get(name).cloned())
            .unwrap_or(fallback_type);
        let union_default_graph = self
            .union_default_graphs
            .read()
            .map(|u| u.contains(name))
            .unwrap_or(false);
        let created_at_ms = self
            .created_at_ms
            .read()
            .ok()
            .and_then(|m| m.get(name).copied())
            .unwrap_or(0);
        DatasetInfo {
            name: name.to_string(),
            db_type,
            union_default_graph,
            active_branches: discover_branches_in_dataset(ds.as_ref(), name),
            created_at_ms,
        }
    }

    pub fn create(
        &self,
        name: &str,
        db_type: Option<&str>,
        union_default_graph: Option<bool>,
    ) -> Result<DatasetInfo, DatasetRegistryError> {
        if !is_valid_dataset_name(name) {
            return Err(DatasetRegistryError::InvalidName(format!(
                "dataset name '{name}' violates ^[A-Za-z0-9][A-Za-z0-9_-]{{0,63}}$ or reserved rules"
            )));
        }
        let resolved_type = match db_type {
            Some("rena-mem") => "rena-mem".to_string(),
            Some("rena-disk") => "rena-disk".to_string(),
            Some(other) => {
                return Err(DatasetRegistryError::InvalidEngine(format!(
                    "unsupported storage engine '{other}' (expected 'rena-mem' or 'rena-disk')"
                )));
            }
            None => self
                .default_db_type
                .read()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "rena-mem".into()),
        };
        let union_wanted = union_default_graph.unwrap_or_else(|| self.dynamic_union_default());
        let factory = self
            .dataset_factory
            .read()
            .map_err(|_| DatasetRegistryError::Internal("dataset factory lock poisoned".into()))?
            .clone()
            .ok_or_else(|| {
                DatasetRegistryError::NoFactory(
                    "dynamic dataset creation is not enabled (missing factory)".into(),
                )
            })?;

        let _admin = self
            .admin_lock
            .lock()
            .map_err(|_| DatasetRegistryError::Internal("admin lock poisoned".into()))?;
        {
            let mut retired = self
                .retired_datasets
                .lock()
                .map_err(|_| DatasetRegistryError::Internal("retired lock poisoned".into()))?;
            retired.retain(|_, weak| weak.strong_count() > 0);
            if retired.get(name).is_some_and(|w| w.upgrade().is_some()) {
                return Err(DatasetRegistryError::Retiring(name.to_string()));
            }
        }
        {
            let reg = self
                .datasets
                .read()
                .map_err(|_| DatasetRegistryError::Internal("registry lock poisoned".into()))?;
            if reg.contains_key(name) {
                return Err(DatasetRegistryError::AlreadyExists(name.to_string()));
            }
            if let Some(max) = self.max_datasets().filter(|&m| reg.len() >= m) {
                return Err(DatasetRegistryError::QuotaExceeded {
                    max,
                    current: reg.len(),
                });
            }
        }
        let ds = factory(&resolved_type, name).map_err(DatasetRegistryError::InvalidEngine)?;
        ds.persist_dynamic_meta(union_wanted);
        self.run_cleanup_hooks(name);
        if let Ok(mut union) = self.union_default_graphs.write() {
            if union_wanted {
                union.insert(name.to_string());
            } else {
                union.remove(name);
            }
        }
        if let Ok(mut types) = self.db_types.write() {
            types.insert(name.to_string(), resolved_type);
        }
        if let Ok(mut created) = self.created_at_ms.write() {
            created.insert(name.to_string(), epoch_millis());
        }
        self.datasets
            .write()
            .map_err(|_| DatasetRegistryError::Internal("registry lock poisoned".into()))?
            .insert(name.to_string(), Arc::clone(&ds));
        Ok(self.build_info(name, &ds))
    }

    pub fn delete(&self, name: &str) -> Result<(), DatasetRegistryError> {
        if !is_valid_dataset_name(name) {
            return Err(DatasetRegistryError::InvalidName(name.to_string()));
        }
        let _admin = self
            .admin_lock
            .lock()
            .map_err(|_| DatasetRegistryError::Internal("admin lock poisoned".into()))?;
        let guard_hooks = self
            .delete_guard_hooks
            .read()
            .map(|h| h.clone())
            .unwrap_or_default();
        let mut _guards = Vec::with_capacity(guard_hooks.len());
        for hook in guard_hooks {
            _guards.push(hook(name).map_err(DatasetRegistryError::Internal)?);
        }
        let dataset = self
            .get(name)
            .ok_or_else(|| DatasetRegistryError::NotFound(name.to_string()))?;
        dataset.persist_deleted();
        {
            let mut reg = self
                .datasets
                .write()
                .map_err(|_| DatasetRegistryError::Internal("registry lock poisoned".into()))?;
            match reg.get(name) {
                Some(current) if Arc::ptr_eq(current, &dataset) => {
                    reg.remove(name);
                }
                Some(_) => return Err(DatasetRegistryError::Conflict(name.to_string())),
                None => return Err(DatasetRegistryError::NotFound(name.to_string())),
            }
        }
        self.retired_datasets
            .lock()
            .map_err(|_| DatasetRegistryError::Internal("retired lock poisoned".into()))?
            .insert(name.to_string(), Arc::downgrade(&dataset));
        if let Ok(mut types) = self.db_types.write() {
            types.remove(name);
        }
        if let Ok(mut created) = self.created_at_ms.write() {
            created.remove(name);
        }
        if let Ok(mut union) = self.union_default_graphs.write() {
            union.remove(name);
        }
        self.run_cleanup_hooks(name);
        Ok(())
    }

    pub fn compact(&self, name: &str) -> Result<CompactOutcome, DatasetRegistryError> {
        let ds = self
            .get(name)
            .ok_or_else(|| DatasetRegistryError::NotFound(name.to_string()))?;
        let hook = self.compact_hook.read().ok().and_then(|g| g.clone());
        let res = match hook {
            Some(h) => h(name, &ds),
            None => ds.compact_hint(),
        };
        res.map(|()| CompactOutcome {
            dataset: name.to_string(),
        })
        .map_err(DatasetRegistryError::Internal)
    }

    pub fn backup(
        &self,
        name: &str,
        filename: Option<&str>,
    ) -> Result<BackupOutcome, DatasetRegistryError> {
        let dir = self.backup_dir().ok_or_else(|| {
            DatasetRegistryError::BackupNotConfigured(
                "backup directory is not configured (--backup-dir)".into(),
            )
        })?;
        let file = match filename {
            Some(f) => {
                if !is_valid_backup_filename(f) {
                    return Err(DatasetRegistryError::InvalidArgument(format!(
                        "invalid backup filename '{f}': expected 1..=128 [A-Za-z0-9._-] not all dots"
                    )));
                }
                f.to_string()
            }
            None => format!("{name}-{}.rnbk", epoch_millis()),
        };
        let ds = self
            .get(name)
            .ok_or_else(|| DatasetRegistryError::NotFound(name.to_string()))?;
        let out_path = dir.join(&file);
        let hook = self.backup_hook.read().ok().and_then(|g| g.clone());
        let res = match hook {
            Some(h) => h(name, &ds, &out_path),
            None => ds.backup_to(&out_path),
        };
        match res {
            Ok(max_txid) => Ok(BackupOutcome {
                dataset: name.to_string(),
                file,
                max_txid,
            }),
            Err(e) if e.contains("NotLeader") => Err(DatasetRegistryError::NotLeader(e)),
            Err(e) if e.contains("不支持") || e.to_ascii_lowercase().contains("unsupported") => {
                Err(DatasetRegistryError::Unsupported(e))
            }
            Err(e) => Err(DatasetRegistryError::Internal(e)),
        }
    }

    fn run_cleanup_hooks(&self, name: &str) {
        if let Ok(hooks) = self.cleanup_hooks.read() {
            for hook in hooks.iter() {
                hook(name);
            }
        }
    }
}
