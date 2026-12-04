//! Every field a `tracing` macro in this workspace records is on `telemetry::ALLOWED_FIELDS`.
//!
//! The redaction tests prove what the paths they drive record; this one covers every path,
//! including those no test drives, by reading the source. It understands the forms the workspace
//! uses: `name = value`, `%name`, `?name`, a bare `name`, and dotted names (`http.route = ...`),
//! up to the first string literal (the message; what follows it is format arguments).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use adam_service::telemetry::is_allowed_field;

const MACROS: [&str; 10] = [
    "trace!(",
    "debug!(",
    "info!(",
    "warn!(",
    "error!(",
    "trace_span!(",
    "debug_span!(",
    "info_span!(",
    "warn_span!(",
    "error_span!(",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The text between the macro's parentheses, honouring nesting and string literals.
fn arguments(source: &str, open: usize) -> &str {
    let bytes = source.as_bytes();
    let (mut depth, mut index, mut in_string) = (1_usize, open, false);
    while depth > 0 && index < bytes.len() {
        match (in_string, bytes[index]) {
            (true, b'\\') => index += 1,
            (true, b'"') => in_string = false,
            (false, b'"') => in_string = true,
            (false, b'(' | b'[' | b'{') => depth += 1,
            (false, b')' | b']' | b'}') => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    &source[open..index.saturating_sub(1)]
}

/// Top-level comma-separated arguments.
fn split(arguments: &str) -> Vec<String> {
    let (mut parts, mut current, mut depth, mut in_string) = (Vec::new(), String::new(), 0, false);
    let mut chars = arguments.chars();
    while let Some(c) = chars.next() {
        match (in_string, c) {
            (true, '\\') => {
                current.push(c);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
                continue;
            }
            (true, '"') => in_string = false,
            (false, '"') => in_string = true,
            (false, '(' | '[' | '{') => depth += 1,
            (false, ')' | ']' | '}') => depth -= 1,
            (false, ',') if depth == 0 => {
                parts.push(std::mem::take(&mut current).trim().to_owned());
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_owned());
    }
    parts
}

/// The field name an argument records, if it records one.
fn field_name(argument: &str) -> Option<String> {
    let argument = argument.trim_start_matches(['%', '?']).trim();
    let name: String = argument
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .collect();
    let rest = argument[name.len()..].trim_start();
    let is_field =
        !name.is_empty() && (rest.is_empty() || (rest.starts_with('=') && !rest.starts_with("==")));
    is_field.then_some(name)
}

fn fields_in(source: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for pattern in MACROS {
        let mut from = 0;
        while let Some(at) = source[from..].find(pattern) {
            let start = from + at;
            from = start + pattern.len();
            // `tracing::info!(` or `info!(`, not `myinfo!(`.
            let before = source[..start].chars().next_back();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let line = source[..start].lines().count();
            let mut parts = split(arguments(source, from)).into_iter();
            if pattern.ends_with("_span!(") {
                parts.next(); // the span's name
            }
            for part in parts {
                if part.starts_with('"') {
                    break; // the message; the rest are its format arguments
                }
                if ["target:", "parent:", "name:"]
                    .iter()
                    .any(|key| part.starts_with(key))
                {
                    continue;
                }
                if let Some(name) = field_name(&part) {
                    found.push((line, name));
                }
            }
        }
    }
    found
}

/// Whether `source` calls a tracing macro, by the same rule as [`fields_in`]: `tracing::info!(` or `info!(`, not `myinfo!(`.
fn logs(source: &str) -> bool {
    MACROS.iter().any(|pattern| {
        source.match_indices(pattern).any(|(start, _)| {
            let before = source[..start].chars().next_back();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// What the scan found in one crate: whether its sources call a tracing macro, and how many fields it read.
#[derive(Default, Debug, PartialEq, Eq)]
struct CrateScan {
    logs: bool,
    fields: usize,
}

/// The crate a source file belongs to: the directory under `crates/` that holds its `Cargo.toml`.
fn crate_of(path: &Path, crates: &Path) -> Option<String> {
    let relative = path.strip_prefix(crates).ok()?;
    relative
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
}

/// Group `(crate, source)` pairs by crate.
fn scan_by_crate<'a>(
    sources: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<String, CrateScan> {
    let mut crates: BTreeMap<String, CrateScan> = BTreeMap::new();
    for (name, source) in sources {
        let scan = crates.entry(name.to_owned()).or_default();
        scan.logs |= logs(source);
        scan.fields += fields_in(source).len();
    }
    crates
}

/// The crates that call a tracing macro and showed no field: the scanner likely missed a form they use.
fn silent_crates(crates: &BTreeMap<String, CrateScan>) -> Vec<&str> {
    crates
        .iter()
        .filter(|(_, scan)| scan.logs && scan.fields == 0)
        .map(|(name, _)| name.as_str())
        .collect()
}

#[test]
fn every_logged_field_is_on_the_allow_list() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    let files: Vec<_> = files
        .into_iter()
        .filter(|path| !path.components().any(|part| part.as_os_str() == "target"))
        .collect();
    assert!(files.len() > 20, "found the workspace's sources");

    let crates_root = root.join("crates");
    let mut refused = Vec::new();
    let mut sources = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).expect("a source file reads");
        for (line, name) in fields_in(&source) {
            if !is_allowed_field(&name) {
                refused.push(format!("{}:{line}: `{name}`", path.display()));
            }
        }
        let name = crate_of(path, &crates_root).expect("a source file is under crates/");
        sources.push((name, source));
    }
    // Every crate that logs must show at least one field: a crate that logs and shows none is a form the scanner does not read,
    // and its fields would go unchecked. The check does not depend on how many fields the workspace has.
    let crates = scan_by_crate(
        sources
            .iter()
            .map(|(name, source)| (name.as_str(), source.as_str())),
    );
    assert!(
        crates.values().any(|scan| scan.logs),
        "the scan found a crate that logs"
    );
    let silent = silent_crates(&crates);
    assert!(
        silent.is_empty(),
        "these crates call a tracing macro but the scan found no field in them, so it likely missed a form they use: {}",
        silent.join(", ")
    );
    println!("fields found per crate: {crates:?}");
    assert!(
        refused.is_empty(),
        "fields not on telemetry::ALLOWED_FIELDS (add one only if its values can never hold a \
         token, a code, a phone number, an email or payment data):\n{}",
        refused.join("\n")
    );
}

#[test]
fn the_scanner_reads_the_forms_the_workspace_uses() {
    let source = r#"
        tracing::info!(order_id, intent_id = %id, ?applied, "done {}", other);
        warn!(http.route = route, error = %e, "x");
        tracing::info_span!("request", http.request.method = %m);
        tracing::error!("no fields at all {secret}");
        myinfo!(nope = 1);
    "#;
    let names: Vec<String> = fields_in(source)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert_eq!(
        names,
        [
            "order_id",
            "intent_id",
            "applied",
            "http.route",
            "error",
            "http.request.method"
        ]
    );
}

#[test]
fn a_crate_that_logs_without_a_field_is_reported() {
    let sources = [
        ("with-fields", r#"tracing::info!(order_id, "done");"#),
        ("with-fields", "fn nothing() {}"),
        ("plain", r#"warn!("only a message");"#),
        ("quiet", "fn nothing() {}"),
        ("lookalike", "myinfo!(nope = 1);"),
    ];
    let crates = scan_by_crate(sources);
    assert_eq!(
        crates["with-fields"],
        CrateScan {
            logs: true,
            fields: 1
        }
    );
    assert_eq!(
        crates["plain"],
        CrateScan {
            logs: true,
            fields: 0
        }
    );
    assert_eq!(crates["quiet"], CrateScan::default());
    assert_eq!(crates["lookalike"], CrateScan::default());
    assert_eq!(silent_crates(&crates), ["plain"]);
    assert_eq!(
        crate_of(
            Path::new("/r/crates/adam-service/tests/x.rs"),
            Path::new("/r/crates")
        )
        .as_deref(),
        Some("adam-service")
    );
}
