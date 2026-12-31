//! Issue `#201`（`RENA-DATASET-I201-02`）`rena migrate` 路径防重叠、符号链接 Fail-Closed 与多层祖先原子回滚守卫。

use std::error::Error;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub(super) struct RollbackDirGuard {
    root: Option<PathBuf>,
}

impl RollbackDirGuard {
    pub(super) fn disabled() -> Self {
        Self { root: None }
    }

    pub(super) fn arm(&mut self, root: PathBuf) {
        self.root = Some(root);
    }

    pub(super) fn disarm(&mut self) {
        self.root = None;
    }
}

impl Drop for RollbackDirGuard {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            if root.exists() {
                let _ = std::fs::remove_dir_all(&root);
            }
        }
    }
}

pub(super) struct SourceInspection {
    pub(super) has_root_sb: bool,
    pub(super) has_root_raft: bool,
    pub(super) child_datasets: Vec<String>,
}

/// 锚定当前工作目录并沿文件系统从左向右逐段规范化（已存在前缀 `canonicalize` 后再消解 `..`，
/// 杜绝 `symlink_dir/..` 绕过与不存在中间目录后 `..` 跨 OS 语义分裂）
pub(super) fn normalize_absolute_path(path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let anchored = if path.is_relative() {
        std::env::current_dir()?.join(path)
    } else {
        path.to_path_buf()
    };

    let mut resolved = PathBuf::new();
    let mut missing_tail: Vec<OsString> = Vec::new();

    for comp in anchored.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => {
                resolved.push(comp.as_os_str());
                if let Ok(canon_root) = std::fs::canonicalize(&resolved) {
                    resolved = canon_root;
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !missing_tail.is_empty() {
                    return Err(format!(
                        "migration path `{}` must not traverse `..` after non-existent components",
                        path.display()
                    )
                    .into());
                }
                let meta = std::fs::metadata(&resolved).map_err(|e| {
                    format!("cannot inspect directory `{}`: {e}", resolved.display())
                })?;
                if !meta.is_dir() {
                    return Err(format!(
                        "migration path `{}` traverses parent of non-directory `{}`",
                        path.display(),
                        resolved.display()
                    )
                    .into());
                }
                if !resolved.pop() {
                    return Err(format!(
                        "migration path `{}` traverses above root directory",
                        path.display()
                    )
                    .into());
                }
            }
            Component::Normal(seg) => {
                if !missing_tail.is_empty() {
                    missing_tail.push(seg.to_os_string());
                    continue;
                }
                let candidate = resolved.join(seg);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        resolved = std::fs::canonicalize(&candidate).map_err(|e| {
                            format!(
                                "Fail-Closed: cannot resolve `{}` (broken or inaccessible symlink): {e}",
                                candidate.display()
                            )
                        })?;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        missing_tail.push(seg.to_os_string());
                    }
                    Err(e) => {
                        return Err(format!(
                            "failed to inspect path component `{}`: {e}",
                            candidate.display()
                        )
                        .into());
                    }
                }
            }
        }
    }

    if resolved.as_os_str().is_empty() {
        return Err(format!(
            "cannot resolve existing ancestor for migration path `{}`",
            path.display()
        )
        .into());
    }
    for tail in missing_tail {
        resolved.push(tail);
    }
    Ok(resolved)
}

pub(super) fn ensure_non_overlapping(
    norm_src: &Path,
    norm_dst: &Path,
) -> Result<(), Box<dyn Error>> {
    if norm_dst == norm_src || norm_dst.starts_with(norm_src) || norm_src.starts_with(norm_dst) {
        return Err(format!(
            "migration source `{}` and target `{}` must not overlap or contain each other",
            norm_src.display(),
            norm_dst.display()
        )
        .into());
    }
    Ok(())
}

/// 查找目标路径向上首个“自身不存在但其父目录存在”的祖先，确保多级建目录失败时整棵新建前缀可回滚
pub(super) fn find_rollback_root(norm_dst: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let mut cur = norm_dst.to_path_buf();
    while let Some(parent) = cur.parent() {
        if parent.exists() || parent.symlink_metadata().is_ok() {
            if cur.exists() || cur.symlink_metadata().is_ok() {
                return Err("migration target must be an absent directory".into());
            }
            return Ok(cur);
        }
        cur = parent.to_path_buf();
    }
    Err(format!(
        "cannot determine rollback root for target `{}`",
        norm_dst.display()
    )
    .into())
}

fn ensure_regular_non_symlink_file(path: &Path, label: &str) -> Result<(), Box<dyn Error>> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("missing required {label} at `{}`: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Fail-Closed: symlink is forbidden at `{}` ({label})",
            path.display()
        )
        .into());
    }
    if !meta.is_file() {
        return Err(format!("expected regular file at `{}` ({label})", path.display()).into());
    }
    Ok(())
}

fn ensure_optional_non_symlink(
    path: &Path,
    expect_dir: bool,
    label: &str,
) -> Result<bool, Box<dyn Error>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Fail-Closed: symlink is forbidden at `{}` ({label})",
                    path.display()
                )
                .into());
            }
            let type_ok = if expect_dir {
                meta.is_dir()
            } else {
                meta.is_file()
            };
            if !type_ok {
                return Err(
                    format!("unexpected file type at `{}` ({label})", path.display()).into(),
                );
            }
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed to inspect `{}` ({label}): {e}", path.display()).into()),
    }
}

fn has_rena_storage_artifact_name(name: &str) -> bool {
    if name == "raft" || matches!(name, "superblock.dat" | "rena-dataset.json" | "wal.log") {
        return true;
    }
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "dat" | "rmf" | "rci" | "rdi" | "rst" | "rcd" | "rtt" | "rrx" | "rds" | "idx"
            )
        })
}

fn ensure_dir_entries_no_symlinks(dir: &Path, context: &str) -> Result<(), Box<dyn Error>> {
    for entry_res in std::fs::read_dir(dir)? {
        let entry = entry_res?;
        if entry.file_type()?.is_symlink() {
            return Err(format!(
                "Fail-Closed: symlink `{}` inside `{}` ({context}) is forbidden during migration",
                entry.file_name().to_string_lossy(),
                dir.display()
            )
            .into());
        }
    }
    Ok(())
}

fn ensure_absent_superblock_dir_clean(
    child_dir: &Path,
    child_name: &str,
) -> Result<(), Box<dyn Error>> {
    for entry_res in std::fs::read_dir(child_dir)? {
        let entry = entry_res?;
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if entry.file_type()?.is_symlink() {
            return Err(format!(
                "Fail-Closed: symlink `{}` inside candidate directory `{}` is forbidden during migration",
                name,
                child_dir.display()
            )
            .into());
        }
        if has_rena_storage_artifact_name(&name) {
            return Err(format!(
                "Fail-Closed: directory `{child_name}` is missing `superblock.dat` but contains Rena storage or raft artifact `{name}`"
            )
            .into());
        }
    }
    Ok(())
}

pub(super) fn validate_dataset_dir_no_symlinks(dir: &Path) -> Result<(), Box<dyn Error>> {
    let dir_meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot inspect dataset dir `{}`: {e}", dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(format!(
            "Fail-Closed: dataset path `{}` must be a real non-symlink directory",
            dir.display()
        )
        .into());
    }
    ensure_regular_non_symlink_file(&dir.join("superblock.dat"), "superblock.dat")?;
    ensure_optional_non_symlink(&dir.join("rena-dataset.json"), false, "rena-dataset.json")?;
    ensure_optional_non_symlink(&dir.join("wal.log"), false, "wal.log")?;
    let raft_dir = dir.join("raft");
    let has_raft = ensure_optional_non_symlink(&raft_dir, true, "raft")?;
    ensure_dir_entries_no_symlinks(dir, "dataset dir")?;
    if has_raft {
        ensure_dir_entries_no_symlinks(&raft_dir, "raft dir")?;
    }
    Ok(())
}

/// 扫描源根及其第一层子目录：拦截符号链接，同时拒绝缺失 `superblock.dat` 但残留 Rena 存储/Raft 构件的残损子目录
pub(super) fn inspect_source_layout(
    source_path: &Path,
) -> Result<SourceInspection, Box<dyn Error>> {
    let has_root_sb =
        ensure_optional_non_symlink(&source_path.join("superblock.dat"), false, "superblock.dat")?;
    let has_root_raft = ensure_optional_non_symlink(&source_path.join("raft"), true, "raft")?;

    let mut child_datasets = Vec::new();
    for entry_res in std::fs::read_dir(source_path)? {
        let entry = entry_res?;
        let ft = entry.file_type()?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if ft.is_symlink() {
            if name == "raft"
                || rena_fuseki::admin_dataset_name_valid(&name)
                || has_rena_storage_artifact_name(&name)
            {
                return Err(format!(
                    "Fail-Closed: symlink entry `{}` under `{}` is forbidden during migration",
                    name,
                    source_path.display()
                )
                .into());
            }
            continue;
        }
        if ft.is_dir() && name != "raft" && rena_fuseki::admin_dataset_name_valid(&name) {
            let child_sb = entry.path().join("superblock.dat");
            if ensure_optional_non_symlink(&child_sb, false, "child superblock.dat")? {
                child_datasets.push(name);
            } else {
                ensure_absent_superblock_dir_clean(&entry.path(), &name)?;
            }
        }
    }
    child_datasets.sort();
    Ok(SourceInspection {
        has_root_sb,
        has_root_raft,
        child_datasets,
    })
}
