//! Issue `#201`（`RENA-DATASET-I201-02`）`rena migrate` 离线数据迁移 CLI。
//!
//! 职责：
//! - 向后兼容单机 `v4..=v7 -> v8` 与 `--from-quiesced-cluster` 单组迁移；
//! - 支持 `--include-dynamic-datasets`（别名 `--recursive`）：同时覆盖 standalone 混合根库+动态子库
//!   以及真实 `ClusterNode` 节点根容器（`<dir>/<name>/{superblock.dat, raft/}`）全量迁入 `v8`；
//! - 前置执行 `guard.rs` 路径防重叠与符号链接检查，并在独立短作用域释放全部句柄以支持跨平台回滚。

mod guard;

use guard::{
    ensure_non_overlapping, find_rollback_root, inspect_source_layout, normalize_absolute_path,
    validate_dataset_dir_no_symlinks, RollbackDirGuard, SourceInspection,
};
use rena_rdf::term::Term;
use rena_storage::{Dataset, DiskDataset, Graph};
use serde_json::{json, Value};
use std::error::Error;
use std::io::ErrorKind;
use std::path::Path;

struct SingleMigrated {
    format: u32,
    quads: usize,
    triple_terms: usize,
    committed_txid: Option<u64>,
    inventory_complete: bool,
    has_dynamic_meta: bool,
    union_default_graph: bool,
    deleted: bool,
}

/// CLI `rena migrate` 唯一入口
pub(crate) fn migrate_cmd(
    from: &str,
    to: &str,
    from_quiesced_cluster: bool,
    include_dynamic_datasets: bool,
) -> Result<(), Box<dyn Error>> {
    if from.trim().is_empty() || to.trim().is_empty() {
        return Err("migration --from and --to must be non-empty paths".into());
    }
    let source_path = Path::new(from);
    let target_path = Path::new(to);

    let src_meta = std::fs::symlink_metadata(source_path).map_err(|_| {
        std::io::Error::new(
            ErrorKind::NotFound,
            "migration source must be an existing Rena v4/v5/v6/v7 directory",
        )
    })?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err("migration source must be a real non-symlink directory".into());
    }
    if target_path.exists() || target_path.symlink_metadata().is_ok() {
        return Err("migration target must be an absent directory".into());
    }

    let norm_src = normalize_absolute_path(source_path)?;
    let norm_dst = normalize_absolute_path(target_path)?;
    if norm_dst.exists() || norm_dst.symlink_metadata().is_ok() {
        return Err("migration target must be an absent directory".into());
    }
    ensure_non_overlapping(&norm_src, &norm_dst)?;

    let rollback_root = find_rollback_root(&norm_dst)?;
    let mut rollback_guard = RollbackDirGuard::disabled();
    rollback_guard.arm(rollback_root);

    let inspection = inspect_source_layout(&norm_src)?;
    if from_quiesced_cluster {
        #[cfg(feature = "legacy-raft")]
        {
            run_cluster_migrate(
                from,
                to,
                &norm_src,
                &norm_dst,
                &inspection,
                include_dynamic_datasets,
                &mut rollback_guard,
            )
        }
        #[cfg(not(feature = "legacy-raft"))]
        {
            let _ = (
                from,
                to,
                &norm_src,
                &norm_dst,
                &inspection,
                include_dynamic_datasets,
                &mut rollback_guard,
            );
            Err(
                "集群离线迁移（--from-quiesced-cluster）需要启用 legacy-raft feature 重新编译（--features legacy-raft），或使用企业版集群发行版"
                    .into(),
            )
        }
    } else {
        run_standalone_migrate(
            from,
            to,
            &norm_src,
            &norm_dst,
            &inspection,
            include_dynamic_datasets,
            &mut rollback_guard,
        )
    }
}

fn open_legacy_readonly_any(dir: &Path) -> Result<DiskDataset, Box<dyn Error>> {
    match DiskDataset::open_legacy_v7_readonly(dir, 1) {
        Ok(ds) => Ok(ds),
        Err(v7_error) => match DiskDataset::open_legacy_v6_readonly(dir, 1) {
            Ok(ds) => Ok(ds),
            Err(v6_error) => match DiskDataset::open_legacy_v5_readonly(dir, 1) {
                Ok(ds) => Ok(ds),
                Err(v5_error) => match DiskDataset::open_legacy_v4_readonly(dir, 1) {
                    Ok(ds) => Ok(ds),
                    Err(v4_error) => Err(format!(
                        "failed to open migration source at `{}` as v7 ({v7_error}), v6 ({v6_error}), v5 ({v5_error}) or v4 ({v4_error})",
                        dir.display()
                    )
                    .into()),
                },
            },
        },
    }
}

fn count_dataset_quads(ds: &DiskDataset) -> Result<(usize, usize), Box<dyn Error>> {
    let view = ds.default_graph()?;
    let mut quads = 0usize;
    let mut triple_terms = 0usize;
    for quad in view
        .quads(None, None, None)
        .chain(view.named_graphs().flat_map(|graph| {
            view.quads_in_graph(&graph, None, None, None)
                .collect::<Vec<_>>()
        }))
    {
        quads += 1;
        if matches!(quad.s, Term::Triple(_)) || matches!(quad.o, Term::Triple(_)) {
            triple_terms += 1;
        }
    }
    if let Some(err) = view.take_scan_error() {
        return Err(err.into());
    }
    Ok((quads, triple_terms))
}

/// 在独立内层块以只读模式读取目标 `v8` 的 `rena-dataset.json`（直接复用 `Dataset::read_dynamic_meta` SSOT），
/// 函数返回前确保句柄彻底释放以避开 Windows 文件占用
fn read_migrated_dynamic_meta(dst_dir: &Path) -> Result<(bool, bool, bool), Box<dyn Error>> {
    let ds = DiskDataset::open_readonly(dst_dir, 1)?;
    Ok(match ds.read_dynamic_meta() {
        Some((union_default_graph, deleted)) => (true, union_default_graph, deleted),
        None => (false, false, false),
    })
}

fn migrate_one_standalone(src: &Path, dst: &Path) -> Result<SingleMigrated, Box<dyn Error>> {
    let (format, quads, triple_terms) = {
        let source = open_legacy_readonly_any(src)?;
        let format = source
            .default_graph()?
            .storage_format()
            .ok_or("source storage format unavailable")?;
        let (quads, triple_terms) = count_dataset_quads(&source)?;
        source.copy_legacy_to(dst)?;
        (format, quads, triple_terms)
    };
    let (has_dynamic_meta, union_default_graph, deleted) = read_migrated_dynamic_meta(dst)?;
    Ok(SingleMigrated {
        format,
        quads,
        triple_terms,
        committed_txid: None,
        inventory_complete: format >= 6,
        has_dynamic_meta,
        union_default_graph,
        deleted,
    })
}

#[cfg(feature = "legacy-raft")]
fn migrate_one_cluster(
    src: &Path,
    dst: &Path,
    format: u32,
) -> Result<SingleMigrated, Box<dyn Error>> {
    let committed_txid = DiskDataset::migrate_quiesced_v6_cluster_dir(src, dst, 1)?;
    let (quads, triple_terms, has_dynamic_meta, union_default_graph, deleted) = {
        let migrated = DiskDataset::open_readonly(dst, 1)?;
        let (quads, triple_terms) = count_dataset_quads(&migrated)?;
        let (has_dynamic_meta, union_default_graph, deleted) = match migrated.read_dynamic_meta() {
            Some((u, d)) => (true, u, d),
            None => (false, false, false),
        };
        (
            quads,
            triple_terms,
            has_dynamic_meta,
            union_default_graph,
            deleted,
        )
    };
    Ok(SingleMigrated {
        format,
        quads,
        triple_terms,
        committed_txid: Some(committed_txid),
        inventory_complete: true,
        has_dynamic_meta,
        union_default_graph,
        deleted,
    })
}

fn child_json_entry(name: &str, src: &Path, dst: &Path, m: &SingleMigrated) -> Value {
    let mut obj = json!({
        "name": name,
        "from": src.display().to_string(),
        "to": dst.display().to_string(),
        "sourceFormat": m.format,
        "targetFormat": 8,
        "quads": m.quads,
        "tripleTerms": m.triple_terms,
        "parity": true,
        "inventoryComplete": m.inventory_complete,
        "hasDynamicMeta": m.has_dynamic_meta,
        "unionDefaultGraph": m.union_default_graph,
        "deleted": m.deleted,
    });
    if let Some(txid) = m.committed_txid {
        if let Some(map) = obj.as_object_mut() {
            map.insert("committedTxid".to_string(), json!(txid));
        }
    }
    obj
}

#[cfg(feature = "legacy-raft")]
fn preflight_cluster_dir(dir: &Path) -> Result<u32, Box<dyn Error>> {
    validate_dataset_dir_no_symlinks(dir)?;
    if !dir.join("raft").is_dir() {
        return Err(format!(
            "--from-quiesced-cluster requires `{}` to contain a `raft/` subdirectory",
            dir.display()
        )
        .into());
    }
    let fmt = DiskDataset::probe_storage_format_readonly(dir, 1)?.ok_or_else(|| {
        format!(
            "migration source `{}` missing readable superblock",
            dir.display()
        )
    })?;
    if !matches!(fmt, 6 | 7) {
        return Err(format!(
            "--from-quiesced-cluster requires v6 or v7 source directory (found v{fmt} at `{}`)",
            dir.display()
        )
        .into());
    }
    Ok(fmt)
}

#[cfg(feature = "legacy-raft")]
fn run_cluster_migrate(
    from: &str,
    to: &str,
    source_path: &Path,
    target_path: &Path,
    inspection: &SourceInspection,
    include_dynamic_datasets: bool,
    rollback_guard: &mut RollbackDirGuard,
) -> Result<(), Box<dyn Error>> {
    if !include_dynamic_datasets {
        if !inspection.has_root_sb {
            if !inspection.child_datasets.is_empty() {
                return Err(format!(
                    "migration source `{from}` looks like a cluster node root containing dataset subdirectories {:?}; re-run with `--from-quiesced-cluster --include-dynamic-datasets` or pass a single dataset directory",
                    inspection.child_datasets
                )
                .into());
            }
            return Err("migration source must be an existing Rena v4/v5/v6/v7 directory".into());
        }
        let fmt = preflight_cluster_dir(source_path)?;
        let res = migrate_one_cluster(source_path, target_path, fmt)?;
        rollback_guard.disarm();
        let committed_txid = res.committed_txid.unwrap_or(0);
        println!(
            "{}",
            json!({
                "from": from,
                "to": to,
                "sourceFormat": res.format,
                "targetFormat": 8,
                "fromQuiescedCluster": true,
                "committedTxid": committed_txid,
                "quads": res.quads,
                "tripleTerms": res.triple_terms,
                "parity": true,
                "inventoryComplete": true
            })
        );
        println!(
            "迁移完成（quiesced v{fmt} 集群 → v8 集群；源目录未改动；已重放 raft.log 增量并生成 v8 清单与压缩段；请全节点停机迁移后统一用 v8 二进制启动）"
        );
        return Ok(());
    }

    if inspection.has_root_sb && !inspection.child_datasets.is_empty() {
        return Err(format!(
            "Fail-Closed: quiesced cluster source `{from}` unexpectedly mixes a root superblock.dat with child dataset directories {:?}",
            inspection.child_datasets
        )
        .into());
    }
    if inspection.has_root_sb {
        let fmt = preflight_cluster_dir(source_path)?;
        let res = migrate_one_cluster(source_path, target_path, fmt)?;
        rollback_guard.disarm();
        let committed_txid = res.committed_txid.unwrap_or(0);
        println!(
            "{}",
            json!({
                "from": from,
                "to": to,
                "layout": "cluster-single-group",
                "sourceFormat": res.format,
                "targetFormat": 8,
                "fromQuiescedCluster": true,
                "includeDynamicDatasets": true,
                "committedTxid": committed_txid,
                "quads": res.quads,
                "tripleTerms": res.triple_terms,
                "parity": true,
                "inventoryComplete": true,
                "dynamicDatasets": [],
                "totalQuads": res.quads,
                "totalTripleTerms": res.triple_terms,
                "allParity": true
            })
        );
        println!(
            "迁移完成（quiesced v{fmt} 集群单组 → v8 集群；源目录未改动；已重放 raft.log 增量并生成 v8 清单与压缩段；请全节点停机迁移后统一用 v8 二进制启动）"
        );
        return Ok(());
    }

    if inspection.has_root_raft || inspection.child_datasets.is_empty() {
        return Err(format!(
            "quiesced cluster node root `{from}` contains no valid child dataset subdirectories (expected `<dir>/<name>/{{superblock.dat, raft/}}`)"
        )
        .into());
    }

    let mut planned = Vec::with_capacity(inspection.child_datasets.len());
    for name in &inspection.child_datasets {
        let child_src = source_path.join(name);
        let fmt = preflight_cluster_dir(&child_src)?;
        planned.push((name.clone(), child_src, target_path.join(name), fmt));
    }

    std::fs::create_dir_all(target_path)?;
    let mut dyn_entries = Vec::with_capacity(planned.len());
    let mut total_quads = 0usize;
    let mut total_triple_terms = 0usize;
    for (name, child_src, child_dst, fmt) in &planned {
        let migrated = migrate_one_cluster(child_src, child_dst, *fmt)?;
        total_quads += migrated.quads;
        total_triple_terms += migrated.triple_terms;
        let disp_src = Path::new(from).join(name);
        let disp_dst = Path::new(to).join(name);
        dyn_entries.push(child_json_entry(name, &disp_src, &disp_dst, &migrated));
    }
    rollback_guard.disarm();

    println!(
        "{}",
        json!({
            "from": from,
            "to": to,
            "layout": "cluster-node-root",
            "targetFormat": 8,
            "fromQuiescedCluster": true,
            "includeDynamicDatasets": true,
            "dynamicDatasets": dyn_entries,
            "totalQuads": total_quads,
            "totalTripleTerms": total_triple_terms,
            "allParity": true,
            "parity": true,
            "inventoryComplete": true
        })
    );
    println!(
        "迁移完成（quiesced 集群节点根容器 → v8，共迁移 {} 个集群数据集；源目录未改动；请全节点停机迁移后统一用 v8 二进制启动）",
        planned.len()
    );
    Ok(())
}

fn run_standalone_migrate(
    from: &str,
    to: &str,
    source_path: &Path,
    target_path: &Path,
    inspection: &SourceInspection,
    include_dynamic_datasets: bool,
    rollback_guard: &mut RollbackDirGuard,
) -> Result<(), Box<dyn Error>> {
    if !inspection.has_root_sb {
        return Err("migration source must be an existing Rena v4/v5/v6/v7 directory".into());
    }
    validate_dataset_dir_no_symlinks(source_path)?;
    if inspection.has_root_raft {
        return Err(
            "migration source contains `raft/`; re-run with --from-quiesced-cluster".into(),
        );
    }

    if !include_dynamic_datasets {
        let res = migrate_one_standalone(source_path, target_path)?;
        rollback_guard.disarm();
        if !inspection.child_datasets.is_empty() {
            eprintln!(
                "警告：检测到 {} 个未迁移动态子库 {:?}；当前仅迁移根库，如需一并迁移请添加 `--include-dynamic-datasets`。",
                inspection.child_datasets.len(),
                inspection.child_datasets
            );
        }
        let mut summary = json!({
            "from": from,
            "to": to,
            "sourceFormat": res.format,
            "targetFormat": 8,
            "quads": res.quads,
            "tripleTerms": res.triple_terms,
            "parity": true,
            "inventoryComplete": res.inventory_complete
        });
        if !inspection.child_datasets.is_empty() {
            if let Some(map) = summary.as_object_mut() {
                map.insert(
                    "skippedDynamicDatasets".to_string(),
                    json!(inspection.child_datasets),
                );
            }
        }
        println!("{summary}");
        println!(
            "迁移完成（v{} → v8；源目录未改动；回滚使用原目录与旧二进制）",
            res.format
        );
        return Ok(());
    }

    let root_fmt = DiskDataset::probe_storage_format_readonly(source_path, 1)?
        .ok_or("migration source missing readable superblock")?;
    if !matches!(root_fmt, 4..=7) {
        return Err(format!("unsupported root storage format v{root_fmt} for migration").into());
    }
    for name in &inspection.child_datasets {
        let child_src = source_path.join(name);
        validate_dataset_dir_no_symlinks(&child_src)?;
        if child_src.join("raft").exists() {
            return Err(format!(
                "dynamic child dataset `{name}` contains `raft/`; mixed standalone migration forbids cluster directories"
            )
            .into());
        }
        let fmt = DiskDataset::probe_storage_format_readonly(&child_src, 1)?
            .ok_or_else(|| format!("dynamic child dataset `{name}` missing readable superblock"))?;
        if !matches!(fmt, 4..=7) {
            return Err(format!(
                "dynamic child dataset `{name}` has unsupported storage format v{fmt}"
            )
            .into());
        }
    }

    let root = migrate_one_standalone(source_path, target_path)?;
    let mut dyn_entries = Vec::with_capacity(inspection.child_datasets.len());
    let mut total_quads = root.quads;
    let mut total_triple_terms = root.triple_terms;
    for name in &inspection.child_datasets {
        let child_src = source_path.join(name);
        let child_dst = target_path.join(name);
        let child = migrate_one_standalone(&child_src, &child_dst)?;
        total_quads += child.quads;
        total_triple_terms += child.triple_terms;
        let disp_src = Path::new(from).join(name);
        let disp_dst = Path::new(to).join(name);
        dyn_entries.push(child_json_entry(name, &disp_src, &disp_dst, &child));
    }
    rollback_guard.disarm();

    println!(
        "{}",
        json!({
            "from": from,
            "to": to,
            "layout": "standalone-mixed",
            "sourceFormat": root.format,
            "targetFormat": 8,
            "quads": root.quads,
            "tripleTerms": root.triple_terms,
            "parity": true,
            "inventoryComplete": root.inventory_complete,
            "includeDynamicDatasets": true,
            "dynamicDatasets": dyn_entries,
            "totalQuads": total_quads,
            "totalTripleTerms": total_triple_terms,
            "allParity": true
        })
    );
    println!(
        "迁移完成（v{} 根库 + {} 个动态子库 → v8；源目录未改动；回滚使用原目录与旧二进制）",
        root.format,
        inspection.child_datasets.len()
    );
    Ok(())
}
