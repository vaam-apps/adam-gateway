# adam-billing

The port to adam-treasury (ADR-0052). The gateway keeps no ledger: the balance of a paying account, its credits, its debt
and the once-only booking of a payment or a refund are
[adam-treasury](https://github.com/vaam-apps/adam-treasury)'s (its own service; the SDK is pinned by revision). This crate is the only place that
knows how to ask it.

| Item | What it is |
|---|---|
| `Billing` | The port: `balance`, `credits`, `usage_days` (reads, as a person or as the service), `allowed` (`getAllowed`, with a currency or with none, when adam-treasury chooses it: `Allowed::Yes` or `Allowed::Refused(check)`; an owner with no account asked with no currency is `Refused("unknown_account")`; an answer whose `allowed` and `refused` disagree is a `BadValue`), `open_account`, `settle_payment`, `settle_refund` (writes, as the service); and the budget of a shared project, which its owner pays: `set_budget` (the owner's terms, once by revision), `budget_allowed` (may this member spend now) and `budget_usage` (a month's spend per member). Amounts are micro-units of the configured currency, `i64`, never floats |
| `Treasury` | The adapter over `adam-treasury-sdk`, pinned by its git revision in the workspace's `Cargo.toml`. One fresh idempotency key per write; every call bounded by `Settings::timeout` (10 s); a person's token or headers never touch the shared client |
| `Settings` | `url`, `currencies` (the ones offered, default `USD`), `label` (`main`), `timeout` (default 10 s; a service sets it from its file's `billing.timeoutSecs`, 1 to 120, through `timeout_from_secs`) |
| `Stamp` | The person a call is for: `owner` and `subject`, sent as `x-account-id` and `x-edge-sub` (`OWNER_HEADER`, `SUBJECT_HEADER`) to an adam-treasury in its headers mode (`auth.mode: headers`, adam-treasury ADR 0016), which refuses an `owner` or `member` argument that differs from them. `Stamp::person(sub)` sets both to the person's `sub` |
| `Caller` | Whose authority a call carries: `Service` (the service itself: no token and no stamp; a headers-mode adam-treasury reads no header for an operator's procedure and its NetworkPolicy names the callers), `Person { token, stamp }` (a person's token, passed through, and their stamp: either mode of adam-treasury accepts it), or `Edge(stamp)` (the stamp and no token, for a headers-mode adam-treasury). `start_top_up` takes a `Stamp` too: it sends the stamp of the person whose order it is, and no token |
| `FakeBilling` | An in-memory `Billing` for tests: books once by id, records every call with the token and the stamp that carried it, can be taken down or made to fail with a class. `allowed` answers what `set_allowed` set, and refuses an owner with none on the `balance` check, as adam-treasury does. Its state is behind `tokio::sync` locks (ADR-0056), so what reads or sets it (`calls`, `paid`, `set_balance`, `on_top_up`, ...) is `async`; the currencies it offers are fixed at construction (`FakeBilling::new().offering(&["XAF"])`), and a `TopUpHook` takes a `TopUpRequest` and returns a future |
| `BillingError`, `ErrorClass` | `Rejected { class, rule }` is a refusal that names its rule (`unknown_currency`, `unknown_account`): `rule()` is a fixed word taken from the start of adam-treasury's message, safe to log, and nothing else of the text is kept (ADR-0063). Classes: `Unavailable` (retry), `Refused` (a token or a stamp adam-treasury does not accept: a deployment fault), `Invalid`, `Conflict` (a payment that differs from what adam-treasury expects, a reversal over its cap) and `NotSettled` (the payment is not paid yet) |

**An account is opened by the call that needs it, never in advance** (ADR-0063): a top-up or a grant calls `open_account` first (once-only by its id); `balance`, `credits`, `usage_days` read zero for a currency with no account and open nothing. `FakeBilling::start_top_up` refuses an owner with no open account (`unknown_account`), as adam-treasury does.

What it does **not** do: apply a rule of money. Whether a payment may credit, what a refund may take back, the draw order and the
debt are adam-treasury's SQL. A question adam-treasury cannot answer (the monthly allowance, a history of spend, a read-only
operator role) is a gap listed in ADR-0052, and the
caller answers a typed 503 or shows what it has, never an invented number.

## Tests

`tests/adam-treasury.rs` runs the adapter against a stand-in of adam-treasury's HTTP surface: canned JSON in the shapes of its
CrateStack schema at the pinned revision. It checks the token and the owner the adapter sends, a key on every write and every class of
failure. It checks that a person's token stays off the service's client. A stamp goes with a person's token and with a top-up,
never with a call no person started. It also covers the headers mode with no token and no currency, an
owner adam-treasury has never seen read as zero, and the timeout. Run `cargo test -p adam-billing`: no database, no
network.

The stand-in is written here, not by adam-treasury: that the real service answers as it does is proven by its own end-to-end suite
(`e2e/sdk.rs` runs the same SDK against `adam-treasury serve`) and **not yet by this repository against a deployed adam-treasury**.
