# Working in adam-gateway

Before implementing or reviewing anything, read the decisions. The owner keeps them and cites them as plain numbers, never as links:

1. `ADR-AG-NNNN`: this repository's own ADRs.
2. `ADR-NNNN`: the earlier ADRs that still govern the gateway: 0015, 0053, 0056, 0058, 0068, 0069, 0070, 0077, 0078, 0079.

An accepted ADR outranks a ticket, a pull request description or a comment. If a ticket asks for something an ADR rules out,
say so instead of building it. [How we work](docs/how-we-work.md) is the method every pull request follows.

## Rules

- Load the `aa-ssdlc` skill before any change (`npx skills add vaam-apps/aa-ssdlc`). It holds the gates, the risk tiers and
  the documentation rules.
- Code follows the `aa-hexagonal` skill: one port per kind of work, a facade over its adapters, a testkit per port. Only the root calls builders. Load it before you add a port, an adapter or a root.
- Never change a wire or operational value: HTTP paths, header names, media types, CBOR layouts, config keys, metric, span and
  attribute names, error codes, Redis key formats, test vectors and golden files.
- Run `just check` before pushing, and before approving a pull request when CI can't run. CI calls `tools/ci/<job>.sh`; a new
  check goes into its script, never only into `.github/workflows/ci.yml`.
- The change record is the pull request description: fill `.github/pull_request_template.md`.
- This repository is public. No secret, price, margin, customer, market or internal hostname goes into it.
