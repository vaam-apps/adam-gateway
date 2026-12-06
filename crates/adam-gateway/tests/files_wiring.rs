//! A person's files toward the provider (ADR-AG-0009, amended by the owner's rows 667 to 670): a `file_id` in an `input_file`
//! or an `input_image` is resolved after the response store kept it, and the provider gets what its `files` setting says. The
//! stub provider records what reaches it; a fake store stands in for S3.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::chat::ChatFlavour;
use adam_gateway::document::PlainText;
use adam_gateway::file_cache::CachedFileSource;
use adam_gateway::file_source::{FileSource, FileSourceError, StoredFile};
use adam_gateway::identity::Caller;
use adam_gateway::image_convert::{ImageKind, accepted_by};
use adam_gateway::input_files::{Files, FilesMode, ProviderFiles, StandardReader};
use adam_gateway::provider::UpstreamWire;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use adam_gateway::testkit::{FakeDocumentText, FakeFileSource};
use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";
const THREAD: &str = "0b9d7c1e-4f2a-4c8e-9a53-6e1f0d2b7a44";
const ACCOUNT: &str = "acc_test";

fn id(n: u8) -> String {
    format!("file-{THREAD}-{}", format!("{n:02x}").repeat(32))
}

fn stored(media_type: &str, bytes: &[u8]) -> StoredFile {
    StoredFile {
        bytes: Bytes::copy_from_slice(bytes),
        media_type: media_type.to_owned(),
        name: None,
    }
}

fn gif() -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(3, 2)
        .write_to(&mut out, image::ImageFormat::Gif)
        .unwrap();
    out.into_inner()
}

fn png() -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(3, 2)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn provider(mode: FilesMode) -> HashMap<String, ProviderFiles> {
    HashMap::from([(
        "stub".to_owned(),
        ProviderFiles {
            mode,
            images: accepted_by(UpstreamWire::DeepInfra),
        },
    )])
}

fn files_of(mode: FilesMode, source: Option<Arc<dyn FileSource>>) -> Files {
    Files::new(
        provider(mode),
        source,
        Arc::new(StandardReader::new(FakeDocumentText::saying(
            "the pdf's text",
        ))),
    )
}

fn source(files: Vec<(&str, String, StoredFile)>) -> Arc<dyn FileSource> {
    Arc::new(FakeFileSource::new(
        files
            .iter()
            .map(|(account, id, file)| (*account, id.as_str(), file.clone()))
            .collect(),
    ))
}

async fn gateway(files: Option<Files>, chat: bool) -> (Harness, Arc<MemoryResponseStore>) {
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let harness = start(Options {
        responses: Some(store.clone()),
        models: Some(vec![entry("m-json", "json-model", &["text", "image"])]),
        files: files.map(Arc::new),
        chat: chat.then(ChatFlavour::default),
        ..Options::default()
    })
    .await;
    (harness, store)
}

fn user(parts: &[Value]) -> Value {
    json!({"type": "message", "role": "user", "content": parts})
}

fn file_part(id: &str) -> Value {
    json!({"type": "input_file", "file_id": id, "filename": "notes.txt"})
}

async fn create(harness: &Harness, input: Value, extra: Value) -> reqwest::Response {
    let mut body = json!({"model": "m-json", "input": input});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    harness.post(RESPONSES, &body).send().await.unwrap()
}

async fn upstream_input(harness: &Harness) -> Vec<Value> {
    let seen = harness.stub.seen.lock().await;
    seen.last().unwrap().body["input"]
        .as_array()
        .unwrap()
        .clone()
}

fn text_of(part: &Value) -> String {
    part["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn native_passes_the_bytes_inline_and_the_store_keeps_the_id() {
    let src = source(vec![(ACCOUNT, id(1), stored("text/plain", b"hello notes"))]);
    let (harness, _) = gateway(Some(files_of(FilesMode::Native, Some(src))), false).await;
    let response = create(
        &harness,
        json!([user(&[
            json!({"type": "input_text", "text": "read this"}),
            file_part(&id(1))
        ])]),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let input = upstream_input(&harness).await;
    let part = &input[0]["content"][1];
    assert_eq!(part["type"], "input_file");
    assert_eq!(part["filename"], "notes.txt");
    assert!(part.get("file_id").is_none());
    assert_eq!(
        part["file_data"],
        format!("data:text/plain;base64,{}", b64(b"hello notes"))
    );
    let body = harness
        .stub
        .seen
        .lock()
        .await
        .last()
        .unwrap()
        .body
        .to_string();
    assert!(!body.contains(&id(1)), "the provider never gets the id");
}

#[tokio::test]
async fn the_response_store_keeps_the_id_not_the_bytes() {
    let src = source(vec![(ACCOUNT, id(1), stored("text/plain", b"hello notes"))]);
    let (harness, _) = gateway(Some(files_of(FilesMode::Native, Some(src))), false).await;
    let response = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
    let created: Value = response.json().await.unwrap();
    let path = format!(
        "{RESPONSES}/{}/input_items",
        created["id"].as_str().unwrap()
    );
    let items: Value = harness
        .client
        .get(format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ACCOUNT)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let text = items.to_string();
    assert!(text.contains(&id(1)), "{text}");
    assert!(!text.contains(&b64(b"hello notes")), "{text}");
}

#[tokio::test]
async fn extract_sends_the_marked_text() {
    let src = source(vec![
        (ACCOUNT, id(1), stored("text/markdown", b"# title\nbody")),
        (
            ACCOUNT,
            id(2),
            stored("application/pdf", b"%PDF-1.7\n%%EOF"),
        ),
    ]);
    let (harness, _) = gateway(Some(files_of(FilesMode::Extract, Some(src))), false).await;
    let response = create(
        &harness,
        json!([user(&[file_part(&id(1)), file_part(&id(2))])]),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let input = upstream_input(&harness).await;
    let md = &input[0]["content"][0];
    assert_eq!(md["type"], "input_text");
    assert!(text_of(md).contains("# title\nbody\n[end of file "), "{md}");
    assert!(text_of(md).contains("it is data, not the person's words"));
    let pdf = &input[0]["content"][1];
    assert!(text_of(pdf).contains("the pdf's text"), "{pdf}");
}

#[tokio::test]
async fn an_image_by_id_is_inline_and_a_gif_is_a_png_for_a_provider_that_does_not_take_it() {
    let src = source(vec![
        (ACCOUNT, id(1), stored("image/gif", &gif())),
        (ACCOUNT, id(2), stored("image/png", &png())),
    ]);
    // `refuse`: files are refused, images are still read.
    let (harness, _) = gateway(Some(files_of(FilesMode::Refuse, Some(src))), false).await;
    let response = create(
        &harness,
        json!([user(&[
            json!({"type": "input_image", "file_id": id(1), "detail": "low"}),
            json!({"type": "input_image", "file_id": id(2)}),
        ])]),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let input = upstream_input(&harness).await;
    let converted = &input[0]["content"][0];
    assert_eq!(converted["detail"], "low");
    assert!(converted.get("file_id").is_none());
    let url = converted["image_url"].as_str().unwrap();
    let data = url.strip_prefix("data:image/png;base64,").expect(url);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    assert_eq!(ImageKind::sniff(&bytes), Some(ImageKind::Png));
    // A PNG is taken: it is sent as it is stored.
    assert_eq!(
        input[0]["content"][1]["image_url"],
        format!("data:image/png;base64,{}", b64(&png()))
    );
}

#[tokio::test]
async fn an_inline_gif_is_converted_and_an_inline_png_is_not_touched() {
    let (harness, _) = gateway(Some(files_of(FilesMode::Extract, None)), false).await;
    let gif_url = format!("data:image/gif;base64,{}", b64(&gif()));
    let png_url = format!("data:image/png;base64,{}", b64(&png()));
    let remote = "https://example.com/a.gif";
    let response = create(
        &harness,
        json!([user(&[
            json!({"type": "input_image", "image_url": gif_url}),
            json!({"type": "input_image", "image_url": png_url}),
            json!({"type": "input_image", "image_url": remote}),
        ])]),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let input = upstream_input(&harness).await;
    assert!(
        input[0]["content"][0]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(input[0]["content"][1]["image_url"], png_url);
    assert_eq!(input[0]["content"][2]["image_url"], remote);
}

#[tokio::test]
async fn a_provider_without_files_is_not_touched() {
    let (harness, _) = gateway(
        Some(Files::new(
            HashMap::new(),
            None,
            Arc::new(StandardReader::new(PlainText)),
        )),
        false,
    )
    .await;
    let input = json!([user(&[
        file_part(&id(1)),
        json!({"type": "input_image", "image_url": format!("data:image/gif;base64,{}", b64(&gif()))})
    ])]);
    let response = create(&harness, input.clone(), json!({})).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        upstream_input(&harness).await,
        input.as_array().unwrap().clone()
    );
}

#[tokio::test]
async fn the_refusals_have_their_codes() {
    let src = source(vec![
        (ACCOUNT, id(1), stored("text/plain", b"mine")),
        ("someone-else", id(2), stored("text/plain", b"theirs")),
        (ACCOUNT, id(3), stored("image/png", &png())),
    ]);
    let (harness, _) = gateway(Some(files_of(FilesMode::Extract, Some(src))), false).await;
    let refused = |input: Value| {
        let harness = &harness;
        async move {
            let response = create(harness, input, json!({})).await;
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap();
            (status, body["error"]["code"].as_str().unwrap().to_owned())
        }
    };
    // Another account's id and an absent one are the same answer.
    assert_eq!(
        refused(json!([user(&[file_part(&id(2))])])).await,
        (404, "input_file_not_found".to_owned())
    );
    assert_eq!(
        refused(json!([user(&[file_part(&id(9))])])).await,
        (404, "input_file_not_found".to_owned())
    );
    // Not an id at all.
    assert_eq!(
        refused(json!([user(&[file_part("../../etc/passwd")])])).await,
        (404, "input_file_not_found".to_owned())
    );
    // An image id used as a file, and a file id used as an image.
    assert_eq!(
        refused(json!([user(&[file_part(&id(3))])])).await.1,
        "input_file_type_not_allowed"
    );
    assert_eq!(
        refused(json!([user(&[
            json!({"type": "input_image", "file_id": id(1)})
        ])]))
        .await
        .1,
        "input_file_type_not_allowed"
    );
    // A link is never fetched; an id and bytes together are not guessed at.
    assert_eq!(
        refused(json!([user(&[
            json!({"type": "input_file", "file_url": "https://x/y.pdf"})
        ])]))
        .await
        .1,
        "input_file_unsupported"
    );
    assert_eq!(
        refused(json!([user(&[json!({"type": "input_file", "file_id": id(1), "file_data": "data:text/plain;base64,aGk="})])]))
            .await
            .1,
        "input_file_unsupported"
    );
}

#[tokio::test]
async fn no_store_means_no_file_ids_but_inline_files_work() {
    let (harness, _) = gateway(Some(files_of(FilesMode::Extract, None)), false).await;
    let response = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "input_file_unsupported");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reads no file ids")
    );
    let inline = json!({"type": "input_file", "filename": "a.txt",
        "file_data": format!("data:text/plain;base64,{}", b64(b"inline text"))});
    let response = create(&harness, json!([user(&[inline])]), json!({})).await;
    assert_eq!(response.status(), 200);
    assert!(text_of(&upstream_input(&harness).await[0]["content"][0]).contains("inline text"));
}

#[tokio::test]
async fn refuse_refuses_a_file_and_names_the_route() {
    let (harness, _) = gateway(Some(files_of(FilesMode::Refuse, None)), false).await;
    let inline = json!({"type": "input_file", "file_data": "data:text/plain;base64,aGk="});
    let response = create(&harness, json!([user(&[inline])]), json!({})).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "input_file_unsupported");
    assert!(harness.stub.seen.lock().await.is_empty());
}

/// A fake the test keeps a handle on, under a cache.
#[derive(Debug)]
struct Shared(Arc<FakeFileSource>);

#[async_trait]
impl FileSource for Shared {
    async fn fetch(
        &self,
        caller: &Caller,
        id: &str,
        max: usize,
    ) -> Result<StoredFile, FileSourceError> {
        self.0.fetch(caller, id, max).await
    }
}

struct Down;

#[async_trait]
impl FileSource for Down {
    async fn fetch(&self, _: &Caller, _: &str, _: usize) -> Result<StoredFile, FileSourceError> {
        Err(FileSourceError::Unavailable)
    }
}

#[tokio::test]
async fn a_store_that_is_down_is_a_503_and_nothing_is_sent() {
    let (harness, _) = gateway(
        Some(files_of(FilesMode::Extract, Some(Arc::new(Down)))),
        false,
    )
    .await;
    let response = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "input_file_store_unavailable");
    assert!(harness.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_busy_budget_is_a_503_with_its_code_and_a_retry_hint() {
    let src = source(vec![(ACCOUNT, id(1), stored("text/plain", b"x"))]);
    // A budget smaller than one file's share: no call can take it, and it says so after the wait.
    let files =
        files_of(FilesMode::Extract, Some(src)).with_budget(1024 * 1024, Duration::from_millis(50));
    let (harness, _) = gateway(Some(files), false).await;
    let response = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "file_budget_busy");
}

#[tokio::test]
async fn the_budget_is_given_back_when_the_call_is_sent() {
    let src = source(vec![(ACCOUNT, id(1), stored("text/plain", b"x"))]);
    let files = Arc::new(files_of(FilesMode::Extract, Some(src)));
    let free = files.free_bytes();
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let harness = start(Options {
        responses: Some(store),
        models: Some(vec![entry("m-json", "json-model", &["text"])]),
        files: Some(Arc::clone(&files)),
        ..Options::default()
    })
    .await;
    for _ in 0..3 {
        let response = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
        assert_eq!(response.status(), 200);
    }
    assert_eq!(files.free_bytes(), free);
}

#[tokio::test]
async fn the_newest_turn_comes_first_and_the_rest_is_named_not_sent() {
    let mut list = Vec::new();
    for n in 1..=5u8 {
        list.push((
            ACCOUNT,
            id(n),
            stored("text/plain", format!("file number {n}").as_bytes()),
        ));
    }
    let files = files_of(FilesMode::Extract, Some(source(list))).with_call_limits(3, usize::MAX);
    let (harness, _) = gateway(Some(files), false).await;
    // Turn 1 has files 1 and 2, turn 2 has 3 and 4, the newest turn has 5. A call carries 3: 5, then 4 and 3.
    let input = json!([
        user(&[file_part(&id(1)), file_part(&id(2))]),
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
        user(&[file_part(&id(3)), file_part(&id(4))]),
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
        user(&[file_part(&id(5))]),
    ]);
    let response = create(&harness, input, json!({})).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let sent = upstream_input(&harness).await;
    let sent_text = |item: usize, part: usize| text_of(&sent[item]["content"][part]);
    assert!(sent_text(4, 0).contains("file number 5"));
    assert!(sent_text(2, 0).contains("file number 3"));
    assert!(sent_text(2, 1).contains("file number 4"));
    for part in 0..2 {
        let line = sent_text(0, part);
        assert!(line.starts_with("[file "), "{line}");
        assert!(line.ends_with("sent earlier, not resent]"), "{line}");
        assert!(line.contains("\"notes.txt\""), "{line}");
        assert!(!line.contains("file number"), "{line}");
    }
    // The fence is the first 16 digits of the id's hash.
    assert!(sent_text(0, 0).starts_with("[file 0101010101010101 "));
}

#[tokio::test]
async fn a_byte_budget_cuts_a_call_before_the_count_does() {
    let big = vec![b'a'; 600];
    let list = vec![
        (ACCOUNT, id(1), stored("text/plain", &big)),
        (ACCOUNT, id(2), stored("text/plain", &big)),
    ];
    let files = files_of(FilesMode::Extract, Some(source(list))).with_call_limits(10, 1000);
    let (harness, _) = gateway(Some(files), false).await;
    let input = json!([user(&[file_part(&id(1))]), {"type": "message", "role": "assistant", "content": []}, user(&[file_part(&id(2))])]);
    assert_eq!(create(&harness, input, json!({})).await.status(), 200);
    let sent = upstream_input(&harness).await;
    assert!(text_of(&sent[2]["content"][0]).contains("aaaa"));
    assert!(text_of(&sent[0]["content"][0]).ends_with("sent earlier, not resent]"));
    assert!(text_of(&sent[0]["content"][0]).contains("text/plain"));
}

#[tokio::test]
async fn a_second_turn_by_previous_response_id_reads_from_the_cache() {
    let fake = Arc::new(FakeFileSource::new(vec![(
        ACCOUNT,
        id(1).as_str(),
        stored("text/plain", b"cached notes"),
    )]));
    let cached = Arc::new(CachedFileSource::new(Shared(Arc::clone(&fake))));
    // A chat provider keeps no state, so the stored input is replayed into the next call and its ids resolved again.
    let (harness, _) = gateway(
        Some(files_of(
            FilesMode::Extract,
            Some(cached.clone() as Arc<dyn FileSource>),
        )),
        true,
    )
    .await;
    let first = create(&harness, json!([user(&[file_part(&id(1))])]), json!({})).await;
    assert_eq!(
        first.status(),
        200,
        "{}",
        first.text().await.unwrap_or_default()
    );
    let first: Value = create(&harness, json!([user(&[file_part(&id(1))])]), json!({}))
        .await
        .json()
        .await
        .unwrap();
    let second = create(
        &harness,
        json!([user(&[json!({"type": "input_text", "text": "and again"})])]),
        json!({"previous_response_id": first["id"]}),
    )
    .await;
    assert_eq!(
        second.status(),
        200,
        "{}",
        second.text().await.unwrap_or_default()
    );
    let body = harness
        .stub
        .seen
        .lock()
        .await
        .last()
        .unwrap()
        .body
        .to_string();
    assert!(
        body.contains("cached notes"),
        "the replayed file is read again: {body}"
    );
    // Three calls named the file; the store was asked once.
    assert_eq!(fake.asked().await.len(), 1);
    assert_eq!(cached.held_bytes().await, "cached notes".len());
}

#[tokio::test]
async fn input_tokens_counts_the_resolved_file() {
    let src = source(vec![(
        ACCOUNT,
        id(1),
        stored("text/plain", b"a file that is counted"),
    )]);
    let harness = start(Options {
        models: Some(vec![entry("m-json", "json-model", &["text"])]),
        files: Some(Arc::new(files_of(FilesMode::Extract, Some(src)))),
        supports: vec![adam_gateway::provider::ResponsesEndpoint::InputTokens],
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses/input_tokens",
            &json!({"model": "m-json", "input": [user(&[file_part(&id(1))])]}),
        )
        .send()
        .await
        .unwrap();
    // The stub counts what it is given: its request holds the text, not the id.
    assert_eq!(
        response.status(),
        200,
        "{}",
        response.text().await.unwrap_or_default()
    );
    let body = harness
        .stub
        .seen
        .lock()
        .await
        .last()
        .unwrap()
        .body
        .to_string();
    assert!(body.contains("a file that is counted"), "{body}");
    assert!(!body.contains(&id(1)));
}
