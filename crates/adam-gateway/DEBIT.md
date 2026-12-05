# The debit

With `budget.treasury.debit` the gateway takes the balance down. ADR-0058, amended on 2026-12-03 (the owner's decision: the gateway debits).
After each metered answer, whole or streamed, on both surfaces, the gateway puts one batch on a bounded queue, and workers send it to adam-treasury's `recordRawUsage` through the same port. The answer never waits for it.

- **What.** Up to three raw events: `tokens.input` (the prompt less its cached tokens), `tokens.cached` and `tokens.output` (reasoning included), each with the dimension `model` (the catalogue id). A meter with no tokens is left out. By default cache writes count as input, as the collector's formula has it. The usage record carries the count apart (`cache_write_tokens`).
- **The cache-write meter.** With `budget.treasury.debit.cacheWriteMeter: true` a fourth meter, `tokens.cache_write`, carries the tokens the provider wrote to its cache. It is sent only for a call that wrote some, with the event id suffix `:cache_write`, and `tokens.input` is then the prompt less the cached and the written tokens (never below zero). The switch is off by default, and off the batches are exactly as above. A batch is all-or-nothing in adam-treasury: a meter its price book lacks refuses the whole call's debit, including the input and the output. So turn the switch on only after the book prices `tokens.cache_write` for every model it may meet, and after the book's new entry is in force. A debit already in the outbox keeps the meters it was built with.
- **Who.** The usage record's `account_id`, sent as `x-account-id` and `x-edge-sub` and as `owner` and `member`: the person for a call through the edge, and on the signed-agent path the person whose device signed the prompt, never the agent (ADR-0079).
- **Which currency, which price.** None is sent. adam-treasury rates each event by its price book and charges the account in the currency it chooses. A model or meter with no price in that currency is refused whole, and an event for it is never charged zero.
- **Once.** Each event id is the call's `event_id` and a meter suffix, so a send that is repeated is a replay and charges nothing twice.
- **Retries.** An unreachable adam-treasury, a timeout or a 5xx is retried with exponential backoff and jitter (`initialBackoffMs` to `maxBackoffMs`) for as long as it takes. A refusal that retrying does not change (a 4xx: an unpriced model, an unknown account, wrong headers) is logged with its rule, counted as `refused`, and goes to the outbox.
- **When adam-treasury is down for long.** The queue (`queueCapacity`, 10000 by default) fills. A new debit no longer fits: the gateway counts it as `llm_debit_total{outcome="spilled"}`, logs its `event_id`, and writes it to the outbox, due at once.
- **On a stop.** The gateway waits up to `flushSecs` for the queue. What is still queued then, and a debit a worker holds between two retries, goes to the outbox before the process exits (up to 5 seconds more). A crash still loses what the queue held at that moment. The usage log has it, and an operator can send it again, because adam-treasury takes an event once by its id.
- **What is not debited.** Only what the usage log meters. A provider error and a stream the provider cut are not (ADR-0058 decision 6); a stream the caller left is, because the provider billed it.
- **Calls in flight.** A debit lands after its call, so the balance check cannot see the cost of the calls a person still has running. `budget.maxInFlight` (ADR-AG-0004) caps those calls per person, and a call holds its slot until its debit is on the queue. The cap bounds what a person can spend before their debits land to the cost of that many calls. See the README, "The balance check".

## The outbox

ADR-AG-0003. A debit that leaves the queue without `recorded` or `replayed` waits in the gateway's own Redis, the response store's (`responses.store.redis`, ADR-AG-0001), and is sent again from there. Without that Redis, or with `debit.outbox.enabled: false`, there is no outbox, and such a debit is dropped as before.

- **What it holds.** The batch as it would be sent: the account, the member, the model, the token counts and the event ids, with why it waits and the refusal's rule. No prompt, no answer, no price.
- **Keys.** Under their own prefix (`debit.outbox.keyPrefix`, default `gw:debits:`), beside the store's `gw:responses:`. `gw:debits:<event_id>` holds an entry. The sorted set `gw:debits:due` has one member `<reason>:<event_id>` per entry, scored by the time of its next attempt. `gw:debits:<event_id>#claim` is a replica's claim. Each command names one key, so a Redis cluster works as one node does.
- **When it is sent.** A dropped or stopped debit is due at once. A refused one is due one hour later, then every six hours. Its rule is kept and logged on each attempt, so an operator sees why it waits: a price added to the book or an account opened lets the next attempt through.
- **Who sends it.** Every replica looks for due entries each second. It claims an entry with a key that expires after 60 seconds, so two replicas never send one entry at once, and a replica that dies mid-send frees it. It sends the batch once and deletes the entry on `recorded` or `replayed`. When adam-treasury does not answer, the entry moves to a later time with the queue's backoff.
- **Expiry.** An entry older than `debit.outbox.parkDays` (default 7) is deleted, counted as `llm_debit_total{outcome="expired"}` and logged with its `event_id`. That is the only way a debit is now given up. Each key also expires a day after that, so nothing outlives it if no replica runs.
- **When Redis is down too.** The debit is dropped as before: counted as `dropped`, logged with its `event_id`, and still in the usage log. The outbox never blocks or fails an answer.
- **The account purge.** `adam-gateway purge-account <account_id>` also deletes the account's entries, and counts them in the number it prints.

## Metrics

- `llm_debit_total{outcome}`: `recorded` and `replayed` (adam-treasury took it), `refused` (each refusal, from the queue or the outbox), `spilled` (written to the outbox), `expired` (given up after `parkDays`) and `dropped` (given up without the outbox: no outbox, or Redis down).
- `llm_debit_outbox{reason}`: the entries waiting, by `reason` (`dropped`, `refused`, `stopped`). Every replica reports the same numbers, so read it with `max`.
- `llm_debit_retries_total` and `llm_debit_pending`.

Alert on `expired` or `dropped` above zero, on `refused` above zero (a price or an account is missing), and on `pending` or `llm_debit_outbox` that stays high.

Before the first debit, adam-treasury needs a price book that prices every model and meter above in every currency it may charge. With `cacheWriteMeter` on, that includes `tokens.cache_write`.

Back to the [gateway's README](README.md).
