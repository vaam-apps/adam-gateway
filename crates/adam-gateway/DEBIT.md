# The debit

With `budget.treasury.debit` the gateway takes the balance down. ADR-0058, amended on 2026-12-03 (the owner's decision: the gateway debits).
After each metered answer, whole or streamed, on both surfaces, the gateway puts one batch on a bounded queue, and workers send it to adam-treasury's `recordRawUsage` through the same port. The answer never waits for it.

- **What.** Up to three raw events: `tokens.input` (the prompt less its cached tokens), `tokens.cached` and `tokens.output` (reasoning included), each with the dimension `model` (the catalogue id). A meter with no tokens is left out. By default cache writes count as input, as the collector's formula has it. The usage record carries the count apart (`cache_write_tokens`).
- **A transcription** (`POST {openai}/audio/transcriptions`) is one raw event, `audio.seconds`: the audio's length in seconds, rounded up, at least one, with the dimension `model`, and the event id suffix `:seconds`. It has no token meter. The usage record has `operation` `transcription`, `audio_ms` and `billed_seconds`, and no text or audio; the reconciler reads `billed_seconds` and builds the same batch. The answer's `billing_id` is in `usage.billing_id` (`json`, `verbose_json`) or the `x-billing-id` header (`text`). A live dictation session (`GET {speech}/stream`) is the same meter in blocks: one event for each full minute of audio received, put on the queue as the minute completes, and one for the rest at the end, with the ids `<billing_id>:seconds:<n>` from 0; its usage record (it has `upstream_audio_ms`) debits nothing again, and the reconciler builds the same blocks from `billed_seconds`. See [speech to text](../../docs/speech.md).
- **A speech call** (`POST {openai}/audio/speech`) is one raw event, `tts.characters`: the Unicode scalar values of `input`, with the dimension `model`, and the event id suffix `:characters`. It has no token meter. The usage record has `operation` `speech`, `input_chars`, `audio_bytes` and `voice`, and no text or audio; the reconciler reads `input_chars` and builds the same batch. The audio's `billing_id` is the `x-billing-id` header. See [text to speech](../../docs/speech.md#text-to-speech).
- **The cache-write meter.** With `budget.treasury.debit.cacheWriteMeter: true` a fourth meter, `tokens.cache_write`, carries the tokens the provider wrote to its cache. It is sent only for a call that wrote some, with the event id suffix `:cache_write`, and `tokens.input` is then the prompt less the cached and the written tokens (never below zero). The switch is off by default, and off the batches are exactly as above. A batch is all-or-nothing in adam-treasury: a meter its price book lacks refuses the whole call's debit, including the input and the output. So turn the switch on only after the book prices `tokens.cache_write` for every model it may meet, and after the book's new entry is in force. A debit already in the outbox keeps the meters it was built with.
- **Who.** The usage record's `account_id`, sent as `x-account-id` and `x-edge-sub` and as `owner` and `member`: the person for a call through the edge, and on the signed-agent path the person whose device signed the prompt, never the agent (ADR-0079).
- **Which currency, which price.** None is sent. adam-treasury rates each event by its price book and charges the account in the currency it chooses. A model or meter with no price in that currency is refused whole, and an event for it is never charged zero.
- **Find what a call was billed.** The answer tells the caller the id its debit goes under, as `usage.billing_id`: the ledger's events are `<billing_id>:<meter>` (`<billing_id>:input`, `:cached`, `:cache_write`, `:output`). Its value is exactly the call's `event_id`, so it changes nothing of the debit, the outbox or the reconciler. The id is a UUID v7 written in Crockford base32, the ULID text form: 26 upper-case characters from `0123456789ABCDEFGHJKMNPQRSTVWXYZ`, the first one `0` to `7`, shorter on the wire than a UUID's 36 and sorting as text in the order the calls were made (it replaced the UUID v4 text of earlier versions on 2026-12-07). Nothing reads its format back: the outbox, the reconciler and the ledger take any printable id of up to 128 bytes, so a v4 id of an earlier call, in the outbox or in the archive, is still sent and replayed as it was. It is in the final usage of every metered and debited call, on all three front doors: the Responses object (a streamed answer carries it in its last event, `response.completed`, `response.incomplete` or `response.failed`, because a header would go out before the answer ends), the Chat Completions `usage` and the Messages `usage` of the last `message_delta`. A stored response keeps it, so `GET /responses/{id}` gives the same value, and so does a background response. A call that is not metered (a provider error, an answer with no usage count) or not debited (a usage sink that only logs, or a call that used no token) has no `billing_id`: the field is left out, never `null`. A Chat Completions stream has a usage chunk only when the caller sends `stream_options.include_usage`, and so only then a `billing_id`. The compact stream (`application/cbor-seq`) has a typed trailer with no such field.
- **Once.** Each event id is the call's `event_id` and a meter suffix, so a send that is repeated is a replay and charges nothing twice.
- **When.** `occurredAt` is the instant the call was metered, the price book in force then rates it. The usage record carries the same instant as its `occurred_at` attribute (RFC 3339, to the nanosecond), so the reconciler below sends the very same one (ADR-AG-0008).
- **Retries.** An unreachable adam-treasury, a timeout or a 5xx is retried with exponential backoff and jitter (`initialBackoffMs` to `maxBackoffMs`) for as long as it takes. A refusal that retrying does not change (a 4xx: an unpriced model, an unknown account, wrong headers) is logged with its rule, counted as `refused`, and goes to the outbox.
- **When adam-treasury is down for long.** The queue (`queueCapacity`, 10000 by default) fills. A new debit no longer fits: the gateway counts it as `llm_debit_total{outcome="spilled"}`, logs its `event_id`, and writes it to the outbox, due at once.
- **On a stop.** The gateway waits up to `flushSecs` for the queue. What is still queued then, and a debit a worker holds between two retries, goes to the outbox before the process exits (up to 5 seconds more). A crash still loses what the queue held at that moment. The usage log has it, and the reconciler below (or an operator) can send it again, because adam-treasury takes an event once by its id.
- **What is not debited.** Only what the usage log meters. A provider error and a stream the provider cut are not (ADR-0058 decision 6); a stream the caller left is, because the provider billed it.
- **Calls in flight.** A debit lands after its call, so the balance check cannot see the cost of the calls a person still has running. `budget.maxInFlight` (ADR-AG-0004) caps those calls per person, and a call holds its slot until its debit is on the queue. The cap bounds what a person can spend before their debits land to the cost of that many calls. See the README, "The balance check".
- **A shared project.** A call in a project is debited from the project's owner, with the person who made it as `member` and the project as the budget, so both limits of the project count it ([projects](../../docs/projects.md)).

## The outbox

ADR-AG-0003. A debit that leaves the queue without `recorded` or `replayed` waits in the gateway's own Redis, the response store's (`responses.store.redis`, ADR-AG-0001), and is sent again from there. Without that Redis, or with `debit.outbox.enabled: false`, there is no outbox, and such a debit is dropped as before.

- **What it holds.** The batch as it would be sent: the account, the member, the model, the token counts and the event ids, with why it waits and the refusal's rule. No prompt, no answer, no price.
- **Keys.** Under their own prefix (`debit.outbox.keyPrefix`, default `gw:debits:`), beside the store's `gw:responses:`. `gw:debits:<event_id>` holds an entry. The sorted set `gw:debits:due` has one member `<reason>:<event_id>` per entry, scored by the time of its next attempt. `gw:debits:<event_id>#claim` is a replica's claim. Each command names one key, so a Redis cluster works as one node does.
- **When it is sent.** A dropped or stopped debit is due at once. A refused one is due one hour later, then every six hours. Its rule is kept and logged on each attempt, so an operator sees why it waits: a price added to the book or an account opened lets the next attempt through.
- **Who sends it.** Every replica looks for due entries each second. It claims an entry with a key that expires after 60 seconds, so two replicas never send one entry at once, and a replica that dies mid-send frees it. It sends the batch once and deletes the entry on `recorded` or `replayed`. When adam-treasury does not answer, the entry moves to a later time with the queue's backoff.
- **Expiry.** An entry older than `debit.outbox.parkDays` (default 7) is deleted, counted as `llm_debit_total{outcome="expired"}` and logged with its `event_id`. That is the only way a debit is now given up. Each key also expires a day after that, so nothing outlives it if no replica runs.
- **When Redis is down too.** The debit is dropped as before: counted as `dropped`, logged with its `event_id`, and still in the usage log. The outbox never blocks or fails an answer.
- **The account purge.** `adam-gateway purge-account <account_id>` also deletes the account's entries, and counts them in the number it prints.

## The reconciler

ADR-AG-0008. The debit is at-least-once, and the outbox catches what leaves the queue unsent, but a crash, a full queue with no outbox or an expired entry can still lose one. `adam-gateway --config FILE reconcile` is the second witness: a job that compares by resending.

- **What it does.** It reads the collector's archive of the gateway's usage records in S3 (gzip OTLP JSON). For each usage record in its window it builds that call's debit batch with the function the live debit uses (`Batch::for_call`), so the meters, the event ids (`event_id` and the meter suffix) and the quantities cannot drift, with the record's own `occurred_at` as `occurredAt`. It sends the batch to adam-treasury's `recordRawUsage` as the live worker does (`x-account-id` and `x-edge-sub` of the paying person), one call per request, never mixing calls. adam-treasury takes an event once by its id and day: an event it has answers `replayed` and charges nothing, and one it lacks answers `accepted`, which means the live debit was lost and is now booked.
- **What it never does.** It never writes or deletes in S3 (the credential is read-only), never opens Redis or touches the outbox, and reads no provider key: the job needs only `reconcile`, `budget.treasury` and `telemetry` of the file.
- **What is metered.** The live path writes a usage record only for a 2xx answer with a usage count, and debits it unless it used nothing. A provider error and a stream the provider cut leave no record, so nothing is sent for them. The reconciler asks the same function: a record that builds no batch is skipped. The cache-write meter is `budget.treasury.debit.cacheWriteMeter`, read as the live debit reads it. The job refuses to start when the debit is off.
- **Its own idempotency key.** The job sends `recordRawUsage` with the key `adam-gateway:reconcile:{run UTC date}:{first event id}`, not the live debit's `adam-gateway:record-usage:{first event id}`. adam-treasury replays the stored first answer of a key for 24 hours, so a shared key could return the live call's `accepted` and read as a lost debit; the date keeps a second run within 24 hours from reading the first run's answer. The ledger still takes each event once by its id and day, so a different key never charges twice (ADR-AG-0008).
- **The window.** From `now - lookbackDays` to `now - settleMinutes`. Records younger than `settleMinutes` are left to the live debit (its queue, retries and a stop's flush). `lookbackDays` must be below `intakeWindowDays`: the age past which adam-treasury no longer takes an event in, set to adam-treasury's own (default 7). The job refuses to start (exit 78) when it is at or above it.
- **The archive's layout.** The collector's `awss3` exporter writes `{prefix}/{partition}/{filePrefix}logs_{id}.json.gz`, where `{partition}` is its `s3_partition_format` (default `year=%Y/month=%m/day=%d/hour=%H`, hourly; the exporter's own default adds `/minute=%M`, so set `partitionFormat` if yours keeps it) in its `s3_partition_timezone` (default `UTC`), taken when the object is written. The job lists the partition days from the window's start to now (`reconcile.s3.prefix`, `partitionFormat`, `partitionTimezone`, `filePrefix`), reads the objects named `logs_...`, and takes each object's `resourceLogs[].scopeLogs[].logRecords[]`. Set the exporter's `s3_partition_timezone` to `UTC` and keep a date directory first in the format. It reads only a record's attributes, never its body, and it skips every log record that is not a usage record.
- **Older records.** A record written before `occurred_at` existed has no such attribute, so the job falls back to the log record's time. That time is taken a moment after the debit's, so it is not the same instant to the nanosecond, and adam-treasury's once-only is by event id and UTC day: a fallback time within 10 seconds of a UTC midnight could fall on the other day. The job skips such a record and counts it as `ambiguous`; any other old record is sent with its log time as `occurredAt`.
- **Settings** (`reconcile`, all in the example file): `lookbackDays` (3), `settleMinutes` (120), `intakeWindowDays` (7) and `s3` with `endpoint`, `region`, `bucket`, `prefix`, `partitionFormat`, `partitionTimezone`, `filePrefix`, `pathStyle`, `timeoutSecs` and the read-only credential `accessKeyId` and `secretAccessKey`, each `{ file: PATH }` or `{ env: NAME }`.
- **Report.** `llm_reconcile_total{outcome}` counts events by `replayed`, `accepted` and `refused`; a one-shot job has nothing to scrape, so it leaves through the OTLP pipeline when the job ends, and the end-of-run log line `reconcile finished` carries the totals. Each `accepted` event has its own warning line with its `event_id`. No prompt text is ever logged.
- **Exit codes.** `0`: nothing failed (events it accepted are logged, not failures). `1`: a batch was refused, adam-treasury did not answer a batch after its tries, or a read of S3 failed. `2`: wrong arguments. `78`: the settings are refused.

A daily CronJob, with the gateway's own image and file (the names are placeholders):

```yaml
apiVersion: batch/v1
kind: CronJob
metadata:
  name: adam-gateway-reconcile
spec:
  schedule: "17 3 * * *"
  concurrencyPolicy: Forbid
  jobTemplate:
    spec:
      backoffLimit: 0
      template:
        spec:
          restartPolicy: Never
          containers:
            - name: reconcile
              image: ghcr.io/vaam-apps/adam-gateway:X.Y.Z   # the version the gateway runs
              args: ["--config", "/etc/adam-gateway/config.yaml", "reconcile"]
              env:
                - name: RECONCILE_S3_ACCESS_KEY_ID
                  valueFrom: { secretKeyRef: { name: adam-gateway-reconcile-s3, key: accessKeyId } }
                - name: RECONCILE_S3_SECRET_ACCESS_KEY
                  valueFrom: { secretKeyRef: { name: adam-gateway-reconcile-s3, key: secretAccessKey } }
              volumeMounts:
                - { name: config, mountPath: /etc/adam-gateway, readOnly: true }
          volumes:
            - name: config
              configMap: { name: adam-gateway-config }
```

The job needs a NetworkPolicy that lets it reach adam-treasury (8080) and the object store. It serves no port.

## Metrics

- `llm_debit_total{outcome}`: `recorded` and `replayed` (adam-treasury took it), `refused` (each refusal, from the queue or the outbox), `spilled` (written to the outbox), `expired` (given up after `parkDays`) and `dropped` (given up without the outbox: no outbox, or Redis down).
- `llm_debit_outbox{reason}`: the entries waiting, by `reason` (`dropped`, `refused`, `stopped`). Every replica reports the same numbers, so read it with `max`.
- `llm_debit_retries_total` and `llm_debit_pending`.
- `llm_reconcile_total{outcome}`: from the reconciler, events by `replayed` (adam-treasury had them), `accepted` (it had not: a lost debit, now booked) and `refused`.

Alert on `expired` or `dropped` above zero, on `llm_reconcile_total{outcome="accepted"}` above zero (the live debit lost one), on a reconcile job that exits non-zero, on `refused` above zero (a price or an account is missing), and on `pending` or `llm_debit_outbox` that stays high.

Before the first debit, adam-treasury needs a price book that prices every model and meter above in every currency it may charge. With `cacheWriteMeter` on, that includes `tokens.cache_write`.

Back to the [gateway's README](README.md).
