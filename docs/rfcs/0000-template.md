# RFC 0000: <Short Descriptive Title>

- **Feature Name**: `<short_snake_case_name>`
- **Start Date**: `YYYY-MM-DD`
- **Status**: Draft | In Discussion | FCP | Accepted | Deferred | Withdrawn
- **Area**: Storage | Query | Reasoning | Living Ontology | API / MCP | Plugin SPI | Security | CLI | Tooling
- **RFC PR**: [xdwt-ai/rena#0000](https://github.com/xdwt-ai/rena/pull/0000)
- **Tracking Issue**: [xdwt-ai/rena#0000](https://github.com/xdwt-ai/rena/issues/0000)

## Summary

One concise paragraph explaining the proposed change and its user-visible impact.

## Motivation

Why are we doing this? What concrete user problem, standards gap, performance bottleneck, or maintainability issue does this address?

Include evidence where applicable (minimal reproducible query, benchmark numbers, W3C specification link, or community issue references).

## Public-Scope Check

Confirm that this RFC:

- [ ] Keeps the Apache-2.0 open-source core domain-neutral and self-contained.
- [ ] Does not depend on proprietary, closed-source, or private internal specifications.
- [ ] Does not introduce hard-coded secrets, local paths, or customer-specific identifiers.

## Guide-Level Explanation

Explain the proposal as if teaching an existing `rena` user or plugin author:

- New or changed concepts, CLI flags, HTTP endpoints, MCP tools, or RDF terms.
- End-to-end usage example(s) that can be copied and executed.
- Error handling and failure modes from the caller's perspective.

## Reference-Level Explanation

Provide sufficient technical detail for independent implementation and review:

- Exact API schemas, status codes, headers, RDF IRIs, or Rust trait/type signatures.
- Storage layout, wire format, or migration format changes (if any).
- Concurrency, memory bounds, and fail-closed security invariants.
- Interaction with existing features (W3C 1.1/1.2 modes, `--compat-fuseki`, RLS markings, backup/restore, `rena-wasm`).

## Drawbacks

Why should we *not* do this? Describe complexity, binary size, runtime overhead, ecosystem churn, or maintenance costs honestly.

## Rationale and Alternatives

- Why is this design superior to the main alternatives considered?
- What happens if we do nothing?

## Prior Art

Reference relevant standards (W3C, IETF, OpenAPI), academic literature, or similar systems (e.g., Jena/Fuseki, Oxigraph, QLever, Virtuoso, SQLite) and note intentional divergences.

## Compatibility, Deprecation, and Migration

- Is this change backwards compatible?
- If breaking, what is the deprecation period, `Sunset` header/release, and exact migration path for existing data and clients?

## Verification Plan

How will correctness, performance, and security be verified before closing the tracking issue?

- Unit / integration tests and negative security tests.
- W3C conformance suites affected (if any).
- Benchmark / memory regression checks (if hot paths are touched).

## Unresolved Questions

List open questions to settle during RFC discussion or implementation, and clearly note what is intentionally out of scope.
