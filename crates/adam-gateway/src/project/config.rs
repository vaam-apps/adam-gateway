//! The `projects` section of the file: off when absent.
//!
//! ```yaml
//! projects:
//!   access: { url: "http://orchestrator.example.invalid:8081", token: { file: /secrets/projects-token } }
//!   internal: { port: 3012 }     # the listener of the internal API (default 3012)
//!   maxInFlight: 8               # the calls one project runs at once (default 8)
//!   ledgerSubject: adam-gateway  # the gateway's name on adam-treasury's `auth.budget_subjects` (default adam-gateway)
//! ```
//!
//! It needs everything that makes a charge whole: `identity.signedAgents` (who signed), `budget.mode: enforce` with
//! `budget.treasury` (may the owner pay), its `debit` (the owner is charged) and `limits` (the cap on calls at once).

use std::net::SocketAddr;
use std::time::Duration;

use adam_service::config::file::{FileError, ProcessResolver, SecretRef, SecretString};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::FileConfig;
use crate::in_flight::MAX_IN_FLIGHT_LIMIT;

/// The default port of the internal listener.
pub const DEFAULT_INTERNAL_PORT: u16 = 3012;
/// The default of `projects.ledgerSubject`.
pub const DEFAULT_LEDGER_SUBJECT: &str = "adam-gateway";
/// The default of `projects.maxInFlight`.
pub const DEFAULT_MAX_IN_FLIGHT: u64 = 8;
/// The default of `projects.access.timeoutMs`.
const DEFAULT_TIMEOUT_MS: u64 = 1000;

/// `projects`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProjectsSection {
    /// Where the orchestrator says who is of a project.
    pub access: AccessSection,
    /// The internal API's listener.
    #[serde(default)]
    pub internal: ProjectsInternalSection,
    /// The most metered calls one project has in flight, all its members together (1 to 1000, default 8). The limit of a month
    /// is passed by at most what these cost.
    pub max_in_flight: Option<u64>,
    /// The name the gateway sets a budget under, listed in adam-treasury's `auth.budget_subjects`. No person may have it. Default
    /// `adam-gateway`.
    pub ledger_subject: Option<String>,
}

/// `projects.access`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AccessSection {
    /// The root URL of the orchestrator's internal listener.
    pub url: String,
    /// The gateway's token there: a mounted file.
    pub token: SecretRef,
    /// The longest a call waits for the answer, milliseconds (1 to 10000, default 1000).
    pub timeout_ms: Option<u64>,
}

/// `projects.internal`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProjectsInternalSection {
    /// Default `0.0.0.0`.
    pub host: Option<String>,
    /// Default 3012.
    pub port: Option<u16>,
}

/// `projects`, resolved.
#[derive(Clone, Debug)]
pub struct ProjectsSettings {
    /// The orchestrator's internal listener.
    pub access_url: String,
    /// The gateway's token there.
    pub access_token: SecretString,
    /// The longest a call waits for the answer.
    pub access_timeout: Duration,
    /// Where the internal API listens.
    pub internal: SocketAddr,
    /// The calls one project runs at once.
    pub max_in_flight: u64,
    /// The gateway's name in the ledger.
    pub ledger_subject: String,
}

fn listener(section: &ProjectsInternalSection) -> Option<SocketAddr> {
    let host = section.host.as_deref().unwrap_or("0.0.0.0");
    let port = section.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    Some(SocketAddr::new(host.parse().ok()?, port))
}

/// The rules of the section.
pub(crate) fn rules(file: &FileConfig) -> Vec<FileError> {
    let mut errors = Vec::new();
    let Some(section) = &file.projects else {
        return errors;
    };
    let mut rule = |at: &str, why: &str| {
        errors.push(FileError::rule(format!("projects{at}"), why.to_owned()));
    };
    if file.identity.signed_agents.is_none() {
        rule(
            "",
            "a project call is a signed agent's: turn on identity.signedAgents",
        );
    }
    let treasury = file.budget.treasury_section();
    if treasury.is_none()
        || file
            .budget
            .mode
            .as_deref()
            .is_some_and(|mode| mode != "enforce")
    {
        rule(
            "",
            "the owner's limits are the ledger's: set budget.mode enforce and budget.treasury",
        );
    }
    if !treasury.is_some_and(|t| t.debit.is_some()) {
        rule(
            "",
            "without budget.treasury.debit nothing is charged to a project's owner and no limit is ever reached",
        );
    }
    if file.limits.is_none() {
        rule(
            "",
            "projects.maxInFlight counts in the Redis of `limits`: set it",
        );
    }
    if !(section.access.url.starts_with("http://") || section.access.url.starts_with("https://")) {
        rule(".access.url", "expected an http:// or https:// address");
    }
    if section
        .access
        .timeout_ms
        .is_some_and(|ms| ms == 0 || ms > 10_000)
    {
        rule(
            ".access.timeoutMs",
            "expected a whole number from 1 to 10000",
        );
    }
    if section
        .max_in_flight
        .is_some_and(|max| max == 0 || max > MAX_IN_FLIGHT_LIMIT)
    {
        rule(".maxInFlight", "expected a whole number from 1 to 1000");
    }
    if section.ledger_subject.as_deref().is_some_and(|name| {
        name.is_empty() || name.len() > 255 || !name.bytes().all(|b| b.is_ascii_graphic())
    }) {
        rule(
            ".ledgerSubject",
            "expected 1 to 255 visible ASCII characters",
        );
    }
    if listener(&section.internal).is_none() {
        rule(".internal.host", "expected an IP address");
    }
    let port = section.internal.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    let own_keys = file.own_keys.as_ref().map(|own| {
        own.internal
            .port
            .unwrap_or(crate::own_keys::config::DEFAULT_INTERNAL_PORT)
    });
    if port == 0
        || port == file.listen.port.unwrap_or(crate::config::DEFAULT_PORT)
        || Some(port) == own_keys
    {
        rule(
            ".internal.port",
            "the internal API listens on a port of its own, from 1 to 65535: the edge must never reach it",
        );
    }
    errors
}

/// The settings of a file whose rules passed; the secret is read.
pub(crate) fn resolve(file: &FileConfig, errors: &mut Vec<FileError>) -> Option<ProjectsSettings> {
    let section = file.projects.as_ref()?;
    let access_token = match section.access.token.resolve(&ProcessResolver) {
        Ok(token) => token,
        Err(FileError::Secret { reason, .. }) => {
            errors.push(FileError::Secret {
                key: "projects.access.token".to_owned(),
                reason,
            });
            return None;
        }
        Err(other) => {
            errors.push(other);
            return None;
        }
    };
    Some(ProjectsSettings {
        access_url: section.access.url.clone(),
        access_token,
        access_timeout: Duration::from_millis(
            section.access.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
        ),
        internal: listener(&section.internal)?,
        max_in_flight: section.max_in_flight.unwrap_or(DEFAULT_MAX_IN_FLIGHT),
        ledger_subject: section
            .ledger_subject
            .clone()
            .unwrap_or_else(|| DEFAULT_LEDGER_SUBJECT.to_owned()),
    })
}
