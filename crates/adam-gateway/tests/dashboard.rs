//! The chart's Grafana dashboard (`charts/adam-gateway/dashboards/adam-gateway.json`) queries only
//! metrics this workspace creates. A renamed or removed instrument fails here, instead of leaving a
//! panel that draws nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

const DASHBOARD: &str = "charts/adam-gateway/dashboards/adam-gateway.json";
/// The suffixes a Prometheus query adds to a histogram's name.
const HISTOGRAM_SERIES: [&str; 3] = ["_bucket", "_sum", "_count"];
/// PromQL words that are not metrics: operators and modifiers (functions are skipped by their `(`).
const KEYWORDS: [&str; 6] = ["and", "or", "unless", "offset", "bool", "on"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rust_sources(dir: &Path, out: &mut String) {
    for entry in std::fs::read_dir(dir).expect("a source directory reads") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && path.components().any(|part| part.as_os_str() == "src")
        {
            out.push_str(&std::fs::read_to_string(&path).expect("a source file reads"));
        }
    }
}

/// The metric names a PromQL expression selects: every identifier that is not a function (followed by
/// `(`), a keyword, a label (inside `{...}` or a `by (...)` clause), a string or a range.
fn metrics_in(expr: &str) -> BTreeSet<String> {
    let chars: Vec<char> = expr.chars().collect();
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                i += if chars[i] == '\\' { 2 } else { 1 };
            }
            i += 1;
        } else if c == '{' || c == '[' {
            let close = if c == '{' { '}' } else { ']' };
            while i < chars.len() && chars[i] != close {
                if chars[i] == '"' {
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        i += 1;
                    }
                }
                i += 1;
            }
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == ':')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let mut next = i;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if word == "by" || word == "without" {
                // The grouping labels, up to the closing parenthesis.
                while i < chars.len() && chars[i] != ')' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(next) != Some(&'(')
                // `sum by (model) (...)`: an aggregation whose grouping comes first.
                && !chars[next..].starts_with(&['b', 'y'])
                && !chars[next..].starts_with(&['w', 'i', 't', 'h', 'o', 'u', 't'])
                && !KEYWORDS.contains(&word.as_str())
            {
                found.insert(word);
            }
        } else if c.is_ascii_digit() {
            // A number (0.95, 5e3): never a name.
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    found
}

/// The instrument a series name belongs to: a histogram's `_bucket`, `_sum` and `_count` are its own.
fn instrument(series: &str) -> &str {
    HISTOGRAM_SERIES
        .iter()
        .find_map(|suffix| series.strip_suffix(suffix))
        .unwrap_or(series)
}

fn exprs(dashboard: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for panel in dashboard["panels"].as_array().expect("panels") {
        for target in panel["targets"].as_array().into_iter().flatten() {
            out.push(
                target["expr"]
                    .as_str()
                    .expect("a target has an expr")
                    .to_owned(),
            );
        }
    }
    out
}

#[test]
fn every_panel_queries_a_metric_the_workspace_creates() {
    let text = std::fs::read_to_string(root().join(DASHBOARD)).expect("the dashboard reads");
    let dashboard: Value = serde_json::from_str(&text).expect("the dashboard is JSON");
    let mut sources = String::new();
    rust_sources(&root().join("crates"), &mut sources);

    let exprs = exprs(&dashboard);
    // Every query selects a metric: one that shows none is a form the scanner does not read.
    let unread: Vec<&String> = exprs
        .iter()
        .filter(|expr| metrics_in(expr).is_empty())
        .collect();
    assert!(
        !exprs.is_empty() && unread.is_empty(),
        "the scan read no metric in: {unread:?}"
    );
    let queried: BTreeSet<String> = exprs.iter().flat_map(|expr| metrics_in(expr)).collect();
    let missing: Vec<&String> = queried
        .iter()
        .filter(|series| {
            let name = instrument(series);
            // Each instrument is created by name, as a string literal.
            !sources.contains(&format!("\"{name}\"")) && !sources.contains(&format!("\"{series}\""))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "the dashboard queries metrics no instrument creates: {missing:?}"
    );
}

#[test]
fn the_dashboard_names_its_data_source_as_an_input() {
    let text = std::fs::read_to_string(root().join(DASHBOARD)).expect("the dashboard reads");
    let dashboard: Value = serde_json::from_str(&text).expect("the dashboard is JSON");
    assert_eq!(dashboard["uid"], "adam-gateway");
    for panel in dashboard["panels"].as_array().expect("panels") {
        if panel["type"] == "row" {
            continue;
        }
        assert_eq!(
            panel["datasource"]["uid"], "${DS_PROMETHEUS}",
            "panel {} names its data source by the input, not an environment's uid",
            panel["title"]
        );
    }
}

#[test]
fn the_scanner_reads_metric_names() {
    let names = metrics_in(
        r#"histogram_quantile(0.95, sum(rate(http_request_duration_seconds_bucket{service="x", status=~"5.."}[5m])) by (le, route)) + sum(llm_debit_pending) and on() sum by (model) (rate(llm_rate_limited_total[1h]))"#,
    );
    assert_eq!(
        names.into_iter().collect::<Vec<_>>(),
        [
            "http_request_duration_seconds_bucket",
            "llm_debit_pending",
            "llm_rate_limited_total"
        ]
    );
    assert_eq!(
        instrument("http_request_duration_seconds_bucket"),
        "http_request_duration_seconds"
    );
    assert_eq!(instrument("llm_debit_total"), "llm_debit_total");
}
