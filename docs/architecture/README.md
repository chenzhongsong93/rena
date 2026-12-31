# rena Architecture Overview

`rena` (`xdwt-ai/rena`) is a Rust-native, single-node, unlimited-core graph database and Living Ontology engine licensed under **Apache-2.0**. This document provides a concise map of the open-source workspace architecture and extension boundaries.

For operational guides, see the [User Guide](../user-guide/index.md). For proposed public interface or format changes, see the [Community RFC Process](../rfcs/README.md).

---

## Layered Workspace Architecture

```text
+-----------------------------------------------------------------------+
|  Binary Entry & Gateway Assembly                                      |
|  rena (CLI)  ·  rena-apiserver (/v1/*, OpenAPI 3.1, /mcp)             |
|  rena-server (Auth, Argon2id, ACL, Rate Limit, optional Kafka)        |
+-----------------------------------------------------------------------+
|  Protocol Compatibility & Extension Plugins (rena-plugin/1 SPI)       |
|  rena-fuseki (optional Fuseki / SPARQL / GSP / SHACL / Web UI)        |
|  rena-plugin-lo (/v1/api/lo/v1 & MCP)  ·  rena-plugin-spi             |
+-----------------------------------------------------------------------+
|  Semantic Reasoning, Actions & Living Ontology Kernel                 |
|  rena-sparql (CBO + SIMD Morsel + WCOJ)  ·  rena-shacl (1.1 / 1.2)    |
|  rena-owl (RDFS / OWL EL, QL, RL)  ·  rena-action  ·  rena-oag        |
|  rena-neurosym  ·  rena-lo-{spi,verify,ops,engine,ledger,evolve}      |
|  rena-world-{spi,kernel,store-mem,store-rdf,epistemic,planner,...}    |
|  rena-dynamics-ode (deterministic RK4 / RK45)                         |
+-----------------------------------------------------------------------+
|  Core Data Model & Single-Node Storage Engine                         |
|  rena-rdf (RDF 1.1 / 1.2 terms, triple terms, parsers, serializers)   |
|  rena-storage (fmt v8 cold/hot, MVCC, WAL, bulk-load, HNSW,           |
|                backup/PITR, cluster_core SPI primitives)              |
+-----------------------------------------------------------------------+
|  Client & Embedded Targets                                            |
|  rena-agent-sdk (Rust client SDK)  ·  rena-wasm (WebAssembly SDK)     |
+-----------------------------------------------------------------------+
```

---

## Key Architectural Principles

### 1. Strict Dependency Direction
- Foundation crates (`rena-rdf`, `rena-storage`, `rena-sparql`, `rena-shacl`, `rena-owl`, `rena-action`, `rena-oag`, `rena-neurosym`, `rena-fuseki`, `rena-apiserver`, `rena-server`) never depend upward on Living Ontology or world-engine internals.
- The binary root `rena` wires extensions through `rena-plugin-spi` and `rena-plugin-lo`, keeping gateway orchestration decoupled from lower-level storage and semantics.
- Pure kernel and verification crates (`rena-dynamics-ode`, `rena-world-planner`, `rena-lo-verify`, `rena-lo-evolve`) avoid networking/runtime dependencies and preserve deterministic iteration order.

### 2. Storage & Backup Separation (`cluster_core` SPI)
- `rena-storage` implements a self-contained single-node storage engine (`fmt v8` tiered cold/hot files, 64-bit inline `TermId` encoding, MVCC snapshots, group-commit WAL, and crash recovery).
- Online backup and point-in-time recovery (`RNBK` v2) work with zero consensus-library dependencies.
- Protocol-agnostic replication primitives (`apply`, `codec`, `snapshot`, and `ClusterLogDecoder` in `cluster_core`) define a clean SPI boundary without bundling multi-node consensus or cluster orchestration into the Apache-2.0 distribution.

### 3. Plugin Architecture (`rena-plugin/1`)
- The unified HTTP/MCP gateway (`rena-apiserver`) exposes `/v1/health`, `/v1/plugins`, `/v1/openapi.json`, `/v1/datasets`, and process-level Streamable HTTP `/mcp`.
- Legacy Apache Jena / Fuseki endpoints remain available as a first-class compatibility mount and can be disabled with `--compat-fuseki=false`.
- Domain capabilities register through `rena-plugin-spi`, allowing external tools and custom packs to integrate without modifying the core graph engine.

### 4. Security by Default (Fail-Closed)
- Outbound network access is allowlist-gated by default:
  - SPARQL `SERVICE` federation (`--service-allowed-host`);
  - Action webhooks (`--action-webhook-allowed-host`);
  - MCP DNS-rebinding Host checks (`--mcp-allowed-hosts`).
- Authentication uses Argon2id Basic Auth with per-tenant/dataset ACLs and optional mandatory row-level security markings (`RowSecurityFilterPort`).
- Default builds use pure-Rust TLS (`rustls` + `ring`) and exclude optional Kafka dependencies (`--features kafka`).

---

## Core vs. Commercial Extensions

This repository delivers the complete **single-node, unlimited-core** Apache-2.0 database engine (no CPU, RAM, or graph-size caps). Multi-node consensus, sharded clustering, cross-region federation, online rebalancing, and enterprise licensing live outside this open-source core in separate commercial distributions.
