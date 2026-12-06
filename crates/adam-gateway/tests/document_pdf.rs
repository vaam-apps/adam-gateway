//! The PDF adapter (`PdfInChild`, ADR-AG-0009) against the real child: the gateway's own binary, `adam-gateway
//! document-text`. A corpus of hostile PDFs, and stand-in children that panic, are killed by a signal, hang, flood
//! their output or print their environment. Each ends within its limit, with the answer the port promises, and the
//! gateway answers other calls meanwhile.

use std::ffi::OsString;
use std::io::Write as _;
use std::time::{Duration, Instant};

use adam_gateway::document::{
    DocumentError, DocumentKind, DocumentLimits, DocumentText, PlainText,
};
use adam_gateway::document_pdf::PdfInChild;
use adam_gateway::document_text_conformance;
use bytes::Bytes;

const GATEWAY: &str = env!("CARGO_BIN_EXE_adam-gateway");

/// A PDF with these objects (object `n` is `objects[n - 1]`, whose body is what sits between `obj` and `endobj`), a
/// correct cross-reference table and a trailer with `trailer_extra`.
fn pdf(objects: &[Vec<u8>], trailer_extra: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {trailer_extra} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

/// One page with `content` and a standard font.
fn page_with(content: Vec<u8>) -> Vec<u8> {
    pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
            content,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ],
        "",
    )
}

fn good() -> Bytes {
    Bytes::from(page_with(stream(
        "",
        b"BT /F1 12 Tf 72 700 Td (Hello PDF) Tj ET",
    )))
}

fn blank() -> Bytes {
    Bytes::from(page_with(stream("", b"")))
}

fn limits(timeout: Duration) -> DocumentLimits {
    DocumentLimits {
        max_text_bytes: 256 * 1024,
        timeout,
    }
}

fn reader() -> PdfInChild {
    PdfInChild::new(GATEWAY)
}

/// A stand-in child: `sh -c script`. The text cap is appended by the adapter and lands in `$0`.
fn sh(script: &str) -> PdfInChild {
    PdfInChild::with_command(
        "/bin/sh",
        vec![OsString::from("-c"), OsString::from(script)],
    )
}

async fn read(
    reader: &PdfInChild,
    bytes: impl Into<Bytes>,
    timeout: Duration,
) -> Result<String, DocumentError> {
    reader
        .text(DocumentKind::Pdf, bytes.into(), &limits(timeout))
        .await
        .map(|out| out.text)
}

const TEN_SECONDS: Duration = Duration::from_secs(10);

document_text_conformance!(
    pdf_in_child_conforms,
    adapter = PdfInChild::new(env!("CARGO_BIN_EXE_adam-gateway")),
    kind = DocumentKind::Pdf,
    sample = good(),
    expect = "Hello PDF",
    blank = blank(),
    hostile =
        Bytes::from_static(b"%PDF-1.4\n\x00\xff garbage 1 0 obj << /Length 99999999 >> stream"),
    timeout_probe = Some(good()),
);

#[tokio::test]
async fn a_good_pdf_gives_its_text() {
    assert_eq!(
        read(&reader(), good(), TEN_SECONDS).await.unwrap(),
        "Hello PDF"
    );
}

#[tokio::test]
async fn a_pdf_with_no_text_layer_is_flagged_empty() {
    let out = reader()
        .text(DocumentKind::Pdf, blank(), &limits(TEN_SECONDS))
        .await
        .unwrap();
    assert!(out.empty);
}

#[tokio::test]
async fn text_kinds_do_not_need_the_child() {
    let out = sh("exit 1")
        .text(
            DocumentKind::Markdown,
            Bytes::from_static(b"# hi"),
            &limits(TEN_SECONDS),
        )
        .await
        .unwrap();
    assert_eq!(out.text, "# hi");
}

// ---- The corpus: each ends within the limit with an error, or with a harmless text ----

/// The answer to a hostile file: it ended, in time, and was not a panic of this process.
async fn ends_within_limits(name: &str, bytes: Vec<u8>) -> Result<String, DocumentError> {
    let started = Instant::now();
    let got = read(&reader(), bytes, Duration::from_secs(20)).await;
    eprintln!(
        "{name}: {:?} in {:?}",
        got.as_ref().map(String::len),
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{name} took {:?}",
        started.elapsed()
    );
    got
}

#[tokio::test]
async fn a_malformed_file_is_unreadable() {
    for (name, bytes) in [
        ("garbage", b"%PDF-1.7\nnot a pdf at all".to_vec()),
        ("header only", b"%PDF-".to_vec()),
        (
            "binary",
            (0..4096u32).map(|n| (n * 31 % 251) as u8).collect(),
        ),
    ] {
        assert_eq!(
            ends_within_limits(name, bytes).await,
            Err(DocumentError::Unreadable),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_truncated_file_does_not_hang_or_panic() {
    let whole = good();
    for cut in [whole.len() / 2, whole.len() - 40, 20] {
        let got = ends_within_limits("truncated", whole[..cut].to_vec()).await;
        assert!(
            matches!(got, Err(DocumentError::Unreadable)) || got.is_ok(),
            "{got:?}"
        );
    }
}

#[tokio::test]
async fn an_encrypted_file_is_unreadable() {
    let bytes = pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [] /Count 0 >>".to_vec(),
            b"<< /Filter /Standard /V 1 /R 2 /O (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) /U (bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb) /P -4 >>".to_vec(),
        ],
        "/Encrypt 3 0 R /ID [(a) (a)]",
    );
    assert_eq!(
        ends_within_limits("encrypted", bytes).await,
        Err(DocumentError::Unreadable)
    );
}

#[tokio::test]
async fn a_reference_loop_ends() {
    // The page tree is its own child, and the page is its own parent.
    let bytes = pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [2 0 R 3 0 R] /Count 2 /Parent 2 0 R >>".to_vec(),
            b"<< /Type /Page /Parent 3 0 R /Contents 3 0 R >>".to_vec(),
        ],
        "",
    );
    let got = ends_within_limits("loop", bytes).await;
    assert!(
        matches!(
            got,
            Err(DocumentError::Unreadable | DocumentError::TimedOut)
        ) || got.is_ok(),
        "{got:?}"
    );
}

#[tokio::test]
async fn a_deeply_nested_page_tree_ends() {
    let depth = 30_000;
    let mut objects = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()];
    for level in 0..depth {
        let id = level + 2;
        objects.push(format!("<< /Type /Pages /Kids [{} 0 R] /Count 1 >>", id + 1).into_bytes());
    }
    objects.push(b"<< /Type /Page /MediaBox [0 0 10 10] >>".to_vec());
    let got = ends_within_limits("nesting", pdf(&objects, "")).await;
    // A stack overflow kills the child with a signal: unreadable. A parser that copes gives no text.
    assert!(
        matches!(
            got,
            Err(DocumentError::Unreadable | DocumentError::TimedOut)
        ) || got.is_ok(),
        "{got:?}"
    );
}

#[tokio::test]
async fn a_huge_page_count_ends() {
    // A count of 2^31 over one page, and 40 000 real pages.
    let lying = pdf(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 2147483647 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>".to_vec(),
        ],
        "",
    );
    let got = ends_within_limits("lying count", lying).await;
    assert!(
        matches!(
            got,
            Err(DocumentError::Unreadable | DocumentError::TimedOut)
        ) || got.is_ok(),
        "{got:?}"
    );

    let pages = 40_000;
    let kids: String = (0..pages).map(|n| format!("{} 0 R ", n + 3)).collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into_bytes(),
    ];
    for _ in 0..pages {
        objects.push(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>".to_vec());
    }
    let got = ends_within_limits("many pages", pdf(&objects, "")).await;
    assert!(
        matches!(
            got,
            Err(DocumentError::Unreadable | DocumentError::TimedOut | DocumentError::TooLarge)
        ) || got.is_ok(),
        "{got:?}"
    );
}

#[tokio::test]
async fn a_decompression_bomb_meets_the_memory_limit() {
    // 640 MiB of zeros in a Flate stream: about 0.6 MiB on the wire, far over the child's 256 MiB when inflated.
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    let zeros = vec![0u8; 1 << 20];
    for _ in 0..640 {
        encoder.write_all(&zeros).unwrap();
    }
    let bomb = encoder.finish().unwrap();
    assert!(bomb.len() < 2 * 1024 * 1024);
    let bytes = page_with(stream("/Filter /FlateDecode", &bomb));
    let got = ends_within_limits("bomb", bytes).await;
    assert_eq!(got, Err(DocumentError::Unreadable));
}

#[tokio::test]
async fn text_over_the_cap_is_refused_not_cut() {
    let text = "word ".repeat(300);
    let bytes = Bytes::from(page_with(stream(
        "",
        format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET").as_bytes(),
    )));
    let tight = DocumentLimits {
        max_text_bytes: 100,
        timeout: TEN_SECONDS,
    };
    assert_eq!(
        reader()
            .text(DocumentKind::Pdf, bytes.clone(), &tight)
            .await,
        Err(DocumentError::TooLarge)
    );
    // The same file under a roomy cap reads whole.
    assert!(
        reader()
            .text(DocumentKind::Pdf, bytes, &limits(TEN_SECONDS))
            .await
            .is_ok()
    );
}

// ---- Stand-in children: what the adapter does with a child that misbehaves ----

#[tokio::test]
async fn a_panic_exit_is_unreadable() {
    // A Rust panic exits 101.
    assert_eq!(
        read(&sh("exit 101"), good(), TEN_SECONDS).await,
        Err(DocumentError::Unreadable)
    );
    assert_eq!(
        read(&sh("exit 6"), good(), TEN_SECONDS).await,
        Err(DocumentError::Unreadable)
    );
}

#[tokio::test]
async fn a_signal_is_unreadable() {
    for signal in ["SEGV", "ABRT", "KILL"] {
        let got = read(&sh(&format!("kill -{signal} $$")), good(), TEN_SECONDS).await;
        assert_eq!(got, Err(DocumentError::Unreadable), "{signal}");
    }
}

#[tokio::test]
async fn a_child_that_exits_zero_with_bytes_that_are_not_text_is_unreadable() {
    assert_eq!(
        read(&sh("printf '\\377\\376'"), good(), TEN_SECONDS).await,
        Err(DocumentError::Unreadable)
    );
}

#[tokio::test]
async fn a_hang_is_timed_out_and_the_child_is_killed() {
    let started = Instant::now();
    let got = read(&sh("sleep 30"), good(), Duration::from_millis(300)).await;
    assert_eq!(got, Err(DocumentError::TimedOut));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_child_that_floods_its_output_is_too_large_at_once() {
    let started = Instant::now();
    let got = read(&sh("yes"), good(), TEN_SECONDS).await;
    assert_eq!(got, Err(DocumentError::TooLarge));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn the_child_has_no_environment() {
    // Cargo sets this for the test run, so the parent has it; the child must not. (A shell invents a PATH of its own, so
    // PATH is not the probe.)
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    let got = read(
        &sh("printf %s \"${CARGO_MANIFEST_DIR:-none}${HOME:-nohome}\""),
        good(),
        TEN_SECONDS,
    )
    .await;
    assert_eq!(got.unwrap(), "nonenohome");
}

#[tokio::test]
async fn a_program_that_is_not_there_is_unavailable() {
    let missing = PdfInChild::new("/nonexistent/adam-gateway");
    assert_eq!(
        read(&missing, good(), TEN_SECONDS).await,
        Err(DocumentError::Unavailable)
    );
}

#[tokio::test]
async fn the_gateway_answers_other_calls_while_a_parse_hangs() {
    let slow = std::sync::Arc::new(sh("sleep 5"));
    let running = {
        let slow = slow.clone();
        tokio::spawn(async move { read(&slow, good(), Duration::from_millis(1500)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    let out = PlainText
        .text(
            DocumentKind::PlainText,
            Bytes::from_static(b"still here"),
            &limits(TEN_SECONDS),
        )
        .await
        .unwrap();
    assert_eq!(out.text, "still here");
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(running.await.unwrap(), Err(DocumentError::TimedOut));
}

#[tokio::test]
async fn one_parse_runs_at_a_time_and_a_waiting_call_is_busy() {
    let slow =
        std::sync::Arc::new(sh("sleep 2; printf one").busy_after(Duration::from_millis(200)));
    let first = {
        let slow = slow.clone();
        tokio::spawn(async move { read(&slow, good(), TEN_SECONDS).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Another file, so the cache cannot answer it.
    let got = read(&slow, blank(), TEN_SECONDS).await;
    assert_eq!(got, Err(DocumentError::Busy));
    assert_eq!(first.await.unwrap().unwrap(), "one");
    // The slot is free again.
    assert_eq!(read(&slow, blank(), TEN_SECONDS).await.unwrap(), "one");
}

#[tokio::test]
async fn a_file_is_parsed_once_and_its_text_comes_from_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("runs");
    let script = format!("echo run >> {}; printf text", marker.display());
    let reader = sh(&script);
    for _ in 0..3 {
        assert_eq!(read(&reader, good(), TEN_SECONDS).await.unwrap(), "text");
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
    // Another file is another parse.
    assert_eq!(read(&reader, blank(), TEN_SECONDS).await.unwrap(), "text");
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
    // A cached text over a smaller cap is refused, as a fresh parse would be.
    let tight = DocumentLimits {
        max_text_bytes: 2,
        timeout: TEN_SECONDS,
    };
    assert_eq!(
        reader.text(DocumentKind::Pdf, good(), &tight).await,
        Err(DocumentError::TooLarge)
    );
}

#[tokio::test]
async fn a_failed_parse_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("runs");
    let reader = sh(&format!("echo run >> {}; exit 1", marker.display()));
    for _ in 0..2 {
        assert_eq!(
            read(&reader, good(), TEN_SECONDS).await,
            Err(DocumentError::Unreadable)
        );
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
}
