//! The port that says who is of a shared project (`projects.access`): the suite every adapter runs, and what the HTTP adapter
//! does with an orchestrator that answers badly or not at all.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::project::access::{
    ACCESS_PATH, Access, AccessQuestion, AccessUnavailable, HttpProjectAccess, ProjectAccess as _,
};
use adam_gateway::testkit::FakeProjectAccess;
use adam_service::config::file::SecretString;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde_json::{Value, json};

const PROJECT: &str = "00000000-0000-4000-8000-000000000001";

fn question() -> AccessQuestion {
    AccessQuestion {
        project: PROJECT.to_owned(),
        thread: "thread-1".to_owned(),
        subject: "member".to_owned(),
    }
}

fn granted() -> Access {
    Access {
        owner_person: "owner-person".to_owned(),
        owner_subject: "owner".to_owned(),
        statement: Some("c3RhdGVtZW50".to_owned()),
    }
}

async fn fake() -> Arc<FakeProjectAccess> {
    let fake = FakeProjectAccess::new();
    fake.answer(question(), Some(granted())).await;
    fake
}

/// An orchestrator that answers with `reply`, and the adapter that asks it.
async fn http(reply: fn(&HeaderMap, Value) -> Response) -> HttpProjectAccess {
    let app = Router::new().route(
        ACCESS_PATH,
        axum::routing::post(
            move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                reply(&headers, body)
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    adapter(&base)
}

fn adapter(base: &str) -> HttpProjectAccess {
    HttpProjectAccess::new(
        base,
        SecretString::new("the-token".to_owned()),
        Duration::from_millis(500),
    )
    .unwrap()
}

/// What an orchestrator that knows one member answers.
fn orchestrator(headers: &HeaderMap, body: Value) -> Response {
    if headers.get("authorization").unwrap() != "Bearer the-token" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body != json!({"projectId": PROJECT, "threadId": "thread-1", "subject": "member"}) {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(json!({
        "projectId": PROJECT, "personId": "member-person", "role": "member", "ownerPersonId": "owner-person",
        "ownerSubject": "owner", "readers": "project", "statement": "c3RhdGVtZW50"
    }))
    .into_response()
}

adam_gateway::project_access_conformance!(
    the_fake_conforms,
    access = fake().await,
    question = question(),
    granted = granted(),
);

adam_gateway::project_access_conformance!(
    the_http_adapter_conforms,
    access = http(orchestrator).await,
    question = question(),
    granted = granted(),
);

#[tokio::test]
async fn an_answer_that_is_not_one_is_never_access() {
    let replies: [fn(&HeaderMap, Value) -> Response; 6] = [
        |_, _| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |_, _| StatusCode::UNAUTHORIZED.into_response(),
        |_, _| (StatusCode::FOUND, [("location", "/elsewhere")]).into_response(),
        |_, _| "not json".into_response(),
        |_, _| "x".repeat(20_000).into_response(),
        // About another project than the one asked.
        |_, _| {
            axum::Json(json!({"projectId": "other", "ownerPersonId": "p", "ownerSubject": "o"}))
                .into_response()
        },
    ];
    for (index, reply) in replies.into_iter().enumerate() {
        assert_eq!(
            http(reply).await.access(&question()).await,
            Err(AccessUnavailable),
            "reply {index}"
        );
    }
    assert_eq!(
        adapter("http://127.0.0.1:1").access(&question()).await,
        Err(AccessUnavailable),
        "nobody listens"
    );
}

#[tokio::test]
async fn a_project_with_no_statement_is_an_answer() {
    let access = http(|_, _| {
        axum::Json(json!({"projectId": PROJECT, "ownerPersonId": "p", "ownerSubject": "o", "statement": null}))
            .into_response()
    })
    .await;
    let answer = access.access(&question()).await.unwrap().unwrap();
    assert_eq!(answer.statement, None);
}
