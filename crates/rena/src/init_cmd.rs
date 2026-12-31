//! `rena init [pack] [--dir <path>] [--force]` Zero-IRI quickstart generator (`DEC-002`).

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Supported starter packs for `rena init`.
pub const SUPPORTED_PACKS: &[&str] = &["narrative", "supply-chain"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitSummary {
    pub pack: String,
    pub dir: PathBuf,
    pub files: Vec<String>,
}

/// CLI entrypoint for `rena init`.
pub fn init_cmd(pack: &str, dir: &str, force: bool) -> Result<(), Box<dyn std::error::Error>> {
    let summary = materialize_init_pack(pack, Path::new(dir), force)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    println!(
        "Initialized Rena Zero-IRI starter pack '{}' in {}",
        summary.pack,
        summary.dir.display()
    );
    for file in &summary.files {
        println!("  - {file}");
    }
    println!(
        "Next step: read {}/README.md (5-minute quickstart).",
        summary.dir.display()
    );
    Ok(())
}

/// Write `mechanisms.json`, `world.ttl`, sample requests, and `README.md` into `dir`.
pub fn materialize_init_pack(pack: &str, dir: &Path, force: bool) -> Result<InitSummary, String> {
    let canonical_pack = normalize_pack_name(pack)?;
    let artifacts = build_pack_files(canonical_pack);

    if !force {
        for (name, _) in &artifacts {
            let target = dir.join(name);
            if target.exists() {
                return Err(format!(
                    "target file already exists: {} (pass --force to overwrite)",
                    target.display()
                ));
            }
        }
    }

    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    let mut written = Vec::with_capacity(artifacts.len());
    for (name, content) in artifacts {
        let target = dir.join(name);
        fs::write(&target, content)
            .map_err(|e| format!("failed to write {}: {e}", target.display()))?;
        written.push(name.to_string());
    }
    Ok(InitSummary {
        pack: canonical_pack.to_string(),
        dir: dir.to_path_buf(),
        files: written,
    })
}

fn normalize_pack_name(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "narrative" | "story" => Ok("narrative"),
        "supply-chain" | "supply_chain" | "supplychain" => Ok("supply-chain"),
        other => Err(format!(
            "unsupported init pack '{}'; supported packs: {}",
            other,
            SUPPORTED_PACKS.join(", ")
        )),
    }
}

fn build_pack_files(pack: &str) -> Vec<(&'static str, String)> {
    let (mech_json, ttl, ctx_req, stage_req, readme) = match pack {
        "supply-chain" => (
            supply_chain_mechanisms(),
            supply_chain_turtle(),
            supply_chain_context_req(),
            supply_chain_stage_req(),
            quickstart_readme(
                "supply-chain",
                "供应链牛鞭效应（Supply-Chain Zero-IRI 示例）",
            ),
        ),
        _ => (
            narrative_mechanisms(),
            narrative_turtle(),
            narrative_context_req(),
            narrative_stage_req(),
            quickstart_readme("narrative", "交互叙事推理（Narrative Zero-IRI 示例）"),
        ),
    };
    vec![
        (
            "mechanisms.json",
            format!("{}\n", serde_json::to_string_pretty(&mech_json).unwrap()),
        ),
        ("world.ttl", ttl.to_string()),
        (
            "context_request.json",
            format!("{}\n", serde_json::to_string_pretty(&ctx_req).unwrap()),
        ),
        (
            "stage_request.json",
            format!("{}\n", serde_json::to_string_pretty(&stage_req).unwrap()),
        ),
        ("README.md", readme),
    ]
}

fn narrative_mechanisms() -> Value {
    json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "quickstart-narrative-zero-iri",
        "dimensions": {
            "base": ["trust", "minutes"],
            "conversions": [],
            "property_units": { "suspicion": "trust", "trustLevel": "trust" }
        },
        "clock": { "time_unit": "minutes", "integration_dt": 1.0, "horizon_days": 60.0 },
        "flow_templates": [{
            "id": "rumor_spread",
            "description": "Zero-IRI rumor suspicion accumulation",
            "match": { "entity_type": "Actor" },
            "rate_expression": "0.1",
            "rate_unit": "trust/minutes",
            "inflow": { "target": "self", "stock": "suspicion" }
        }],
        "threshold_rules": [],
        "action_schemas": [{
            "id": "inspect_clue",
            "description": "Inspect a colocated public clue",
            "params": [{ "name": "actor", "kind": "Actor" }],
            "preconditions": [],
            "effects": []
        }]
    })
}

fn narrative_turtle() -> &'static str {
    "@prefix : <urn:rena:quickstart:narrative:> .\n\
     @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
     @prefix cog: <urn:rena:cognition:> .\n\
     @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\n\
     :alice rdf:type :Actor ; :atLocation :lobby ; :trustLevel \"50.0\"^^xsd:double .\n\
     :bob rdf:type :Actor ; :atLocation :vault ; :trustLevel \"20.0\"^^xsd:double .\n\
     :public_ledger rdf:type :Clue ; cog:visibility \"public\" ; :atLocation :lobby .\n\
     :secret_key rdf:type :SecretClue ; cog:visibility \"private\" ; cog:visibleTo :bob .\n\
     :alice :observed :public_ledger .\n\
     :bob :holds :secret_key .\n"
}

fn narrative_context_req() -> Value {
    json!({
        "perspective": { "kind": "actor", "actor": "urn:rena:quickstart:narrative:alice" },
        "seeds": ["urn:rena:quickstart:narrative:alice"],
        "damping": 0.5,
        "max_nodes": 50
    })
}

fn narrative_stage_req() -> Value {
    json!({
        "perspective": { "kind": "actor", "actor": "urn:rena:quickstart:narrative:alice" },
        "revealed_claims": [],
        "partial_admit": true,
        "operation_id": "quickstart-stage-1",
        "turtle": "@prefix : <urn:rena:quickstart:narrative:> .\n:alice :visited :lobby .\n"
    })
}

fn supply_chain_mechanisms() -> Value {
    json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "quickstart-supply-chain-zero-iri",
        "dimensions": {
            "base": ["cases", "day"],
            "conversions": [],
            "property_units": { "inventory": "cases", "backlog": "cases" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.25, "horizon_days": 14.0 },
        "flow_templates": [{
            "id": "factory_shipment",
            "description": "Zero-IRI replenishment flow",
            "match": { "entity_type": "Warehouse" },
            "rate_expression": "10.0",
            "rate_unit": "cases/day",
            "inflow": { "target": "self", "stock": "inventory" }
        }],
        "threshold_rules": [],
        "action_schemas": [{
            "id": "expedite_order",
            "description": "Dispatch an emergency replenishment batch",
            "params": [{ "name": "actor", "kind": "Actor" }],
            "preconditions": [],
            "effects": []
        }]
    })
}

fn supply_chain_turtle() -> &'static str {
    "@prefix : <urn:rena:quickstart:supply:> .\n\
     @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
     @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\n\
     :factory rdf:type :Warehouse ; :inventory \"120.0\"^^xsd:double ; :backlog \"15.0\"^^xsd:double .\n\
     :retailer rdf:type :Store ; :inventory \"40.0\"^^xsd:double ; :backlog \"8.0\"^^xsd:double .\n\
     :factory :supplies :retailer .\n"
}

fn supply_chain_context_req() -> Value {
    json!({
        "perspective": { "kind": "omniscient" },
        "seeds": ["urn:rena:quickstart:supply:factory"],
        "damping": 0.5,
        "max_nodes": 50
    })
}

fn supply_chain_stage_req() -> Value {
    json!({
        "perspective": { "kind": "omniscient" },
        "revealed_claims": [],
        "partial_admit": true,
        "operation_id": "supply-stage-1",
        "turtle": "@prefix : <urn:rena:quickstart:supply:> .\n:retailer :received \"10.0\"^^xsd:double .\n"
    })
}

fn quickstart_readme(pack: &str, title: &str) -> String {
    format!(
        "# {title}\n\n\
         本目录由 `rena init {pack}` 生成，遵循 `rena-world-mechanisms/1` Zero-IRI 契约。\n\n\
         ## 5 分钟快速上手\n\n\
         1. 启动服务：\n   ```bash\n   rena serve --data ./rena-data --port 3030\n   ```\n\
         2. 创建同名 Dataset 并基于 `canonical` 派生 `main` 分支（`lo/v1` refs）：\n\
            `POST /v1/api/datasets/v1` -> `POST /v1/api/lo/v1/datasets/demo/refs/canonical:fork`\n\
         3. 受限上下文唤醒（`lo_awaken`）：\n\
            调用 `POST /v1/api/lo/v1/datasets/demo/awaken`（按 `lo/v1` 字段映射 `context_request.json`）\n\
         4. 风洞预演与增量提交（`lo_ripple` / `lo_commit`）：\n\
            调用 `POST /v1/api/lo/v1/datasets/demo/ripple` 或 `POST /v1/api/lo/v1/datasets/demo/commit`（按 `lo/v1` 字段映射 `stage_request.json`）\n\n\
         > 随包生成的 `context_request.json`、`stage_request.json` 仍保留 `rena-world-mechanisms/1` 旧样例结构，接入 `lo/v1` 时请映射到对应请求字段。\n\
         > 在线 `Reader` 视角将在 P2 开放；P1 仅支持 `omniscient` 与 `actor` 视角。\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_narrative_and_supply_chain_and_respects_force() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = tmp.path().join("nar");
        let s1 = materialize_init_pack("narrative", &nar, false).unwrap();
        assert_eq!(s1.pack, "narrative");
        assert!(nar.join("mechanisms.json").exists());
        assert!(nar.join("world.ttl").exists());
        assert!(nar.join("README.md").exists());
        let readme = fs::read_to_string(nar.join("README.md")).unwrap();
        assert!(readme.contains("/v1/api/lo/v1/datasets/demo/refs/canonical:fork"));
        assert!(readme.contains("/v1/api/lo/v1/datasets/demo/awaken"));
        assert!(readme.contains("/v1/api/lo/v1/datasets/demo/ripple"));
        assert!(!readme.contains("/v1/api/causal/v1"));
        let mech: Value =
            serde_json::from_str(&fs::read_to_string(nar.join("mechanisms.json")).unwrap())
                .unwrap();
        assert_eq!(mech["contract"], "rena-world-mechanisms/1");

        assert!(materialize_init_pack("narrative", &nar, false).is_err());
        materialize_init_pack("narrative", &nar, true).unwrap();

        let sup = tmp.path().join("sup");
        let s2 = materialize_init_pack("supply-chain", &sup, false).unwrap();
        assert_eq!(s2.pack, "supply-chain");
        assert!(sup.join("mechanisms.json").exists());
        assert!(materialize_init_pack("unknown-pack", &sup, true).is_err());
    }
}
