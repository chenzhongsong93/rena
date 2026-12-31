//! Issue `#195`（`RENA-STORAGE-I195-01`）`rena bulk-load` 离线极速装载子命令。

use clap::{Args, ValueEnum};
use rena_storage::{bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify};
use std::error::Error;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum BulkFormatArg {
    Auto,
    Nt,
    Nq,
    Ttl,
    Trig,
}

impl From<BulkFormatArg> for BulkLoadFormat {
    fn from(v: BulkFormatArg) -> Self {
        match v {
            BulkFormatArg::Auto => Self::Auto,
            BulkFormatArg::Nt => Self::NTriples,
            BulkFormatArg::Nq => Self::NQuads,
            BulkFormatArg::Ttl => Self::Turtle,
            BulkFormatArg::Trig => Self::TriG,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum BulkOnOffArg {
    On,
    Off,
}

impl BulkOnOffArg {
    fn as_bool(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum BulkVerifyArg {
    None,
    Fast,
    Full,
}

impl From<BulkVerifyArg> for BulkLoadVerify {
    fn from(v: BulkVerifyArg) -> Self {
        match v {
            BulkVerifyArg::None => Self::None,
            BulkVerifyArg::Fast => Self::Fast,
            BulkVerifyArg::Full => Self::Full,
        }
    }
}

#[derive(Args, Debug)]
#[command(
    name = "bulk-load",
    about = "Offline bounded-memory parallel bulk loader emitting self-verifiable v8 storage"
)]
pub(crate) struct BulkLoadArgs {
    /// Target v8 dataset directory (must be empty or absent; env: RENA_DATA_DIR)
    #[arg(long, value_name = "PATH")]
    dir: Option<PathBuf>,
    /// Input RDF file path(s) (.nt/.nq/.ttl/.trig; repeatable)
    #[arg(long = "input", value_name = "PATH", required = true, num_args = 1..)]
    inputs: Vec<PathBuf>,
    /// Input RDF syntax (default: auto by file extension)
    #[arg(long, value_enum, default_value_t = BulkFormatArg::Auto)]
    format: BulkFormatArg,
    /// Tenant ID (default: 1, env: RENA_TENANT)
    #[arg(long, value_name = "U32")]
    tenant: Option<u32>,
    /// Bounded RAM budget in MiB (>= 64, default: 1024, env: RENA_BULK_LOAD_MEMORY_MB)
    #[arg(long = "memory-budget-mb", value_name = "USIZE")]
    memory_budget_mb: Option<usize>,
    /// Parallel worker threads (default: min(available_parallelism, 16), env: RENA_BULK_LOAD_THREADS)
    #[arg(long, value_name = "USIZE")]
    threads: Option<usize>,
    /// Enable/disable ADR-A6 canonical scalar inline TermIds (default: on)
    #[arg(long = "inline-scalars", value_enum, default_value_t = BulkOnOffArg::On)]
    inline_scalars: BulkOnOffArg,
    /// Enable/disable ColdDenseSubjects (.rds) IFA emission (default: on)
    #[arg(long = "ifa", value_enum, default_value_t = BulkOnOffArg::On)]
    ifa: BulkOnOffArg,
    /// Post-load v8 verification level (default: fast, env: RENA_BULK_LOAD_VERIFY)
    #[arg(long, value_enum)]
    verify: Option<BulkVerifyArg>,
    /// Temporary external-sort spill directory (defaults to target dir)
    #[arg(long = "temp-dir", value_name = "PATH")]
    temp_dir: Option<PathBuf>,
}

fn non_empty_env(name: &str) -> Result<Option<String>, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(v) if v.trim().is_empty() => Ok(None),
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(format!("读取环境变量 {name} 失败：{e}").into()),
    }
}

fn resolve_dir(arg: Option<PathBuf>) -> Result<PathBuf, Box<dyn Error>> {
    if let Some(p) = arg {
        return Ok(p);
    }
    if let Some(s) = non_empty_env("RENA_DATA_DIR")? {
        return Ok(PathBuf::from(s));
    }
    Err("bulk-load 缺少目标目录：请提供 --dir <PATH> 或设置 RENA_DATA_DIR".into())
}

fn resolve_parsed_env<T: std::str::FromStr>(
    cli_val: Option<T>,
    env_name: &str,
    default_val: T,
) -> Result<T, Box<dyn Error>>
where
    T::Err: std::fmt::Display,
{
    if let Some(v) = cli_val {
        return Ok(v);
    }
    if let Some(raw) = non_empty_env(env_name)? {
        let parsed = raw
            .trim()
            .parse::<T>()
            .map_err(|e| format!("环境变量 {env_name}={raw:?} 解析失败：{e}"))?;
        return Ok(parsed);
    }
    Ok(default_val)
}

fn resolve_verify(cli_val: Option<BulkVerifyArg>) -> Result<BulkLoadVerify, Box<dyn Error>> {
    if let Some(v) = cli_val {
        return Ok(v.into());
    }
    if let Some(raw) = non_empty_env("RENA_BULK_LOAD_VERIFY")? {
        return BulkLoadVerify::parse_str(&raw).ok_or_else(|| {
            format!("环境变量 RENA_BULK_LOAD_VERIFY={raw:?} 非法（允许：none|fast|full）").into()
        });
    }
    Ok(BulkLoadVerify::Fast)
}

pub(crate) fn run_bulk_load(args: BulkLoadArgs) -> Result<(), Box<dyn Error>> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let defaults = BulkLoadConfig::default();
    let dir = resolve_dir(args.dir)?;
    let tenant = resolve_parsed_env(args.tenant, "RENA_TENANT", defaults.tenant)?;
    let memory_budget_mb = resolve_parsed_env(
        args.memory_budget_mb,
        "RENA_BULK_LOAD_MEMORY_MB",
        defaults.memory_budget_mb,
    )?;
    let threads = resolve_parsed_env(args.threads, "RENA_BULK_LOAD_THREADS", defaults.threads)?;
    let verify = resolve_verify(args.verify)?;

    let cfg = BulkLoadConfig {
        dir: dir.clone(),
        inputs: args.inputs,
        format: args.format.into(),
        tenant,
        memory_budget_mb,
        threads,
        inline_scalars: args.inline_scalars.as_bool(),
        enable_ifa: args.ifa.as_bool(),
        verify,
        temp_dir: args.temp_dir,
    };

    let rep = bulk_load_v8(cfg)?;
    let pt = rep.phase_timings;
    tracing::info!(
        dir = %dir.display(),
        input_quads = rep.input_quads,
        unique_default_triples = rep.unique_default_triples,
        unique_named_quads = rep.unique_named_quads,
        unique_dict_terms = rep.unique_dict_terms,
        named_graphs = rep.named_graphs,
        triple_terms = rep.triple_terms,
        elapsed_ms = rep.elapsed_ms,
        ingest_ms = pt.ingest_ms,
        dict_emit_ms = pt.dict_emit_ms,
        index_emit_ms = pt.index_emit_ms,
        verify_ms = pt.verify_ms,
        dir_bytes = rep.dir_bytes,
        "rena bulk-load completed"
    );
    let summary = serde_json::json!({
        "dir": dir,
        "tenant": tenant,
        "input_quads": rep.input_quads,
        "unique_default_triples": rep.unique_default_triples,
        "unique_named_quads": rep.unique_named_quads,
        "unique_dict_terms": rep.unique_dict_terms,
        "named_graphs": rep.named_graphs,
        "triple_terms": rep.triple_terms,
        "elapsed_ms": rep.elapsed_ms,
        "dir_bytes": rep.dir_bytes,
        "phase_timings": {
            "ingest_ms": pt.ingest_ms,
            "dict_emit_ms": pt.dict_emit_ms,
            "dict_dedup_ms": pt.dict_dedup_ms,
            "dict_str_ms": pt.dict_str_ms,
            "dict_nodes_ms": pt.dict_nodes_ms,
            "dict_rdic_ms": pt.dict_rdic_ms,
            "dict_lookup_ms": pt.dict_lookup_ms,
            "index_emit_ms": pt.index_emit_ms,
            "index_reassemble_ms": pt.index_reassemble_ms,
            "index_merge_sort_ms": pt.index_merge_sort_ms,
            "index_rcic_ms": pt.index_rcic_ms,
            "index_finalize_ms": pt.index_finalize_ms,
            "verify_ms": pt.verify_ms,
        },
    });
    println!("{summary}");
    Ok(())
}
