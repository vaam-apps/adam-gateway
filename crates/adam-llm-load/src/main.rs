//! `adam-llm-load run`: one run of the study's table (A to H) against the real gateway binary.
//!
//! ```text
//! adam-llm-load run --gateway PATH [--label A] [--streams 1000] [--hold 300] [--mode compact|sse]
//!                      [--tokens 500] [--tps 40] [--pause 0] [--leave-pct 0] [--drain]
//!                      [--steps 5000,10000,...] [--step-secs 30] [--ramp-per-sec 1000]
//!                      [--gateway-cpus 0-5] [--export-secs 10] [--base-port 13000] [--out FILE.json]
//! ```
//!
//! It starts the stub, an OTLP receiver and the gateway (a child process, with its own generated config file),
//! raises the streams to the target, holds them, reads the gateway's CPU, RSS and descriptors from `/proc` once
//! a second and its metrics from the receiver, then optionally drains and checks the memory came back. It prints a
//! Markdown table and one JSON object, and exits 1 when a pass target of the study is missed.
//! It measures the compact stream (L1) of the gateway as built today, not slices 1 and 2 of the study.
//! It reads no environment variable of its own; the only one it sets is the OpenTelemetry SDK's own
//! `OTEL_METRIC_EXPORT_INTERVAL` on the gateway child, so the metrics arrive every few seconds and not every minute.

use std::net::{IpAddr, Ipv4Addr};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use adam_llm_load::clients::{Client, Control, Mode, Stats, stop_and_release};
use adam_llm_load::flags::Flags;
use adam_llm_load::otlp::{Receiver, Snapshot};
use adam_llm_load::procfs;
use adam_llm_load::report::{Histogram, targets_for, within_twenty_percent};
use adam_llm_load::stub::{Stub, StubConfig, answer_text};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::watch;

/// A window of the run: what the gateway and the clients did in it.
struct Window {
    secs: f64,
    cores: f64,
    rss_peak: u64,
    fds_peak: u64,
    started: u64,
    whole: u64,
    failed: u64,
    left: u64,
    inflight_end: i64,
}

impl Window {
    fn json(&self) -> Value {
        json!({"secs": round(self.secs), "cores": round(self.cores), "rss_peak_mb": self.rss_peak / 1_000_000,
            "fds_peak": self.fds_peak, "streams_started": self.started, "streams_whole": self.whole,
            "streams_failed": self.failed, "streams_left": self.left, "inflight_at_end": self.inflight_end})
    }
}

fn round(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn counters(stats: &Stats) -> (u64, u64, u64, u64) {
    (
        stats.started.load(Ordering::Relaxed),
        stats.whole.load(Ordering::Relaxed),
        stats.failed.load(Ordering::Relaxed),
        stats.left.load(Ordering::Relaxed),
    )
}

/// Move the target up to `to` at `per_sec` streams a second.
async fn ramp(tx: &watch::Sender<Control>, to: usize, per_sec: usize) {
    let each_tick = (per_sec / 10).max(1);
    while tx.borrow().target < to {
        tx.send_modify(|c| c.target = (c.target + each_tick).min(to));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until 98 % of `target` streams are open, or give up.
async fn settle(stats: &Stats, target: usize, limit: Duration) -> bool {
    let need = (target as f64 * 0.98) as i64;
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if stats.inflight.load(Ordering::Relaxed) >= need {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

/// Hold for `secs`, reading the gateway once a second. A leave event goes out at `leave_at` seconds.
async fn hold(
    pid: u32,
    secs: u64,
    stats: &Stats,
    tx: &watch::Sender<Control>,
    leave_at: Option<u64>,
) -> Result<Window> {
    let r0 = procfs::read(pid).ok_or_else(|| anyhow!("the gateway is not running"))?;
    let (s0, w0, f0, l0) = counters(stats);
    let start = Instant::now();
    let (mut rss_peak, mut fds_peak) = (r0.rss_bytes, r0.fds);
    for second in 1..=secs {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if leave_at == Some(second) {
            tx.send_modify(|c| c.leave_epoch += 1);
        }
        let r = procfs::read(pid).ok_or_else(|| anyhow!("the gateway exited during the hold"))?;
        rss_peak = rss_peak.max(r.rss_bytes);
        fds_peak = fds_peak.max(r.fds);
    }
    let r1 = procfs::read(pid).ok_or_else(|| anyhow!("the gateway exited during the hold"))?;
    let elapsed = start.elapsed().as_secs_f64();
    let (s1, w1, f1, l1) = counters(stats);
    Ok(Window {
        secs: elapsed,
        cores: (r1.cpu_seconds - r0.cpu_seconds) / elapsed,
        rss_peak,
        fds_peak,
        started: s1 - s0,
        whole: w1 - w0,
        failed: f1 - f0,
        left: l1 - l0,
        inflight_end: stats.inflight.load(Ordering::Relaxed),
    })
}

fn config_file(gateway_port: u16, otlp_port: u16, stub_ports: &[u16], read_timeout: u64) -> Value {
    let providers: Vec<Value> = stub_ports
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({"id": format!("stub{i}"), "baseUrl": format!("http://127.0.0.1:{p}/v1"),
                "wires": ["responses"], "readTimeoutSecs": read_timeout})
        })
        .collect();
    let models: Vec<Value> = (0..stub_ports.len())
        .map(|i| {
            json!({"id": format!("stub-model-{i}"), "provider": format!("stub{i}"), "providerModel": "stub",
                "contextLength": 100_000, "maxCompletionTokens": 65_536,
                "displayPricing": {"inputNanoPerMillion": 1, "cachedInputNanoPerMillion": 1, "outputNanoPerMillion": 1}})
        })
        .collect();
    json!({"listen": {"host": "127.0.0.1", "port": gateway_port},
        "identity": {"mode": "open"}, "budget": {"mode": "off"}, "usage": {"sink": "otel"},
        "telemetry": {"logFormat": "json", "logFilter": "warn", "otlpEndpoint": format!("http://127.0.0.1:{otlp_port}")},
        "providers": providers, "models": models})
}

fn verdict(checks: &mut Vec<Value>, name: &str, pass: bool, detail: String) {
    checks.push(json!({"check": name, "pass": pass, "detail": detail}));
}

async fn run(f: Flags) -> Result<bool> {
    let gateway: String = f
        .text("gateway")
        .context("--gateway PATH is required")?
        .to_owned();
    let label: String = f.get("label", "run".to_owned()).map_err(|e| anyhow!(e))?;
    let steps: Vec<usize> = match f.text("steps") {
        Some(list) => list
            .split(',')
            .map(|s| s.trim().parse().map_err(|_| anyhow!("--steps: {s:?}")))
            .collect::<Result<_>>()?,
        None => vec![f.get("streams", 1000usize).map_err(|e| anyhow!(e))?],
    };
    let max_streams = *steps.iter().max().context("no steps")?;
    let hold_secs: u64 = f
        .get(
            if steps.len() > 1 { "step-secs" } else { "hold" },
            if steps.len() > 1 { 30 } else { 300 },
        )
        .map_err(|e| anyhow!(e))?;
    let mode = match f.text("mode").unwrap_or("compact") {
        "compact" => Mode::Compact,
        "sse" => Mode::Sse,
        other => bail!("--mode {other:?}: compact or sse"),
    };
    let tokens: usize = f.get("tokens", 500).map_err(|e| anyhow!(e))?;
    let tps: f64 = f.get("tps", 40.0).map_err(|e| anyhow!(e))?;
    let pause: u64 = f.get("pause", 0).map_err(|e| anyhow!(e))?;
    let leave_pct: usize = f.get("leave-pct", 0).map_err(|e| anyhow!(e))?;
    let ramp_per_sec: usize = f.get("ramp-per-sec", 1000).map_err(|e| anyhow!(e))?;
    let export_secs: u64 = f.get("export-secs", 10).map_err(|e| anyhow!(e))?;
    let base: u16 = f.get("base-port", 13_000).map_err(|e| anyhow!(e))?;
    let drain = f.on("drain");

    // Two descriptors a stream in the gateway, one in the rig for each client and one in the stub.
    let need = 3 * max_streams as u64 + 1_000;
    match procfs::own_nofile_soft() {
        Some(have) if have < need => bail!(
            "the open-file limit is {have}; {max_streams} streams need {need}: raise it (ulimit -n) before the run"
        ),
        _ => {}
    }

    // Parts: stub on enough ports for the ephemeral port range, an OTLP receiver, the gateway.
    let stub_count = max_streams.div_ceil(20_000).max(1);
    let stub_ports: Vec<u16> = (0..stub_count).map(|i| base + 10 + i as u16).collect();
    let stub = Stub::new(StubConfig {
        tokens,
        tps,
        pause_secs: pause,
        fail_pct: f.get("fail-pct", 0).map_err(|e| anyhow!(e))?,
        close_pct: f.get("close-pct", 0).map_err(|e| anyhow!(e))?,
    });
    for port in &stub_ports {
        let listener = TcpListener::bind(("127.0.0.1", *port))
            .await
            .context("binding a stub port")?;
        tokio::spawn(Arc::clone(&stub).serve(listener));
    }
    let receiver = Receiver::new();
    tokio::spawn(
        Arc::clone(&receiver).serve(
            TcpListener::bind(("127.0.0.1", base + 1))
                .await
                .context("binding the OTLP port")?,
        ),
    );

    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("config.yaml");
    tokio::fs::write(
        &config_path,
        config_file(base, base + 1, &stub_ports, 120).to_string(),
    )
    .await?;
    let log = std::fs::File::create(dir.path().join("gateway.log"))?;
    let mut command = match f.text("gateway-cpus") {
        Some(cpus) => {
            let mut c = Command::new("taskset");
            c.args(["-c", cpus, &gateway]);
            c
        }
        None => Command::new(&gateway),
    };
    command.arg("--config").arg(&config_path);
    for var in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ] {
        command.env_remove(var);
    }
    command
        .env(
            "OTEL_METRIC_EXPORT_INTERVAL",
            (export_secs * 1000).to_string(),
        )
        .stdout(Stdio::null())
        .stderr(log)
        .kill_on_drop(true);
    let mut child = command.spawn().context("starting the gateway")?;
    let pid = child.id().context("the gateway has no pid")?;

    let base_url = format!("http://127.0.0.1:{base}");
    let probe = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..120 {
        if let Ok(Some(status)) = child.try_wait() {
            bail!(
                "the gateway exited at start ({status}); log: {}",
                tail(dir.path())
            );
        }
        if probe
            .get(format!("{base_url}/readyz"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !ready {
        bail!(
            "the gateway was not ready in 30 s; log: {}",
            tail(dir.path())
        );
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let rss_before = procfs::read(pid)
        .context("reading the idle gateway")?
        .rss_bytes;

    // Clients: one HTTP client per loopback address, so the 28,000-port limit of one address is not the limit.
    let addresses = max_streams.div_ceil(20_000).max(1);
    let mut https: Vec<reqwest::Client> = (0..addresses)
        .map(|i| {
            let mut b = reqwest::Client::builder().http1_only();
            if addresses > 1 {
                b = b.local_address(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2 + i as u8)));
            }
            b.build().map_err(|_| anyhow!("building an HTTP client"))
        })
        .collect::<Result<_>>()?;
    let stats = Arc::new(Stats::default());
    let (tx, rx) = watch::channel(Control::default());
    let expected = Arc::new(answer_text(tokens));
    for index in 0..max_streams {
        let client = Client {
            index,
            http: https[index % addresses].clone(),
            url: format!("{base_url}/openai/v1/responses"),
            model: format!("stub-model-{}", index % stub_count),
            mode,
            tokens,
            expected: Arc::clone(&expected),
            leaver: index % 100 < leave_pct,
        };
        tokio::spawn(client.run(Arc::clone(&stats), rx.clone()));
    }

    // The steps: ramp, wait for the streams to be open, hold.
    let mut checks: Vec<Value> = Vec::new();
    let mut windows: Vec<Value> = Vec::new();
    let mut first: Option<Snapshot> = None;
    let mut last_window: Option<Window> = None;
    let mut last_target = 0;
    let mut broke_at: Option<usize> = None;
    for step in &steps {
        ramp(&tx, *step, ramp_per_sec).await;
        let limit = Duration::from_secs(60 + (*step / ramp_per_sec.max(1)) as u64 * 2);
        let full = settle(&stats, *step, limit).await;
        if first.is_none() {
            first = receiver.at_or_before(Instant::now()).await;
        }
        let w = hold(
            pid,
            hold_secs,
            &stats,
            &tx,
            (leave_pct > 0).then_some(hold_secs / 2),
        )
        .await;
        let w = match w {
            Ok(w) => w,
            Err(e) => {
                verdict(&mut checks, "gateway alive", false, e.to_string());
                broke_at = Some(*step);
                break;
            }
        };
        let share = w.failed as f64 / w.started.max(1) as f64;
        let mut j = w.json();
        j["target"] = json!(step);
        j["reached_98_percent"] = json!(full);
        windows.push(j);
        last_target = *step;
        let bad = !full || share > 0.01;
        last_window = Some(w);
        if steps.len() > 1 && bad {
            broke_at = Some(*step);
            break;
        }
    }
    let hold_end = Instant::now();

    // The window of the metrics: from the export before the first hold to the first export after the last.
    let after = receiver
        .first_after(hold_end, Duration::from_secs(export_secs * 2 + 5))
        .await;
    let flush: Option<(Histogram, u64)> = match (&first, &after) {
        (Some(a), Some(b)) => Some((
            b.delay.since(&a.delay),
            b.late_total.saturating_sub(a.late_total),
        )),
        (None, Some(b)) => Some((b.delay.clone(), b.late_total)),
        _ => None,
    };
    let p99 = flush
        .as_ref()
        .and_then(|(h, _)| h.quantile_upper_bound(0.99));

    // Drain: no new streams; the open ones end; the memory should come back.
    let mut drained = Value::Null;
    if drain || steps.len() > 1 {
        // The RSS is read only after both ends closed their connections: an idle keep-alive connection costs
        // the gateway about 33 KB, and 2,000 of them looked like a leak.
        let open = stop_and_release(
            &tx,
            &stats,
            std::mem::take(&mut https),
            Duration::from_secs(180),
        )
        .await;
        if open > 0 {
            eprintln!("{open} streams were still open after 180 s");
        }
        stub.close_connections();
        tokio::time::sleep(Duration::from_secs(20)).await;
        let after = procfs::read(pid);
        let rss_after = after.map_or(0, |r| r.rss_bytes);
        let fds_after = after.map(|r| r.fds);
        let snap = receiver
            .first_after(
                Instant::now() - Duration::from_secs(export_secs + 1),
                Duration::from_secs(export_secs * 2 + 5),
            )
            .await;
        let active = snap.map(|s| s.streams_active);
        let inflight = stats.inflight.load(Ordering::Relaxed);
        drained = json!({"rss_before_mb": rss_before / 1_000_000, "rss_after_mb": rss_after / 1_000_000,
            "streams_active_gauge": active, "client_inflight": inflight, "gateway_fds_after": fds_after});
        if drain {
            verdict(
                &mut checks,
                "RSS after the drain within 20 % of before",
                within_twenty_percent(rss_before, rss_after),
                format!(
                    "{} MB before, {} MB after",
                    rss_before / 1_000_000,
                    rss_after / 1_000_000
                ),
            );
            verdict(
                &mut checks,
                "llm_streams_active is 0 after the drain",
                active == Some(0) && inflight == 0,
                format!("gauge {active:?}, client streams open {inflight}"),
            );
        }
    }

    // The checks of the study, for the two sizes it names.
    let expected_failures =
        f.get("fail-pct", 0u64).unwrap_or(0) + f.get("close-pct", 0u64).unwrap_or(0) > 0;
    if let Some(w) = &last_window {
        if !expected_failures && steps.len() == 1 {
            verdict(
                &mut checks,
                "no stream errors",
                w.failed == 0,
                format!("{} failed of {} started", w.failed, w.started),
            );
        }
        if let (Some(t), 1) = (targets_for(last_target), steps.len()) {
            verdict(
                &mut checks,
                "CPU of the gateway",
                w.cores <= t.max_cores,
                format!("{:.3} cores, at most {}", w.cores, t.max_cores),
            );
            verdict(
                &mut checks,
                "RSS of the gateway",
                w.rss_peak <= t.max_rss_bytes,
                format!(
                    "{} MB peak, at most {} MB",
                    w.rss_peak / 1_000_000,
                    t.max_rss_bytes / 1_000_000
                ),
            );
            if mode == Mode::Compact {
                let pass = p99.is_some_and(|p| p <= t.max_p99_seconds);
                verdict(
                    &mut checks,
                    "p99 flush delay",
                    pass,
                    format!(
                        "{:?} s upper bound of its bucket, at most {} s",
                        p99, t.max_p99_seconds
                    ),
                );
                let late = flush.as_ref().map(|(_, l)| *l);
                verdict(
                    &mut checks,
                    "no dropped deadline",
                    late == Some(0),
                    format!("llm_flush_late_total grew by {late:?}"),
                );
            }
        }
    }
    let pass = checks.iter().all(|c| c["pass"] == json!(true));
    let classes = stats.classes.lock().await.clone();
    let out = json!({"label": label, "mode": format!("{mode:?}"), "tokens": tokens, "tps": tps, "pause_secs": pause,
        "streams": max_streams, "hold_secs": hold_secs, "steps": steps, "broke_at": broke_at,
        "windows": windows, "flush_delay_p99_upper_bound_s": p99,
        "flush_observations": flush.as_ref().map(|(h, _)| h.total()),
        "flush_late_delta": flush.as_ref().map(|(_, l)| *l), "usage_records_received": receiver.usage_records(),
        "failure_classes": classes, "drain": drained, "checks": checks, "pass": pass,
        "note": "Measures L1, the compact stream, of the gateway as built; not slices 1 and 2 of the load study. Stub upstream, not a model."});
    println!("{}", serde_json::to_string_pretty(&out)?);
    if let Some(path) = f.text("out") {
        tokio::fs::write(path, serde_json::to_string_pretty(&out)?).await?;
    }
    let _ = child.start_kill();
    Ok(pass)
}

/// `summary FILE.json...`: a Markdown table, the median of each figure over the repeats of one label.
fn summary(files: &[String]) -> Result<()> {
    let mut by_label: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    for file in files {
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(file).with_context(|| file.clone())?)?;
        by_label
            .entry(value["label"].as_str().unwrap_or("?").to_owned())
            .or_default()
            .push(value);
    }
    println!(
        "| Run | Streams | Repeats | Cores (median, range) | RSS peak MB (median, range) | p99 flush delay (upper bound) | Late flushes | Failed streams | Passed |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for (label, runs) in &by_label {
        let last = |r: &Value, key: &str| {
            r["windows"]
                .as_array()
                .and_then(|w| w.last())
                .and_then(|w| w[key].as_f64())
        };
        let mut cores: Vec<f64> = runs.iter().filter_map(|r| last(r, "cores")).collect();
        let mut rss: Vec<f64> = runs.iter().filter_map(|r| last(r, "rss_peak_mb")).collect();
        let p99: Vec<String> = runs
            .iter()
            .map(|r| {
                r["flush_delay_p99_upper_bound_s"]
                    .as_f64()
                    .map_or("n/a".into(), |p| format!("{p}"))
            })
            .collect();
        let late: u64 = runs
            .iter()
            .filter_map(|r| r["flush_late_delta"].as_u64())
            .sum();
        let failed: f64 = runs.iter().filter_map(|r| last(r, "streams_failed")).sum();
        let passed = runs.iter().filter(|r| r["pass"] == json!(true)).count();
        let spread = |v: &mut Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            match (v.first(), v.get(v.len() / 2), v.last()) {
                (Some(lo), Some(mid), Some(hi)) => format!("{mid:.3} ({lo:.3} to {hi:.3})"),
                _ => "n/a".into(),
            }
        };
        println!(
            "| {label} | {} | {} | {} | {} | {} | {late} | {failed} | {passed} of {} |",
            runs[0]["streams"],
            runs.len(),
            spread(&mut cores),
            spread(&mut rss),
            p99.join(", "),
            runs.len()
        );
    }
    println!(
        "\nThese runs measure L1, the compact stream, against a stub upstream. They do not measure slices 1 and 2 of the study."
    );
    Ok(())
}

fn tail(dir: &std::path::Path) -> String {
    let text = std::fs::read_to_string(dir.join("gateway.log")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().rev().take(5).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        eprintln!("usage: adam-llm-load run --gateway PATH [flags]; see the crate's README");
        return ExitCode::from(2);
    };
    if cmd == "summary" {
        return match summary(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("adam-llm-load: {e:#}");
                ExitCode::from(2)
            }
        };
    }
    if cmd != "run" {
        eprintln!("adam-llm-load: unknown command {cmd:?}; `run` or `summary`");
        return ExitCode::from(2);
    }
    let flags = match Flags::parse(rest) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("adam-llm-load: {e}");
            return ExitCode::from(2);
        }
    };
    match run(flags).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("adam-llm-load: {e:#}");
            ExitCode::from(2)
        }
    }
}
