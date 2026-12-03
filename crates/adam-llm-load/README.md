# adam-llm-load

The load test of the model gateway's compact stream. It runs the runs A to H of the
load study against the real gateway binary and a stub
upstream. It is a tool, not a service.

**What it measures.** The compact answer stream (L1) of the gateway as built today. It does not measure slices 1 and 2
of the study, a model, or a real provider.

## How it works

One process, the rig, holds four parts. The gateway runs as a separate child process, so its CPU and memory are its own.

| Part | What it does |
|---|---|
| Stub (`stub.rs`) | Answers `POST /v1/responses` with the Responses SSE events of a made-up answer: tokens a second, answer length, an optional pause, a share of failed or cut answers. Every event is built once at start. |
| Clients (`clients.rs`) | Hold N streams at once. A stream that ends starts the next one. Each checks what it reads: one header, the text in order, one trailer for a compact stream; `response.completed` for SSE. |
| OTLP receiver (`otlp.rs`) | The gateway exports its metrics to it. It keeps `llm_flush_delay_seconds`, `llm_flush_late_total` and `llm_streams_active` from each export, and counts the usage records. |
| Sampler (`procfs.rs`) | Reads the gateway's CPU, resident memory and open descriptors from `/proc` once a second. |

The rig writes the gateway's config file (`identity.mode: open`, the stub as the provider, the receiver as the OTLP
endpoint). It reads no environment variable. The one it sets is the OpenTelemetry SDK's own
`OTEL_METRIC_EXPORT_INTERVAL` on the gateway child, so metrics arrive every 10 s and not every minute.

## Run it

```sh
cargo build --release --locked -p adam-gateway -p adam-llm-load
ulimit -n 100000        # 3 descriptors a stream plus 1,000; the rig refuses to start below that
tools/llm-load/run.sh A --repeats 3 --gateway-cpus 0-5 --rig-cpus 6-7
```

`tools/llm-load/run.sh` holds the table of runs. The workflow `llm-load.yml` runs it by hand on a self-hosted runner.
One run alone:

```sh
target/release/adam-llm-load run --gateway target/release/adam-gateway --label A --streams 1000 --hold 300
```

Flags of `run`: `--streams`, `--hold`, `--mode compact|sse`, `--tokens`, `--tps`, `--pause`, `--fail-pct`,
`--close-pct`, `--leave-pct` (this share of clients drops its stream in the middle of the hold, then starts another),
`--drain`, `--steps A,B,C` with `--step-secs` (run C), `--ramp-per-sec`, `--gateway-cpus`, `--export-secs`,
`--base-port`, `--out FILE.json`. `summary FILE.json...` prints a Markdown table, the median of each figure over the
repeats.

## What a run checks

For exactly 1,000 and 10,000 streams, the study's targets: CPU at most 0.45 and 4.5 cores; peak RSS at most 100 MB and
1.0 GB; p99 flush delay at most 10 ms and 25 ms; no stream errors; no dropped deadline (`llm_flush_late_total` does not
grow). With `--drain`: the clients stop and their HTTP clients are dropped, which closes every keep-alive connection
(`clients::stop_and_release`); the stub then closes its side (`Stub::close_connections`). After 20 s the gateway's RSS
is within 20 % of its idle value and `llm_streams_active` is 0. The report's `drain` object also holds
`gateway_fds_after`: a low number proves the connections are closed, so an RSS that stays high is the gateway's own
memory (allocator retention or a leak), not open sockets. The exit code is 1 when a check fails.

## Limits of the figures

- The p99 is the upper bound of the histogram bucket that holds it (the gateway's buckets are 0, 1, 2.5, 5, 10, 25, 50,
  100, 250, 500 ms and 1 s), so it is exact for the 10 ms and 25 ms targets and coarse elsewhere.
- The metrics window is from the last export before the first hold to the first export after the last one. Exports come
  every `--export-secs`, so the window is that exact to within one interval.
- CPU is `utime + stime` of the gateway process over the hold, at 100 ticks a second.
- The rig, the stub and the gateway share the machine. Pin them (`--gateway-cpus`, and `taskset` on the rig) or the
  figures include their contention. A shared pool also adds the other jobs' load.
- Run C has no pass target: it steps the streams up and reports the step at which more than 1 % of streams fail or fewer
  than 98 % of the streams open, and the gateway's CPU, RSS and descriptors at each step.
- The stub's port range: each 20,000 streams get another stub port and another loopback address for the clients
  (`127.0.0.2`, ...), so the 28,000-port limit of one address is not what stops a run.
