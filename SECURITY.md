# Security Policy

Thank you for helping keep **rena** (`xdwt-ai/rena`) and its users safe. Organization-wide security guidance is also published in [`xdwt-ai/.github`](https://github.com/xdwt-ai/.github).

## Supported Versions

Security patches are provided for the latest minor release line of `rena`:

| Version | Supported |
| --- | --- |
| `0.13.x` (upcoming) | Yes |
| `0.12.x` | Security fixes as needed |
| `< 0.12.0` | No (please upgrade) |

## Reporting a Vulnerability

**Please do not disclose security vulnerabilities in public GitHub issues, discussions, or pull requests.**

Instead, please report them privately via either channel:

1. **GitHub Private Vulnerability Reporting** (preferred): use the **Security → Report a vulnerability** button on the `xdwt-ai/rena` repository.
2. **Email**: send a report to `support@xingdongweitu.com` with the subject prefix `[SECURITY][rena]`.

Please include:

- Affected version / commit SHA and deployment configuration (e.g. CLI flags, `--compat-fuseki`, auth/ACL setup, TLS);
- A minimal proof of concept or reproduction steps (sample RDF/SPARQL/HTTP request);
- Potential impact (e.g. auth bypass, SSRF, DoS, memory safety, data leakage);
- Any suggested remediation, if known.

## Response Targets

- **Acknowledgement**: within 3 business days.
- **Initial triage & severity assessment**: within 7 business days.
- **Coordinated fix & advisory**: timeline depends on complexity and severity; we will coordinate public disclosure after a patched release and container image (`quay.io/xingdongweitu/rena`) are available.

## Scope Notes

- Hardening controls relevant to reviewers include: fail-closed Argon2id Basic Auth + dataset ACLs, `SERVICE` federation SSRF host allowlists (`--service-allowed-host`), outbound action webhook host allowlists (`--action-webhook-allowed-host`), MCP DNS-rebinding Host allowlists (`--mcp-allowed-hosts`), query memory/timeout budgets, and mandatory row-level security markings.
- Reports against third-party dependencies should note whether the vulnerable code path is reachable in `rena`'s default build (`Cargo.lock`).
