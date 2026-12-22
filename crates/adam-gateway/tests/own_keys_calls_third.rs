//! The call path of a person's own model, third round (the second review): what a cut stream counts, what a completed answer
//! without a count counts, files and images, a key replaced during a call, a cap lowered during a call, and what is not sent on.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{KeyState, OwnKeyDirectory};
use futures_util::StreamExt as _;
use own_calls_support::*;
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";

fn input_tokens(input: &str) -> u64 {
    input.len().div_ceil(4) as u64
}

async fn anthropic_rig(cap: Option<u64>) -> Rig {
    let r = rig().await;
    r.vault.put(VID, OwnProvider::Anthropic, 1, KEY).await;
    r.dir
        .put(
            ALICE,
            OwnProvider::Anthropic,
            &entry(
                OwnProvider::Anthropic,
                &["big", "ok", "err", "nocount"],
                1,
                cap,
            ),
        )
        .await
        .unwrap();
    r
}

/// A streamed call whose client leaves once `bytes` of the answer have come.
async fn leave_after(r: &Rig, model: &str, bytes: usize) -> u16 {
    let response = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there", "stream": true}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    if status != 200 {
        return status;
    }
    let mut body = response.bytes_stream();
    let mut seen = 0;
    while let Some(Ok(chunk)) = body.next().await {
        seen += chunk.len();
        if seen >= bytes {
            break;
        }
    }
    status
}

/// SECURITY (1). A stream that is cut counts what it streamed: Anthropic's opening count is the input, never the final one.
/// With a cap of 1000, a caller who leaves each stream after 40,000 bytes is stopped by the second call.
#[tokio::test]
async fn a_cut_anthropic_stream_counts_its_text_and_the_cap_holds() {
    let r = anthropic_rig(Some(1000)).await;
    let model = name(OwnProvider::Anthropic, "big");
    assert_eq!(leave_after(&r, &model, 40_000).await, 200);
    // The 40,000 bytes are 10,000 tokens, more than the cap, however the stream ended.
    let counted = r.wait_day_tokens(OwnProvider::Anthropic, 1000).await;
    assert!(
        counted >= 1000,
        "the text streamed was not counted: {counted}"
    );
    let second = r.responses(&model, true).await;
    assert_eq!(second.status, 429, "{}", second.text);
}

/// SECURITY (1). An answer that ends in an error after text, and a tool call's arguments, are counted like text.
#[tokio::test]
async fn an_error_after_text_and_tool_arguments_are_counted() {
    // Anthropic: an error event after 10 bytes of text.
    let r = anthropic_rig(None).await;
    let _ = r
        .responses(&name(OwnProvider::Anthropic, "err"), true)
        .await;
    let want = input_tokens("hello there").max(100) + 3;
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Anthropic, want).await,
        want,
        "an error after text"
    );
    // OpenAI: `response.failed` after 10 bytes of text.
    let r = rig().await;
    let _ = r
        .responses(&name(OwnProvider::Openai, "efailed"), true)
        .await;
    let want = input_tokens("hello there") + 3;
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, want).await,
        want,
        "response.failed"
    );
    // A tool call with 400 bytes of arguments, and then the stream breaks.
    let r = rig().await;
    let _ = r.responses(&name(OwnProvider::Openai, "tool"), true).await;
    let want = input_tokens("hello there") + 101;
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, want).await,
        want,
        "tool-call arguments"
    );
}

/// SECURITY (1). A completed answer without a usable count counts its booking and its text, whole and streamed.
#[tokio::test]
async fn a_completed_answer_without_a_count_counts_its_text_too() {
    for stream in [false, true] {
        let r = rig().await;
        let reply = r
            .responses(&name(OwnProvider::Openai, "nocount"), stream)
            .await;
        assert_eq!(reply.status, 200);
        let want = input_tokens("hello there") + 3;
        assert_eq!(
            r.wait_day_tokens(OwnProvider::Openai, want).await,
            want,
            "stream={stream}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            r.day_tokens(OwnProvider::Openai).await,
            want,
            "stream={stream}: settled once"
        );
    }
}

/// (3) The marker of an unreadable count stays inside the gateway: not in a platform answer, whole or streamed.
#[tokio::test]
async fn a_platform_answer_with_a_corrupt_count_has_no_new_member() {
    use adam_gateway::tokens::Usage;
    let usage =
        Usage::from_chat(&json!({"prompt_tokens": -5, "completion_tokens": 7, "total_tokens": 2}))
            .unwrap();
    assert!(usage.unreadable);
    let rendered = usage.to_responses_json();
    assert!(rendered.get("unreadable").is_none(), "{rendered}");
    assert_eq!(
        rendered["output_tokens"], 7,
        "the platform is charged what it always was"
    );
}

/// SECURITY (5). Files and images are not free: a file counts its bytes over 4, an image a flat amount.
#[tokio::test]
async fn a_file_and_an_image_are_booked() {
    use base64::Engine as _;
    let r = rig().await;
    let model = name(OwnProvider::Openai, "nocount");
    let megabyte = vec![b'a'; 1 << 20];
    let data = base64::engine::general_purpose::STANDARD.encode(&megabyte);
    let reply = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": model, "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "read"},
                {"type": "input_file", "filename": "a.pdf", "file_data": format!("data:application/pdf;base64,{data}")}]}]}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let counted = r.wait_day_tokens(OwnProvider::Openai, 262_144).await;
    assert!(counted >= 262_144, "a 1 MB file counted {counted}");

    let r = rig().await;
    let reply = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": model, "input": [{"role": "user", "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let counted = r.wait_day_tokens(OwnProvider::Openai, 1000).await;
    assert!(counted >= 1000, "an image counted {counted}");
}

/// SECURITY (6). A key forgotten and added again at the same version during a call is another key: the old call's correction does not
/// touch its counter.
#[tokio::test]
async fn a_key_forgotten_and_added_again_during_a_call_keeps_its_own_counter() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let replacing = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.keys.forget(ALICE, "openai").await.unwrap();
        let (_, stamp) = r.dir.get_stamped(ALICE, OwnProvider::Openai).await.unwrap();
        let again = entry(OwnProvider::Openai, &["ok", "gate", "g401"], 1, None);
        assert!(
            r.dir
                .put_checked(ALICE, OwnProvider::Openai, &stamp, &again)
                .await
                .unwrap()
        );
        r.dir
            .add_tokens(
                ALICE,
                OwnProvider::Openai,
                &model,
                "20261222",
                "2026-12",
                3000,
            )
            .await
            .unwrap();
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, replacing);
    assert_eq!(reply.status, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The day's counter is the person's and the provider's, not the entry's: a forget keeps it, so the old call's booking (3) stays, the
    // 3000 are added to it, and the call's correction (147) lands on the same counter.
    assert_eq!(
        r.day_tokens(OwnProvider::Openai).await,
        3150,
        "the counter of the day carries on across the forget"
    );
}

/// SECURITY (6). The late 401 of the old key never refuses the key that came after it, at the same version.
#[tokio::test]
async fn a_late_refusal_of_a_forgotten_key_leaves_the_new_key_ready() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "g401");
    let calling = async { r.responses(&model, false).await };
    let replacing = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.keys.forget(ALICE, "openai").await.unwrap();
        let (_, stamp) = r.dir.get_stamped(ALICE, OwnProvider::Openai).await.unwrap();
        let again = entry(OwnProvider::Openai, &["ok", "gate", "g401"], 1, None);
        assert!(
            r.dir
                .put_checked(ALICE, OwnProvider::Openai, &stamp, &again)
                .await
                .unwrap()
        );
        r.fake.open();
    };
    let (old, ()) = tokio::join!(calling, replacing);
    assert_eq!(old.status, 403);
    let held = r
        .dir
        .get(ALICE, OwnProvider::Openai)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        KeyState::Ready,
        "the new key was refused by the old one's 401"
    );
}

/// SECURITY (7). The cap that holds is the one the booking reads, not the one read before the history and the files were loaded.
#[tokio::test]
async fn a_cap_lowered_after_the_call_was_admitted_holds_at_the_booking() {
    let r = rig().await;
    r.dir
        .add_tokens(
            ALICE,
            OwnProvider::Openai,
            "own.openai.ok",
            "20261222",
            "2026-12",
            100,
        )
        .await
        .unwrap();
    r.meter
        .lower_cap_on_reserve
        .store(50, std::sync::atomic::Ordering::SeqCst);
    let reply = r.responses(&ok_name(), false).await;
    assert_eq!(reply.status, 429, "{}", reply.text);
    assert_eq!(r.fake.hits(), 0, "the provider was not asked");
}

fn ok_name() -> String {
    name(OwnProvider::Openai, "ok")
}

/// (8) The caller's headers are not sent on to the provider.
#[tokio::test]
async fn the_callers_headers_are_not_sent_to_the_provider() {
    let r = rig().await;
    let reply = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .header("openai-beta", "assistants=v2")
        .header(
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        )
        .header("x-request-id", "caller-id-1")
        .json(&json!({"model": ok_name(), "input": "hello there"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    let seen = r.fake.seen.lock().await.clone();
    for (name, value) in &seen[0].headers {
        for banned in [
            "openai-beta",
            "traceparent",
            "x-request-id",
            "x-edge",
            "x-account",
        ] {
            assert!(!name.starts_with(banned), "{name}: {value}");
        }
        assert!(
            !value.contains("caller-id-1") && !value.contains("assistants"),
            "{name}: {value}"
        );
    }
}

/// (8) Two calls racing between the early check and the booking: the booking holds the cap, so one is served and one is refused.
#[tokio::test]
async fn two_calls_racing_for_one_cap_are_one_served_and_one_refused() {
    let r = rig().await;
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(150))
        .await
        .unwrap();
    let big = "x".repeat(800);
    let call = || async {
        r.call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": ok_name(), "input": big}),
        )
        .await
        .status
    };
    let (a, b) = tokio::join!(call(), call());
    let mut statuses = [a, b];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 429]);
    assert_eq!(
        r.fake.hits(),
        1,
        "the refused call never reached the provider"
    );
    let _: Value = json!(null);
}
