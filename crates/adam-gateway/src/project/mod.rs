//! Shared projects: the project's owner pays for what every member sends in it (ADR-AG-0013, proposed). Off when the file has
//! no `projects` section: a call that names a project is then refused, and never charged to its sender instead.
//!
//! A project call is a call of the signed-agent path ([`crate::signed_agents`]) that also carries `Project-Pledge`: a
//! statement the owner's own device signed. It names the project, a monthly limit and a revision ([`pledge`]). Three things
//! must agree before the owner is charged:
//!
//! 1. **The sender signed the message.** The prompt envelope, checked as for every signed call.
//! 2. **The sender belongs to the project, and the chat is the project's.** The orchestrator answers that ([`access`]), and it
//!    gives the project's current statement. The gateway asks on every call and keeps no copy, so a person who leaves the
//!    project stops at their next call.
//! 3. **The owner agreed.** The gateway checks the statement's signature itself when the ledger does not know that revision yet
//!    ([`budget`]), and sets the project's budget in the ledger with the statement's digest. The ledger then refuses any other
//!    owner, currency, revision or digest. So the orchestrator alone cannot make anybody pay.
//!
//! The ledger decides both limits and the owner's balance. A refusal is a 402, so the run waits; no answer is a 503. No path
//! falls back to the sender's account.
//!
//! What the gateway keeps for a project call is kept for the person **in that project** ([`crate::identity::Caller::scope`]):
//! it is never found from the person's own chats, and it does not move when the project gets another owner.

pub mod access;
pub mod budget;
pub mod config;
pub mod internal;
pub mod pledge;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};

use crate::error::GatewayError;
use crate::signed_agents::SignedRefusal;
use access::{AccessQuestion, ProjectAccess};
use pledge::Pledge;

/// The header that carries the owner's signed statement, base64url without padding.
pub const PROJECT_PLEDGE: &str = "project-pledge";

/// Refuse a call that names a project and is not on the signed-agent path, whether that path is on or off: nobody signed for it,
/// and going on would charge the caller's own account.
pub async fn refuse_outside_the_signed_path(request: Request, next: Next) -> Response {
    if request.headers().contains_key(PROJECT_PLEDGE) {
        tracing::info!(reason = "unsigned", "a project call was refused");
        return GatewayError::Signed(SignedRefusal::ProjectRefused).into_response();
    }
    next.run(request).await
}

/// The project a call counts for, and who pays for it. Only [`resolve`] makes one for a real call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectCall {
    /// The account that pays: the owner's subject, as the orchestrator names it and as the ledger's budget must have it.
    pub owner: String,
    /// The owner's current statement. Its signature is checked before the ledger learns of it, not here.
    pub pledge: Pledge,
}

/// Why a call that names a project is refused before the ledger is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectRefusal {
    /// The statement does not read, the person is not of the project, the chat is not the project's, or projects are off.
    Refused,
    /// The project has no statement in force: its owner has not agreed to pay, or ended it.
    NoPledge,
    /// The orchestrator did not answer.
    Unavailable,
}

/// The project of a call: `statement` is the header's value, `thread` the chat the person's signed prompt names and `sender`
/// the person who signed it.
///
/// The header only says which project. The terms are those of the statement the orchestrator holds now, so a limit the owner
/// raised while a run waited counts at once. That statement is not trusted for coming from the orchestrator: the ledger holds
/// the digest of one whose signature the gateway checked.
///
/// # Errors
/// [`ProjectRefusal`].
pub async fn resolve(
    access: &dyn ProjectAccess,
    statement: Option<&str>,
    thread: Option<&str>,
    sender: &str,
) -> Result<ProjectCall, ProjectRefusal> {
    let (Some(named), Some(thread)) = (statement.and_then(Pledge::parse), thread) else {
        return Err(ProjectRefusal::Refused);
    };
    let question = AccessQuestion {
        project: named.project.clone(),
        thread: thread.to_owned(),
        subject: sender.to_owned(),
    };
    let granted = access
        .access(&question)
        .await
        .map_err(|_| ProjectRefusal::Unavailable)?
        .ok_or(ProjectRefusal::Refused)?;
    let current = granted.statement.ok_or(ProjectRefusal::NoPledge)?;
    let pledge = Pledge::parse(&current).ok_or(ProjectRefusal::Refused)?;
    // The statement must be this project's and its present owner's: after a hand-over the former owner's no longer counts.
    if pledge.project != named.project || pledge.owner_person != granted.owner_person {
        return Err(ProjectRefusal::Refused);
    }
    if !crate::identity::usable(&granted.owner_subject) {
        return Err(ProjectRefusal::Refused);
    }
    if pledge.monthly_limit == 0 {
        return Err(ProjectRefusal::NoPledge);
    }
    Ok(ProjectCall {
        owner: granted.owner_subject,
        pledge,
    })
}
