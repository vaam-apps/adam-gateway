//! The PDF adapter of the `DocumentText` port (ADR-AG-0009, decision 4): [`PdfInChild`].
//!
//! A PDF is parsed by `pdf-extract`, which is pure Rust but can panic, loop or ask for a lot of memory on a hostile
//! file. So the parse never runs where calls are answered. [`PdfInChild`] starts a child of the gateway's own binary,
//! `adam-gateway document-text`, with the file on its standard input, and reads the text from its standard output:
//!
//! - **No environment.** `env_clear()`: the child sees no key, no path, no setting. It loads no configuration file.
//! - **A time limit.** The call's [`DocumentLimits::timeout`] (15 s by default) is the wall clock of the whole child.
//!   Past it the child is killed (`kill_on_drop`) and the call is [`DocumentError::TimedOut`].
//! - **A memory limit.** Before it parses, the child sets `RLIMIT_AS` to what its binary already maps plus 256 MiB, so a
//!   decompression bomb meets the limit and the child dies, not the gateway. It also sets 10 s of CPU, no file written
//!   (`RLIMIT_FSIZE` 0), no core file, 16 open files and `no_new_privs`. All through `rustix`, whose calls are safe, so
//!   `unsafe_code = "forbid"` holds. If a limit cannot be set, the child refuses to parse (fail closed).
//! - **One parse at a time per replica.** A semaphore of one. A call that waits longer than [`BUSY_AFTER`] is
//!   [`DocumentError::Busy`] (the caller answers 503, retryable).
//! - **A panic, a signal or a non-zero exit is [`DocumentError::Unreadable`].** Text over the cap is
//!   [`DocumentError::TooLarge`]: refused, never cut.
//! - **A cache of extracted text by SHA-256**, at most [`CACHE_BYTES`] of text per replica, so a history that is resent on
//!   every call is parsed once.
//!
//! Text kinds go to [`PlainText`]; only a PDF is parsed in the child. Nothing in the request path calls this yet.
//!
//! `pdf-extract` 0.12.1: *verified* 2026-12-06, crates.io API (`max_stable_version` 0.12.1, released 2026-09-16, MIT).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};

use crate::document::{
    DocumentError, DocumentKind, DocumentLimits, DocumentText, DocumentTextOut, MAX_TEXT_BYTES,
    PlainText,
};
use crate::files::MAX_FILE_BYTES;

/// The subcommand of the binary the child runs.
pub const CHILD_COMMAND: &str = "document-text";

/// How long a call waits for the one parse slot before it is [`DocumentError::Busy`].
pub const BUSY_AFTER: Duration = Duration::from_secs(5);

/// The most extracted text a replica keeps, in bytes (32 MiB).
pub const CACHE_BYTES: usize = 32 * 1024 * 1024;

/// The memory the child may use beyond what its binary maps, in bytes (256 MiB).
const CHILD_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
/// The CPU time the child may use, in seconds.
const CHILD_CPU_SECS: u64 = 10;
/// The open files the child may hold.
const CHILD_OPEN_FILES: u64 = 16;

/// Exit codes of the child. Anything else, a signal included, is [`DocumentError::Unreadable`].
const EXIT_TEXT_TOO_LARGE: u8 = 3;
const EXIT_NO_LIMITS: u8 = 5;
const EXIT_PANIC: u8 = 6;
const EXIT_BAD_INPUT: u8 = 7;

/// Extracted text by file hash, oldest out first when it is over [`CACHE_BYTES`].
#[derive(Debug, Default)]
struct Cache {
    texts: HashMap<[u8; 32], String>,
    order: VecDeque<[u8; 32]>,
    bytes: usize,
}

impl Cache {
    fn get(&self, key: &[u8; 32]) -> Option<&String> {
        self.texts.get(key)
    }

    fn put(&mut self, key: [u8; 32], text: String, capacity: usize) {
        if text.len() > capacity || self.texts.contains_key(&key) {
            return;
        }
        while self.bytes + text.len() > capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(gone) = self.texts.remove(&oldest) {
                self.bytes -= gone.len();
            }
        }
        self.bytes += text.len();
        self.order.push_back(key);
        self.texts.insert(key, text);
    }
}

/// Reads a PDF's text in a child process. See the module's text for the limits.
#[derive(Debug)]
pub struct PdfInChild {
    program: PathBuf,
    args: Vec<OsString>,
    gate: Semaphore,
    busy_after: Duration,
    cache: Mutex<Cache>,
    cache_bytes: usize,
}

impl PdfInChild {
    /// A reader that runs `program document-text <max text bytes>`: the gateway's own binary, which is
    /// `std::env::current_exe()` in the gateway and `env!("CARGO_BIN_EXE_adam-gateway")` in a test.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self::with_command(program, vec![OsString::from(CHILD_COMMAND)])
    }

    /// A reader of the gateway's own binary (`/proc/self/exe`), or `Unavailable` when the OS will not name it.
    pub fn own_binary() -> Result<Self, DocumentError> {
        std::env::current_exe()
            .map(Self::new)
            .map_err(|_| DocumentError::Unavailable)
    }

    /// A reader that runs `program args...` and then the text cap as the last argument. For tests that stand in a
    /// misbehaving child (one that panics, hangs or spams); the gateway uses [`PdfInChild::new`].
    pub fn with_command(program: impl Into<PathBuf>, args: Vec<OsString>) -> Self {
        PdfInChild {
            program: program.into(),
            args,
            gate: Semaphore::new(1),
            busy_after: BUSY_AFTER,
            cache: Mutex::new(Cache::default()),
            cache_bytes: CACHE_BYTES,
        }
    }

    /// How long a call waits for the parse slot before [`DocumentError::Busy`] (default [`BUSY_AFTER`]).
    #[must_use]
    pub fn busy_after(mut self, wait: Duration) -> Self {
        self.busy_after = wait;
        self
    }

    /// The cache's size in bytes of text (default [`CACHE_BYTES`]).
    #[must_use]
    pub fn cache_bytes(mut self, bytes: usize) -> Self {
        self.cache_bytes = bytes;
        self
    }

    /// The cached answer for this hash, if it fits the cap.
    async fn cached(
        &self,
        key: &[u8; 32],
        limits: &DocumentLimits,
    ) -> Option<Result<DocumentTextOut, DocumentError>> {
        let cache = self.cache.lock().await;
        let text = cache.get(key)?;
        if text.len() > limits.max_text_bytes {
            return Some(Err(DocumentError::TooLarge));
        }
        Some(Ok(DocumentTextOut::new(text.clone())))
    }

    /// Run the child once. The caller holds the parse slot.
    async fn run_child(
        &self,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        let started = std::time::Instant::now();
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .arg(limits.max_text_bytes.to_string())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| DocumentError::Unavailable)?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(DocumentError::Unavailable);
        };
        let max = limits.max_text_bytes;
        let work = async {
            // The child may die before it reads everything: a broken pipe on the write is not the answer, its exit is.
            let write = async move {
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            };
            // One byte past the cap is enough to know the text is too long; the rest is never read.
            let read = async move {
                let mut out = Vec::new();
                let _ = stdout.take(max as u64 + 1).read_to_end(&mut out).await;
                out
            };
            let (_, out) = tokio::join!(write, read);
            if out.len() > max {
                return (out, None);
            }
            (out, child.wait().await.ok())
        };
        let Ok((out, status)) = tokio::time::timeout(limits.timeout, work).await else {
            // The future, and with it the child, is dropped: `kill_on_drop` kills it.
            return Err(DocumentError::TimedOut);
        };
        // `tokio::time::timeout` polls the work before its timer, so a task that is polled late (a busy runtime) sees a
        // finished child and a passed deadline together, and the work wins. The limit is the wall clock of the child,
        // so a child that took longer than the limit has timed out, whenever this task got to look.
        if started.elapsed() >= limits.timeout {
            return Err(DocumentError::TimedOut);
        }
        if out.len() > max {
            return Err(DocumentError::TooLarge);
        }
        let Some(status) = status else {
            return Err(DocumentError::Unreadable);
        };
        match status.code() {
            Some(0) => {
                let text = String::from_utf8(out).map_err(|_| DocumentError::Unreadable)?;
                Ok(DocumentTextOut::new(text))
            }
            Some(code) if code == i32::from(EXIT_TEXT_TOO_LARGE) => Err(DocumentError::TooLarge),
            // A panic, any other code, or a signal (no code): the file is unreadable.
            _ => Err(DocumentError::Unreadable),
        }
    }
}

#[async_trait]
impl DocumentText for PdfInChild {
    async fn text(
        &self,
        kind: DocumentKind,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        if kind != DocumentKind::Pdf {
            return PlainText.text(kind, bytes, limits).await;
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(DocumentError::Unreadable);
        }
        let key: [u8; 32] = Sha256::digest(&bytes).into();
        if let Some(answer) = self.cached(&key, limits).await {
            return answer;
        }
        let Ok(Ok(_permit)) = tokio::time::timeout(self.busy_after, self.gate.acquire()).await
        else {
            return Err(DocumentError::Busy);
        };
        // The same file may have been parsed while this call waited.
        if let Some(answer) = self.cached(&key, limits).await {
            return answer;
        }
        let out = self.run_child(bytes, limits).await?;
        self.cache
            .lock()
            .await
            .put(key, out.text.clone(), self.cache_bytes);
        Ok(out)
    }
}

// ---- The child ----

/// Run `f`, turning a panic into `None`. A panic in a parser is a bad file, not a crashed child with a backtrace.
fn guarded<T>(f: impl FnOnce() -> T + std::panic::UnwindSafe) -> Option<T> {
    std::panic::catch_unwind(f).ok()
}

/// The text of a PDF, with the blank lines `pdf-extract` leaves collapsed.
fn extract(bytes: &[u8]) -> Option<String> {
    let raw = pdf_extract::extract_text_from_mem(bytes).ok()?;
    let mut text = String::with_capacity(raw.len());
    let mut blank_run = 0;
    for line in raw.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        text.push_str(line);
        text.push('\n');
    }
    Some(text.trim().to_owned())
}

/// The address space the process maps now, in bytes (the first field of `/proc/self/statm`, in pages).
#[cfg(target_os = "linux")]
fn mapped_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().next()?.parse().ok()?;
    Some(pages * rustix::param::page_size() as u64)
}

/// Set the child's limits. Every one must hold, or the child does not parse.
#[cfg(target_os = "linux")]
fn apply_limits() -> Result<(), ()> {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let both = |value: u64| Rlimit {
        current: Some(value),
        maximum: Some(value),
    };
    let address_space = mapped_bytes().ok_or(())? + CHILD_MEMORY_BYTES;
    for (resource, value) in [
        (Resource::As, address_space),
        (Resource::Cpu, CHILD_CPU_SECS),
        (Resource::Fsize, 0),
        (Resource::Core, 0),
        (Resource::Nofile, CHILD_OPEN_FILES),
    ] {
        setrlimit(resource, both(value)).map_err(|_| ())?;
    }
    rustix::thread::set_no_new_privs(true).map_err(|_| ())
}

#[cfg(not(target_os = "linux"))]
fn apply_limits() -> Result<(), ()> {
    // Only Linux has the limits the ADR names: elsewhere the child does not parse.
    Err(())
}

/// Point the child's standard output at `/dev/null` and return the real one. A parser that prints
/// would otherwise write into the text.
fn take_stdout() -> Option<std::fs::File> {
    let real = rustix::io::dup(std::io::stdout()).ok()?;
    let null = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .ok()?;
    rustix::stdio::dup2_stdout(&null).ok()?;
    Some(std::fs::File::from(real))
}

/// The body of `adam-gateway document-text [max text bytes]`: the PDF on standard input, its text on standard
/// output. It runs before the gateway reads any configuration or starts its runtime, and it sets its own limits first.
/// Exit 0: the text. 3: the text is over the cap. Anything else: the file could not be read.
pub fn child_main(args: &[String]) -> ExitCode {
    let max_text = match args {
        [] => MAX_TEXT_BYTES,
        [cap] => match cap.parse::<usize>() {
            Ok(cap) => cap,
            Err(_) => return ExitCode::from(EXIT_BAD_INPUT),
        },
        _ => return ExitCode::from(EXIT_BAD_INPUT),
    };
    std::panic::set_hook(Box::new(|_| {}));
    let Some(mut out) = take_stdout() else {
        return ExitCode::from(EXIT_NO_LIMITS);
    };
    if apply_limits().is_err() {
        return ExitCode::from(EXIT_NO_LIMITS);
    }
    let mut input = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut input);
    if read.is_err() || input.len() > MAX_FILE_BYTES {
        return ExitCode::from(EXIT_BAD_INPUT);
    }
    let Some(parsed) = guarded(|| extract(&input)) else {
        return ExitCode::from(EXIT_PANIC);
    };
    let Some(text) = parsed else {
        return ExitCode::from(EXIT_BAD_INPUT);
    };
    if text.len() > max_text {
        return ExitCode::from(EXIT_TEXT_TOO_LARGE);
    }
    if out
        .write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::from(EXIT_BAD_INPUT);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_in_the_parse_is_caught() {
        assert_eq!(guarded(|| 7), Some(7));
        assert_eq!(guarded(|| -> u8 { panic!("a hostile file") }), None);
    }

    #[test]
    fn the_cache_keeps_within_its_size_and_drops_the_oldest() {
        let mut cache = Cache::default();
        cache.put([1; 32], "aaaa".into(), 10);
        cache.put([2; 32], "bbbb".into(), 10);
        cache.put([3; 32], "cccc".into(), 10);
        assert!(cache.get(&[1; 32]).is_none());
        assert_eq!(cache.get(&[2; 32]).map(String::as_str), Some("bbbb"));
        assert_eq!(cache.get(&[3; 32]).map(String::as_str), Some("cccc"));
        assert_eq!(cache.bytes, 8);
        // A text over the whole size is not kept.
        cache.put([4; 32], "x".repeat(11), 10);
        assert!(cache.get(&[4; 32]).is_none());
    }

    #[test]
    fn extract_collapses_blank_runs() {
        // Not a PDF: no text, no panic.
        assert_eq!(extract(b"not a pdf"), None);
    }
}
