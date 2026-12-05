# The debit

With `budget.treasury.debit` the gateway takes the balance down. ADR-0058, amended on 2026-12-03 (the owner's decision: the gateway debits).
After each metered answer, whole or streamed, on both surfaces, the gateway puts one batch on a bounded queue, and workers send it to adam-treasury's `recordRawUsage` through the same port. The answer never waits for it.

- **What.** Up to three raw events: `tokens.input` (the prompt less its cached tokens), `tokens.cached` and `tokens.output` (reasoning included), each with the dimension `model` (the catalogue id). A meter with no tokens is left out. Cache writes count as input, as the collector's formula has it.
- **Who.** The usage record's `account_id`, sent as `x-account-id` and `x-edge-sub` and as `owner` and `member`: the person for a call through the edge, and on the signed-agent path the person whose device signed the prompt, never the agent (ADR-0079).
- **Which currency, which price.** None is sent. adam-treasury rates each event by its price book and charges the account in the currency it chooses. A model or meter with no price in that currency is refused whole, and an event for it is never charged zero.
- **Once.** Each event id is the call's `event_id` and a meter suffix, so a send that is repeated is a replay and charges nothing twice.
- **Retries.** An unreachable adam-treasury, a timeout or a 5xx is retried with exponential backoff and jitter (`initialBackoffMs` to `maxBackoffMs`) for as long as it takes. A refusal that retrying does not change (a 4xx: an unpriced model, wrong headers) is logged with its rule, counted as `refused` and dropped.
- **When adam-treasury is down for long.** The queue (`queueCapacity`, 10000 by default) fills and new debits are dropped, counted as `llm_debit_total{outcome="dropped"}` and logged with their `event_id`. Nothing is lost for good: each dropped or refused call is in the usage log, which the collector copies to OpenObserve and S3, and an operator can send it again, because adam-treasury takes an event once by its id. The queue is in memory: on a stop the gateway waits up to `flushSecs` for it, and a crash loses what it held (the same raw copy covers it).
- **What is not debited.** Only what the usage log meters. A provider error and a stream the provider cut are not (ADR-0058 decision 6); a stream the caller left is, because the provider billed it.
- **Calls in flight.** A debit lands after its call, so the balance check cannot see the cost of the calls a person still has running. `budget.maxInFlight` (ADR-AG-0004) caps those calls per person, and a call holds its slot until its debit is on the queue. The cap bounds what a person can spend before their debits land to the cost of that many calls. See the README, "The balance check".
- **Metrics.** `llm_debit_total{outcome=recorded|replayed|refused|dropped}`, `llm_debit_retries_total` and `llm_debit_pending`. Alert on `dropped` or `refused` above zero, and on `pending` that stays high.

Before the first debit, adam-treasury needs a price book that prices every model and meter above in every currency it may charge.

Back to the [gateway's README](README.md).
