//! The call path of a person's own model, fourth round (the second re-run of the attacks): a re-check during a call, every kind of
//! content that reaches a caller, two calls booking together, a platform answer with a corrupt count, and `background` written twice.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{KeyState, MemoryDirectory, OwnKeyDirectory};
use common::Options;
use futures_util::StreamExt as _;
use own_calls_support::*;
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";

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

async fn with_models(provider: OwnProvider, ids: &[&str], cap: Option<u64>) -> Rig {
    let r = rig().await;
    r.vault.put(VID, provider, 1, KEY).await;
    r.dir
        .put(ALICE, provider, &entry(provider, ids, 1, cap))
        .await
        .unwrap();
    r
}

/// Store the same key again, as a check that passed does, at `version`.
async fn recheck(r: &Rig, version: u64) {
    let (_, stamp) = r.dir.get_stamped(ALICE, OwnProvider::Openai).await.unwrap();
    let again = entry(OwnProvider::Openai, &["ok", "gate", "g401"], version, None);
    assert!(
        r.dir
            .put_checked(ALICE, OwnProvider::Openai, &stamp, &again)
            .await
            .unwrap()
    );
}

async fn wait_for_the_provider(r: &Rig) {
    for _ in 0..500 {
        if r.fake.hits() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// SECURITY (1). A check of the same key during a call does not take the call's correction away: the call counts its tokens and its
/// `served`, and the replacement of the key by a new version does not matter to it.
#[tokio::test]
async fn a_recheck_during_a_call_keeps_the_calls_correction() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let checking = async {
        wait_for_the_provider(&r).await;
        recheck(&r, 2).await;
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, checking);
    assert_eq!(reply.status, 200);
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, 150).await,
        150,
        "the correction was lost to the check"
    );
    assert_eq!(r.dir.served(ALICE, "2026-12").await.unwrap()[&model], 150);
}

/// SECURITY (1). A late 401 of version 1 does not refuse version 2 that a check stored meanwhile, though it is the same key entry.
#[tokio::test]
async fn a_late_refusal_after_a_recheck_leaves_the_new_version_ready() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "g401");
    let calling = async { r.responses(&model, false).await };
    let checking = async {
        wait_for_the_provider(&r).await;
        recheck(&r, 2).await;
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, checking);
    assert_eq!(reply.status, 403);
    let held = r
        .dir
        .get(ALICE, OwnProvider::Openai)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((held.version, held.state), (2, KeyState::Ready));
}

/// The entry's id: a check keeps it, a forget is what makes a new one. The same in the memory directory as in Redis
/// (`own_keys_redis_calls.rs`).
#[tokio::test]
async fn a_check_keeps_the_entrys_id_and_a_forget_makes_a_new_one() {
    let dir = MemoryDirectory::new();
    let p = OwnProvider::Openai;
    let store = |version| entry(p, &["ok"], version, None);
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.put_checked("a", p, &stamp, &store(1)).await.unwrap());
    let first = dir.get("a", p).await.unwrap().unwrap().eid;
    assert!(!first.is_empty());
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.put_checked("a", p, &stamp, &store(2)).await.unwrap());
    assert_eq!(dir.get("a", p).await.unwrap().unwrap().eid, first);
    dir.remove("a", p).await.unwrap();
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.put_checked("a", p, &stamp, &store(2)).await.unwrap());
    assert_ne!(dir.get("a", p).await.unwrap().unwrap().eid, first);
}

/// SECURITY (2). Every kind of content that reaches a caller counts its bytes, on the Responses wire: the caller who leaves has them.
/// The kinds are listed here once; a type the code does not know (`something_new`) counts its bytes too, not 0.
#[tokio::test]
async fn every_kind_of_content_on_the_responses_wire_counts_its_bytes() {
    for kind in [
        "argsdelta",
        "refusal",
        "custom",
        "mcp",
        "reasoning",
        "summary",
        "transcript",
        "unknown",
    ] {
        let r = rig().await;
        let model = name(OwnProvider::Openai, kind);
        assert_eq!(leave_after(&r, &model, 40_000).await, 200, "{kind}");
        // 40,000 bytes are 10,000 tokens.
        let counted = r.wait_day_tokens(OwnProvider::Openai, 10_000).await;
        assert!(counted >= 10_000, "{kind}: counted {counted}");
    }
}

/// A streamed call whose client leaves after the provider has sent all it will send before the gate: what the gateway holds back (a
/// tool call's arguments) never reached the caller.
async fn leave_when_the_provider_is_done(r: &Rig, model: &str) {
    let hits = r.fake.hits();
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
    assert_eq!(response.status(), 200);
    for _ in 0..500 {
        if r.fake.hits() > hits {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    drop(response);
}

/// SECURITY (2, 3). The arguments of a tool call that the provider is still writing count, on the wires that hold them back: the
/// caller who leaves never saw them, and the provider produced them. Thinking counts too.
#[tokio::test]
async fn partial_tool_arguments_and_thinking_count_on_the_translated_wires() {
    for id in ["bigtool", "bigthink"] {
        let r = with_models(OwnProvider::Anthropic, &[id], None).await;
        leave_when_the_provider_is_done(&r, &name(OwnProvider::Anthropic, id)).await;
        let counted = r.wait_day_tokens(OwnProvider::Anthropic, 10_000).await;
        assert!(counted >= 10_000, "anthropic {id}: counted {counted}");
    }
    let r = with_models(OwnProvider::Mistral, &["bigtool"], None).await;
    leave_when_the_provider_is_done(&r, &name(OwnProvider::Mistral, "bigtool")).await;
    let counted = r.wait_day_tokens(OwnProvider::Mistral, 10_000).await;
    assert!(counted >= 10_000, "chat tool arguments: counted {counted}");
}

/// SECURITY (2). Arguments sent as deltas and then as the finished item count once.
#[tokio::test]
async fn arguments_as_deltas_and_as_the_finished_item_count_once() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "argsboth");
    let reply = r.responses(&model, true).await;
    assert_eq!(reply.status, 200);
    // 400 bytes of arguments and the function's name ("f"): 401 bytes, once.
    let want = "hello there".len().div_ceil(4) as u64 + 101;
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, want).await, want);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        r.day_tokens(OwnProvider::Openai).await,
        want,
        "counted twice"
    );
}

/// SECURITY (6). Two calls that both passed the early check and book together: the cap in the booking lets one through. With the
/// barrier, the second call cannot see the first one's booking before its own.
#[tokio::test]
async fn two_calls_booking_together_are_one_served_and_one_refused() {
    let r = rig().await;
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(150))
        .await
        .unwrap();
    *r.meter.reserve_barrier.lock().await = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let big = "x".repeat(800);
    let call = || async {
        r.call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": name(OwnProvider::Openai, "ok"), "input": big}),
        )
        .await
        .status
    };
    let (a, b) = tokio::join!(call(), call());
    let mut statuses = [a, b];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 429], "the cap was not in the booking");
    assert_eq!(r.fake.hits(), 1);
}

/// (7) A platform answer from a provider whose count cannot be read: no new member in the answer, whole or streamed, and the numbers
/// the platform is charged are the ones it always was.
#[tokio::test]
async fn a_platform_answer_with_a_corrupt_count_has_no_new_member_end_to_end() {
    use adam_gateway::chat::ChatFlavour;
    let harness = common::start(Options {
        chat: Some(ChatFlavour::default()),
        models: Some(vec![common::entry("m-bad", "badusage-model", &["text"])]),
        ..Options::default()
    })
    .await;
    for stream in [false, true] {
        let reply = harness
            .post(
                RESPONSES,
                &json!({"model": "m-bad", "input": "hi", "stream": stream}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        let text = reply.text().await.unwrap();
        assert!(!text.contains("unreadable"), "stream={stream}: {text}");
        assert!(
            text.contains("\"output_tokens\":7"),
            "stream={stream}: {text}"
        );
    }
}

/// `background` written twice reaches the parser's last value, and an own model refuses it, over HTTP and over the WebSocket.
#[tokio::test]
async fn an_own_model_refuses_background_written_twice() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let r = rig_with(
        Duration::from_secs(60),
        Options {
            responses: Some(Arc::new(adam_gateway::store::MemoryResponseStore::new(
                adam_gateway::store::DEFAULT_RETENTION,
            ))),
            ..Options::default()
        },
        true,
    )
    .await;
    let model = name(OwnProvider::Openai, "ok");
    for body in [
        format!(r#"{{"model":"{model}","input":"hi","background":false,"background":true}}"#),
        format!(r#"{{"background":false,"model":"{model}","input":"hi","background":true}}"#),
    ] {
        let reply = r
            .harness
            .client
            .post(format!("{}{RESPONSES}", r.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", ALICE)
            .header("x-edge-sub", ALICE)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let answer: Value = reply.json().await.unwrap();
        assert_eq!(status, 400, "{body}: {answer}");
        assert_eq!(answer["error"]["code"], "own_model_unsupported", "{body}");
    }
    assert_eq!(r.fake.hits(), 0);
    assert_eq!(r.day_tokens(OwnProvider::Openai).await, 0);
    // The WebSocket: the frame is parsed as the HTTP body is, and `background` is refused there for every model.
    let url = format!("{}{RESPONSES}", r.harness.base.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("x-edge-verified", "1".parse().unwrap());
    headers.insert("x-account-id", ALICE.parse().unwrap());
    headers.insert("x-edge-sub", ALICE.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    for frame in [
        format!(
            r#"{{"type":"response.create","model":"{model}","input":"hi","background":false,"background":true}}"#
        ),
        format!(
            r#"{{"background":false,"type":"response.create","model":"{model}","input":"hi","background":true}}"#
        ),
    ] {
        socket.send(Message::text(frame.clone())).await.unwrap();
        let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(5), socket.next()).await
        else {
            panic!("no answer to {frame}");
        };
        let answer = serde_json::from_str::<Value>(text.as_str()).unwrap();
        assert_eq!(answer["type"], "error", "{frame}: {answer}");
        assert_eq!(answer["status"], 400, "{frame}: {answer}");
    }
    assert_eq!(r.fake.hits(), 0);
    assert_eq!(r.day_tokens(OwnProvider::Openai).await, 0);
}
