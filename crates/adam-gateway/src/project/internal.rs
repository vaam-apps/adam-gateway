//! The internal API of the projects (`/internal/projects/...`): two routes, one caller, the orchestrator. It is served as the own
//! keys' internal API is ([`crate::own_keys::internal`]): on a listener the edge never reaches, for the orchestrator's workload
//! signature alone, with CBOR both ways and failures as `{class, message}`.
//!
//! | Route | Body | Answer |
//! |---|---|---|
//! | `PUT /internal/projects/{project}/pledge` | `{statement, ownerSubject}` | 204: the ledger holds the owner's terms |
//! | `GET /internal/projects/{project}/usage?ownerSubject=&currency=&month=YYYY-MM` | none | `{people: [{subject, amountMicros}]}` |
//!
//! The orchestrator sends a statement here as soon as it takes one, while the device's certificate can still be checked. The
//! gateway checks the signature all the same: this route sets no term the owner did not sign.

use std::sync::Arc;

use adam_billing::{BudgetMonth, ErrorClass};
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, put};
use axum::{Extension, Router};
use serde_json::{Value, json};

use super::budget::{KeepError, ProjectLedger};
use super::pledge::{Pledge, is_uuid};
use crate::own_keys::internal::{
    Authenticator, Inner, admit_signed, cbor, failure, no_content, read,
};

#[derive(Clone)]
struct Shared {
    ledger: ProjectLedger,
    auth: Arc<dyn Authenticator>,
}

/// The router of the internal listener.
pub fn router(ledger: ProjectLedger, auth: Arc<dyn Authenticator>) -> Router {
    let state = Shared { ledger, auth };
    Router::new()
        .route("/internal/projects/{project}/pledge", put(keep))
        .route("/internal/projects/{project}/usage", get(usage))
        .layer(axum::middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}

async fn admit(State(state): State<Shared>, request: Request, next: Next) -> Response {
    admit_signed(state.auth.as_ref(), request, next).await
}

fn bad_request() -> Response {
    failure(StatusCode::BAD_REQUEST, "bad_request")
}

async fn keep(
    State(state): State<Shared>,
    Path(project): Path<String>,
    Extension(kind): Extension<Inner>,
    body: Body,
) -> Response {
    let body = read(&kind, body).await;
    let text = |name: &str| {
        body.as_ref()
            .and_then(|b| b.get(name))
            .and_then(Value::as_str)
    };
    let (Some(statement), Some(owner)) = (text("statement"), text("ownerSubject")) else {
        return bad_request();
    };
    let Some(pledge) = Pledge::parse(statement).filter(|p| p.project == project) else {
        return bad_request();
    };
    if !crate::identity::usable(owner) {
        return bad_request();
    }
    match state.ledger.keep(owner, &pledge).await {
        Ok(()) => no_content(),
        Err(KeepError::Refused) => failure(StatusCode::UNPROCESSABLE_ENTITY, "pledge_refused"),
        Err(KeepError::Stale) => failure(StatusCode::CONFLICT, "stale_revision"),
        Err(KeepError::Unavailable) => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageQuery {
    owner_subject: String,
    currency: String,
    month: String,
}

/// `YYYY-MM`, exactly.
fn month_of(text: &str) -> Option<(i32, u32)> {
    let (year, month) = text.split_once('-')?;
    let digits = |t: &str, n: usize| t.len() == n && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(year, 4) || !digits(month, 2) {
        return None;
    }
    let (year, month) = (year.parse().ok()?, month.parse().ok()?);
    ((1970..=9999).contains(&year) && (1..=12).contains(&month)).then_some((year, month))
}

async fn usage(
    State(state): State<Shared>,
    Path(project): Path<String>,
    query: Result<Query<UsageQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return bad_request();
    };
    let currency_reads =
        query.currency.len() == 3 && query.currency.bytes().all(|b| b.is_ascii_uppercase());
    let Some((year, month)) = month_of(&query.month) else {
        return bad_request();
    };
    if !is_uuid(&project) || !currency_reads || !crate::identity::usable(&query.owner_subject) {
        return bad_request();
    }
    let month = BudgetMonth {
        budget: project,
        owner: query.owner_subject,
        currency: query.currency,
        year,
        month,
    };
    match state.ledger.usage(&month).await {
        Ok(spends) => {
            let people: Vec<Value> = spends
                .iter()
                .map(|s| json!({"subject": s.member, "amountMicros": s.amount_micros}))
                .collect();
            cbor(StatusCode::OK, &json!({"people": people}))
        }
        Err(error) if error.class() == ErrorClass::Invalid => bad_request(),
        Err(_) => failure(StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable"),
    }
}
