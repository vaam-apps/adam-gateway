# ADR-AG-NNNN: A provider can cap its calls in flight and answers 429 `model_busy` past it

Status: Proposed. The number is the owner's to assign; this repository holds no ADR files (they live in `adr/adam-gateway/`,
kept by the maintainers, see `docs/how-we-work.md`). It waits for acceptance.

## Context

A self-hosted model server (llama.cpp) runs a few requests at once, 3 in the case that raised this, and queues the next ones
itself. The gateway waits for the upstream's headers with a long read timeout, so a caller whose request sits in that queue sees
nothing for minutes. The only cap the gateway has is per person (`budget.maxInFlight`, ADR-AG-0004, 4 calls); none is per
provider, so several people together fill the server and the rest wait blind.

The owner decided (2026-12-14) what "the GPU is busy" looks like: when a model's upstream slots are full, the gateway answers
HTTP 429 with `Retry-After`, and the agent engine waits as told and retries.

## Decision

1. A provider may set `maxConcurrent` (1 to 10000). Absent, the provider has no cap and nothing changes. It is for a text
   provider only and needs `limits`: the count is kept in the Redis of the rate limits.
2. The count uses the leases of ADR-AG-0004: a sorted set per provider, `<limits.redis.keyPrefix>provider-inflight:{<provider id>}`,
   each call a member with a 60-second lease its replica renews while the call runs. Every replica that shares the Redis shares
   the count. The key is new; no existing key format changes.
3. A call past the cap is a `429` at once, before adam-treasury and the provider are asked. `error.type` is `rate_limit_error`
   and `error.code` is `model_busy`. `Retry-After` is `providers[].busyRetryAfterSecs` (default 5, at least 1). The code differs
   from the person's cap (`too_many_in_flight`, `Retry-After: 1`) and from a rate limit (`rate_limit_exceeded`), so a caller
   tells "the model is busy" from "you are over a limit". The gateway sets no `RateLimit` header on any refusal, so this one
   sets none.
4. The slot is held with the person's slot and given back with it: when the usage event is on the debit queue, or when the call
   ends without one (provider error, cut stream, caller that left, stopped background response).
5. The check runs after the rate limit and the person's cap and before the balance check. A refused call gives back what it took.
6. A Redis that does not answer refuses the call `503` `rate_limit_unavailable` (fail closed), as the person's cap does.

## Consequences

- A caller learns at once that the model is busy and when to try again, instead of waiting in the server's queue. A caller that
  does not read 429 as "busy" sees an error where it saw a slow answer.
- `maxConcurrent` must be set to what the server runs at once (3 for a llama.cpp server with 3 slots). Set higher, the server
  queues again; set lower, capacity is wasted. The gateway does not read the server's own slot count.
- `Retry-After` is a fixed guess, not a measure of when a slot frees: that cannot be foretold. A caller that backs off further is
  free to.
- A cap per model, not per provider, is not built: models that share a server share its slots, which is the point.
- Speech providers are not capped by this decision.
