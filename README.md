<div align="center">

<img src="docs/user-guide/assets/logo.png" alt="rena" width="132">

# rena

**Rust-native W3C RDF 1.2 / SPARQL 1.2 / SHACL 1.2 graph database and Living Ontology foundation — single-node, unlimited cores, Apache-2.0.**

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Container](https://img.shields.io/badge/container-quay.io%2Fxingdongweitu%2Frena-3f7fba.svg)](https://quay.io/repository/xingdongweitu/rena)
[![Rust](https://img.shields.io/badge/rust-1.96-orange.svg)](https://www.rust-lang.org/)
[![SPARQL 1.2](https://img.shields.io/badge/W3C%20SPARQL%201.2-251%2F251%20raw-brightgreen.svg)](docs/user-guide/standards.md)
[![SHACL 1.2](https://img.shields.io/badge/W3C%20SHACL%201.2-605%2F605%20raw-brightgreen.svg)](docs/user-guide/standards.md)
[![RDF 1.2](https://img.shields.io/badge/W3C%20RDF%201.2-351%2F351%20raw-brightgreen.svg)](docs/user-guide/standards.md)

[Quick Start](#quick-start) · [Standards & Benchmarks](#standards--benchmarks) · [Architecture](#architecture) · [Showcase](#ecosystem--production-showcase--built-by-xingdongweitu-星动维图) · [Documentation](#documentation) · [RFC Process](docs/rfcs/README.md) · [中文简介](#中文简介)

</div>

---

**rena** (`xdwt-ai/rena`) is an open-source, single-binary graph database and Living Ontology engine written in Rust. It delivers full W3C RDF 1.2, SPARQL 1.1/1.2, SHACL 1.1/1.2, OWL EL/QL/RL reasoning, hybrid continuous/discrete causal dynamics, a unified HTTP + OpenAPI 3.1 + Streamable HTTP MCP gateway, and an optional Apache Jena / Fuseki protocol compatibility layer — all under the Apache-2.0 license with **no CPU core, RAM, or graph-size limits on single-node deployments**.

> **Open-source container registry**: Official open-source container images are published exclusively to [`quay.io/xingdongweitu/rena`](https://quay.io/repository/xingdongweitu/rena).

---

## Why rena?

- **W3C 1.1 & 1.2 conformance in a single kernel**: Built-in support for RDF 1.2 (reified triples, annotations, directional language tags), SPARQL 1.1/1.2 (including federated `SERVICE` and WCOJ multi-way joins), SHACL 1.1/1.2 (constraints and inference rules), SPARQL 1.2 RL, and RDFS / OWL EL / QL / RL reasoning with provenance tracking and cascading deletes.
- **Storage built for 100M+ triple scale**: Tiered cold/hot `fmt v8` persistent storage, 64-bit inline `TermId` encoding, cost-based optimizer (MCV/histogram sketches), 1024-row vectorized SIMD morsel execution, WAL group commit, crash recovery, and offline bounded-memory `bulk-load`.
- **Living Ontology kernel**: Native world state representation, epistemic views (world truth vs. holder belief), mandatory marking row-level security, sparse ledger reconciliation, non-retroactive schema epochs, and deterministic RK4/RK45 ODE + discrete hybrid evolution.
- **Unified API & MCP gateway**: Ships a single `rena` binary exposing `/v1/*` dataset/plugin/OpenAPI 3.1 endpoints, a process-level Streamable HTTP `/mcp` server for AI agents, and an optional Fuseki-compatible endpoint layer (disable anytime with `--compat-fuseki=false`).
- **Operational essentials included**: Online backup & point-in-time recovery (PITR), Argon2id Basic Auth, per-dataset ACLs, TLS (rustls + ring), rate limiting, HNSW vector kNN search, WebSocket neighborhood streaming, optional Kafka ingestion (`--features kafka`), an interactive Web UI at `/ui`, and an in-process WebAssembly SDK (`rena-wasm`).
- **Single-node unlimited cores**: No JVM, no GC pauses, no artificial core or dataset caps in the open-source distribution.

---

## Quick Start

### Run with Docker (OSS image)

```bash
docker run -d --name rena \
  -p 3080:3045 \
  -v rena-data:/data \
  quay.io/xingdongweitu/rena:0.12.0
```

Or build from source:

```bash
git clone https://github.com/xdwt-ai/rena.git && cd rena
cargo build --release -p rena
./target/release/rena serve --storage disk --dir ./rena-data --port 3080
```

### Verify the server

```bash
# Unified gateway health, plugin registry, and OpenAPI 3.1 document
curl -s http://127.0.0.1:3080/v1/health
curl -s http://127.0.0.1:3080/v1/plugins
curl -s http://127.0.0.1:3080/v1/openapi.json

# Create a dataset
curl -s -X POST http://127.0.0.1:3080/v1/datasets \
  -H "Content-Type: application/json" \
  -d '{"name":"demo"}'

# Load Turtle data via the Fuseki-compatible GSP endpoint
curl -X PUT "http://127.0.0.1:3080/dataset/demo/data?graph=http://example.org/people" \
  -H "Content-Type: text/turtle" \
  --data-binary 'PREFIX : <http://example.org/>
:alice :knows :bob ; :name "Alice" .'

# Query via SPARQL
curl -s http://127.0.0.1:3080/dataset/demo/sparql \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT ?name WHERE { GRAPH ?g { ?p <http://example.org/name> ?name } }'
```

Open **http://127.0.0.1:3080/ui** in your browser for the built-in management console, query editor, graph explorer, SHACL validator, and Living Ontology workbench.

To run only `/v1/*` and `/mcp` without the Fuseki compatibility router:

```bash
./target/release/rena serve --storage disk --dir ./rena-data --port 3080 --compat-fuseki=false
```

---

## Standards & Benchmarks

### W3C Conformance Suites

| Specification | Result | Notes |
| --- | --- | --- |
| W3C RDF 1.2 | `351 / 351` (100%) | Full syntax family + `rdf-semantics` `29 / 29` |
| W3C SPARQL 1.1 | `527 / 531` raw (99.2%) | `100.0%` adjusted against spec boundaries |
| W3C SPARQL 1.2 | `251 / 251` raw (100%) | Triple terms, annotations, federated `SERVICE`, WCOJ |
| W3C SHACL 1.1 | `120 / 120` (100%) | Core & SPARQL constraints |
| W3C SHACL 1.2 | `605 / 605` raw (100%) | Including SHACL Inference Rules |
| W3C SPARQL 1.2 RL | `367 / 367` (100%) | Rule language with proof paths |

### 100M-Triple & 1M OLTP Highlights

Measured on native `aarch64` (16 vCPU, 25 GiB memory cgroup, cold page cache, default engine settings):

| Metric | rena v0.12.0 | Highlights |
| --- | --- | --- |
| WatDiv 100M on-disk size | `2,355.7 MiB` | Compact tiered `fmt v8` footprint |
| BSBM 100M bulk-load | `152.7s` (`655k triples/s`) | Bounded-memory offline loader |
| WatDiv 100M complex queries | `WD_F3 3.24 ms` / `C1 16.36 ms` / `C2 27.73 ms` / `C3 2,706 ms` | Cost-based vectorized execution |
| BSBM 100M analytical queries | `BI1 2.25 ms` / `E5 33.53 ms` / `BI2 59.84 ms` | Full transactional read-write engine |
| 1M mixed OLTP (90/10 concurrent) | `7,682 ok_rps` (`0` errors, `517.8 MiB` RSS) | MVCC snapshots with WAL group commit |

*Known areas for future optimization*: BSBM 100M long-literal disk usage (`6.76 GiB`) and selective string-heavy queries (`BI2`, `E5`).

---

## Architecture

The `rena` CLI binary aggregates modular Apache-2.0 Rust crates:

| Layer | Crates | Responsibility |
| --- | --- | --- |
| RDF & Query Core | `rena-rdf`, `rena-sparql`, `rena-shacl`, `rena-owl` | W3C 1.1/1.2 parsing, serialization, CBO/SIMD query execution, SHACL validation/rules, OWL reasoning |
| Storage | `rena-storage` | Tiered `fmt v8` disk storage, MVCC snapshots, WAL group commit, bulk loader, HNSW kNN, streaming traits |
| API & Plugins | `rena-plugin-spi`, `rena-apiserver`, `rena-fuseki`, `rena-server` | Unified `/v1/*` GVR gateway, OpenAPI 3.1, Streamable HTTP `/mcp`, optional Fuseki compatibility, auth/ACL/TLS/rate-limit, optional Kafka source |
| Living Ontology & World Engine | `rena-lo-spi`, `rena-lo-ops`, `rena-lo-engine`, `rena-lo-evolve`, `rena-lo-ledger`, `rena-lo-verify`, `rena-plugin-lo`, `rena-world-*`, `rena-dynamics-ode` | Declarative world state, epistemic projection, mandatory marking RLS, sparse ledger, schema epochs, RK4/RK45 ODE simulation |
| Actions, AI & Embedded | `rena-action`, `rena-oag`, `rena-neurosym`, `rena-agent-sdk`, `rena-wasm` | Action pipelines, agent memory/sessions, vector/scoring integrations, in-process WebAssembly SDK |
| Binary & Offline Tools | `rena`, `tools/rena-sd` | Unified CLI (`serve`, `load`, `bulk-load`, `migrate`, `restore`, `init`) and pure-stdlib XMILE 1.0 bridge |

### Open-Core Scope

This repository (`xdwt-ai/rena`) contains the complete Apache-2.0 **single-node** database and Living Ontology foundation. Commercial distributed clustering, enterprise licensing, and managed operations live outside this repository in separate proprietary packages.

---

## Ecosystem & Production Showcase — Built by Xingdongweitu (星动维图)

`rena` is built and maintained in the open by **[Xingdongweitu (星动维图)](https://www.xingdongweitu.com)**, and powers real-world production systems:

- **[TianQuan (天权)](https://tianquan.xingdongweitu.com)** *(Flagship Production Deployment)* — An AI narrative and living-world creation platform built directly on `rena`'s Living Ontology engine and W3C RDF 1.2 / SPARQL 1.2 / SHACL 1.2 graph foundation, enabling structured world state, epistemic consistency, and long-horizon causal continuity at scale.
- **[SoundStone (响石)](https://soundstone.xingdongweitu.com)** — Part of the Xingdongweitu product ecosystem exploring creative AI workflows alongside `rena`.
- **Official Open-Source Container Image** — [`quay.io/xingdongweitu/rena`](https://quay.io/repository/xingdongweitu/rena) (Apache-2.0 single-node distribution).

> **中文生态展示**：`rena` 由**[星动维图（Xingdongweitu）](https://www.xingdongweitu.com)**开源并持续维护。旗下旗舰生产产品 **[TianQuan（天权）](https://tianquan.xingdongweitu.com)** 基于 `rena` 的 Living Ontology（活态本体）内核与 W3C RDF 1.2 / SPARQL 1.2 / SHACL 1.2 图谱底座构建，面向长周期 AI 叙事与活态世界创作提供结构化状态、认知一致性与因果推演支撑；生态内亦包括 **[SoundStone（响石）](https://soundstone.xingdongweitu.com)** 等产品。

Running `rena` in production, research, or an open-source tool? See **[docs/SHOWCASE.md](docs/SHOWCASE.md)** ("Who Uses Rena") and submit a pull request to add your project!

---

## Documentation

- [User Guide Overview](docs/user-guide/index.md)
- [Architecture Overview](docs/architecture/README.md)
- [Quick Start](docs/user-guide/quickstart.md)
- [Deployment Guide](docs/user-guide/deployment.md)
- [CLI Reference](docs/user-guide/cli-reference.md) & [Configuration Reference](docs/user-guide/configuration.md)
- [HTTP API & MCP Reference](docs/user-guide/api-reference.md)
- [Operations Manual](docs/user-guide/operations.md)
- [Standards & Conformance](docs/user-guide/standards.md)
- [Plugin Development (`rena-plugin/1`)](docs/user-guide/howto/plugin-development.md)
- [Community RFC Process](docs/rfcs/README.md)
- [Changelog](CHANGELOG.md)

---

## Contributing & Community Standards

Community governance, Code of Conduct, Security Policy, and Contribution Guidelines are maintained centrally in [`xdwt-ai/.github`](https://github.com/xdwt-ai/.github).

- Design proposals for public interfaces, query semantics, storage formats, or plugin contracts go through the [Community RFC process](docs/rfcs/README.md).
- Read [CONTRIBUTING.md](CONTRIBUTING.md) for the Open-Core contribution scope and DCO workflow, and [SECURITY.md](SECURITY.md) for private vulnerability reporting.
- Run local checks before submitting a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
cargo test --workspace -- --ignored   # W3C conformance suites
```

---

## 中文简介

**rena**（`xdwt-ai/rena`）是一款使用 Rust 原生构建的开源图谱数据库与活态本体（Living Ontology）底座，采用 **Apache-2.0** 协议，提供**单机无限核、无内存与数据规模限制**的完整能力：

- **全面兼容 W3C 1.1 / 1.2 标准**：原生支持 RDF 1.2、SPARQL 1.1 / 1.2、SHACL 1.1 / 1.2（含推理规则）、SPARQL 1.2 RL 及 OWL EL / QL / RL 推理。
- **亿级分层存储与向量化引擎**：`fmt v8` 冷热分层持久化、64-bit 内联编码、基于代价的优化器（CBO）、1024 行 SIMD Morsel 执行、WAL 组提交与离线有界内存 `bulk-load`。
- **统一网关与插件化扩展**：单个 `rena` 二进制提供 `/v1/*` 数据集与 OpenAPI 3.1 网关、进程级 Streamable HTTP `/mcp` 服务、活态本体演化内核及可按需卸载的 Apache Jena / Fuseki 协议兼容层（`--compat-fuseki=false`）。
- **开源镜像与社区规范**：官方开源镜像仅发布于 [`quay.io/xingdongweitu/rena`](https://quay.io/repository/xingdongweitu/rena)；行为准则、安全披露与贡献规范统一遵循 [`xdwt-ai/.github`](https://github.com/xdwt-ai/.github)，公共特性演进通过 [`docs/rfcs/`](docs/rfcs/README.md) 进行社区 RFC 评审。

---

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
