# Contributing to rena

Thank you for your interest in contributing to **rena** (`xdwt-ai/rena`)! This repository contains the **Apache-2.0 single-node open-source core** (W3C RDF 1.2 / SPARQL 1.2 / SHACL 1.2 / OWL engine, Living Ontology kernel, unified HTTP + MCP gateway, backup/PITR, and `rena-plugin/1` SPI).

Community governance, Code of Conduct, and org-wide templates are maintained in [`xdwt-ai/.github`](https://github.com/xdwt-ai/.github).

## Open-Core Contribution Scope

To keep contributor expectations transparent:

- **Welcome in this repository (Apache-2.0)**:
  - W3C RDF 1.1/1.2, SPARQL 1.1/1.2, SHACL 1.1/1.2, OWL EL/QL/RL conformance fixes and optimizations;
  - Single-node storage (`fmt v8`), query optimizer, vectorized executor, WAL recovery, backup/PITR, and HNSW vector indexing;
  - Living Ontology engine, hybrid ODE/discrete dynamics, and epistemic/RLS operators;
  - Unified `/v1/*` API, OpenAPI 3.1, Streamable HTTP `/mcp`, Web UI, Wasm SDK, and `rena-plugin/1` SPI extensions;
  - Documentation, benchmarks, tutorials, and bug reproductions.
- **Outside the scope of this repository (commercial extensions)**:
  - Multi-node consensus / Raft replication, sharded distributed clustering, cross-region federation, online node rebalancing, and commercial licensing are maintained separately outside this open-source core. Please do not submit PRs implementing multi-node consensus inside this repository.

## Design Proposals (RFCs)

For non-trivial changes affecting public HTTP/MCP APIs, SPARQL/SHACL/RDF semantics, on-disk formats, CLI flags, or the `rena-plugin/1` contract, please start with a community proposal under [docs/rfcs/](docs/rfcs/README.md) before opening a large implementation PR.

## Development Workflow

1. **Fork & branch**: Use a descriptive branch name linked to an issue (e.g., `feat/<topic>-<issue>`, `fix/<topic>-<issue>`, `docs/<topic>-<issue>`).
2. **Keep PRs focused**: One logical change per pull request; include unit/integration tests for bug fixes and new behavior.
3. **Verify locally before submitting**:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --exclude rena-wasm --all-targets -- -D warnings
cargo test --workspace --exclude rena-wasm --no-fail-fast
python3 scripts/doc-smoke/links.py
```

4. **Sign off commits (DCO)**: Every commit must include a Developer Certificate of Origin sign-off (`git commit -s`):

```text
Signed-off-by: Your Name <you@example.com>
```

5. **License**: By contributing, you agree that your contributions will be licensed under the **Apache License, Version 2.0**.

## Reporting Issues & Security Vulnerabilities

- General bugs and feature requests: open an issue on GitHub with reproduction steps, Rust version, OS/arch, and minimal RDF/SPARQL input.
- Security vulnerabilities: **do not** open a public issue — please follow [SECURITY.md](SECURITY.md).
