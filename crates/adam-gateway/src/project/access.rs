//! Whether a person may count a chat for a project, asked of the orchestrator on every project call. The gateway keeps no
//! copy of an answer.

use std::time::Duration;

use adam_service::config::file::SecretString;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// The path of the orchestrator's route, on its internal listener.
pub const ACCESS_PATH: &str = "/internal/projects/access";
/// The most an answer may weigh. One is under 2 KiB.
const MAX_ANSWER: usize = 16 * 1024;

/// What is asked: does this chat belong to this project, and may this person write in it?
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessQuestion {
    /// The project, from the statement the call carries.
    #[serde(rename = "projectId")]
    pub project: String,
    /// The chat, from the person's signed prompt.
    #[serde(rename = "threadId")]
    pub thread: String,
    /// The person, from the certificate that signed the prompt.
    pub subject: String,
}

/// A person's access to a project, as the orchestrator states it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    /// The owner's id in the project.
    pub owner_person: String,
    /// The owner's subject at the identity provider: the account that pays.
    pub owner_subject: String,
    /// The owner's current statement, base64url. `None` when there is none.
    pub statement: Option<String>,
}

/// The orchestrator gave no usable answer. Carries nothing it said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the project's access could not be read")]
pub struct AccessUnavailable;

/// The port. No answer is never read as access.
#[async_trait]
pub trait ProjectAccess: Send + Sync {
    /// The access of a person to a project from one chat, or `None` when they have none there.
    ///
    /// # Errors
    /// [`AccessUnavailable`].
    async fn access(&self, question: &AccessQuestion) -> Result<Option<Access>, AccessUnavailable>;
}

/// The adapter of a deployment: one `POST` to the orchestrator's internal listener, with the service's own token.
pub struct HttpProjectAccess {
    client: reqwest::Client,
    url: String,
    token: SecretString,
}

impl std::fmt::Debug for HttpProjectAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpProjectAccess(..)")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    project_id: String,
    owner_person_id: String,
    owner_subject: String,
    #[serde(default)]
    statement: Option<String>,
}

impl HttpProjectAccess {
    /// Ask the orchestrator at `base` (its internal listener's root), giving up after `timeout`.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(base: &str, token: SecretString, timeout: Duration) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                // An answer from anywhere but the address the file names is no answer.
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
            url: format!("{}{ACCESS_PATH}", base.trim_end_matches('/')),
            token,
        })
    }
}

#[async_trait]
impl ProjectAccess for HttpProjectAccess {
    async fn access(&self, question: &AccessQuestion) -> Result<Option<Access>, AccessUnavailable> {
        // The words name the failure and never an id, the address or the body.
        let failed = |reason: &'static str| {
            tracing::warn!(reason, "the orchestrator did not say who is of a project");
            AccessUnavailable
        };
        let mut response = self
            .client
            .post(&self.url)
            .bearer_auth(self.token.expose())
            .json(question)
            .send()
            .await
            .map_err(|_| failed("no answer"))?;
        match response.status().as_u16() {
            200 => {}
            404 => return Ok(None),
            401 | 403 => return Err(failed("the gateway's token was refused")),
            _ => return Err(failed("an unexpected status")),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| failed("a cut answer"))? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(failed("an answer over the limit"));
            }
            body.extend_from_slice(&chunk);
        }
        let answer: Answer =
            serde_json::from_slice(&body).map_err(|_| failed("an answer that does not read"))?;
        if answer.project_id != question.project {
            return Err(failed("an answer about another project"));
        }
        Ok(Some(Access {
            owner_person: answer.owner_person_id,
            owner_subject: answer.owner_subject,
            statement: answer.statement,
        }))
    }
}
