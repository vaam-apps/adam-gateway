# Background responses and cancel

`POST {openai}/responses` with `background: true` starts a response and answers at once (ADR-AG-0001, decisions 7 and 8). The caller then
reads it, follows it as a stream, or cancels it. It needs `responses.store`. Without one, the answer is `400` `background_requires_store`.

- **Create.** The gateway stores the response as `queued`, answers `200` with that object, and runs the call in a task on the replica that
  received it. The task runs the same way for every upstream, whatever the wire: the gateway streams the upstream to its end, so a
  Responses upstream's own background mode is never used. The call is metered as any create is (one usage event, operation `responses`), and its final object has `usage.billing_id` as a create's answer has ([DEBIT.md](../crates/adam-gateway/DEBIT.md)).
- **Retrieve.** `GET {openai}/responses/{id}` returns the stored state: `queued`, `in_progress`, then `completed`, `failed`,
  `incomplete` or `cancelled`.
- **Follow.** `GET {openai}/responses/{id}?stream=true&starting_after=N` sends the events of the response as SSE, starting with the
  event after sequence number `N` (all of them without `starting_after`), and follows the response until it ends. A response that is not
  a background one has no event log: `400` `stream_not_supported`.
- **Cancel.** `POST {openai}/responses/{id}/cancel` sets a flag in the store and waits a few seconds for the task to stop. The task
  looks at the flag every second and after each chunk (at most every 50 ms). It then drops the upstream stream and writes `cancelled`.
  The tokens used before the cancel are metered. The cancel call itself is not metered.
  - A response that already finished is returned unchanged.
  - A response that is not a background one is `400` `not_background`.
  - Another account's id is `404` `response_not_found`, as for every read.
- **A stop.** When a replica stops (a rollout, a scale-down), it first stops taking calls. Then it gives the running tasks
  `responses.background.drainOnStop` to end. It stops the ones still running as a cancel does: it drops the upstream stream, so the
  tokens used so far are metered, and writes `failed` with `error.code` `server_error` at once. Then the debits are flushed, and
  what is left goes to the debit outbox, for up to 5 seconds more. Keep `drainOnStop` plus `budget.debit.flushSecs` plus 5 seconds
  under the pod's termination grace period (30 seconds unless the chart sets one).
- **A task that died.** The task writes a heartbeat every second. A reader that finds a heartbeat older than
  `responses.background.staleAfter` sees the response as `failed` with `error.code` `server_error`, and writes that state, so the answer
  does not change after that.
- **Capacity.** `responses.background.maxRunning` bounds the tasks of one replica. Above it, a create is `429` `background_capacity`.
- **The WebSocket mode** still refuses `background: true` with the `background_not_supported` event.

## What is stored

Every key sits under the account's prefix and has the retention TTL, like the rest of the store (see [stored responses](response-store.md)).
Next to the response `{prefix}{account}:{id}` there are three more keys: `…#events` (the event log), `…#beat` (the heartbeat) and
`…#cancel` (the flag). The event log keeps the first `responses.background.maxEvents` events. Past the cap it drops only the deltas
(`….delta`). It keeps up to 1,000 other events: each output item's `added` and `done` events, whose `done` carries the item's whole
text. The final event is always kept. A replay past the cap misses some deltas, but still shows each item whole and how the response
ended.

## Settings

`responses.background`, all keys optional (the values are the defaults):

| Key | Default | Range | Meaning |
|---|---|---|---|
| `maxRunning` | `64` | 1 to 10000 | Tasks at once on one replica. |
| `staleAfter` | `30s` | 3s to 1h | The age of a heartbeat after which the response reads as `failed`. |
| `drainOnStop` | `5s` | 0s to 10m | On a stop, how long running tasks get to end before they are stopped and written `failed`. |
| `maxEvents` | `5000` | 10 to 1000000 | The first events kept per response. Past it, only the deltas are dropped. |

## Limits

The task lives in one process and is not resumed elsewhere. If that replica stops, a response that does not end within `drainOnStop`
fails at once. If it crashes, its responses fail after `staleAfter`.
