//! The owner's statement: "I pay for this project, up to this much a month". Pure: it reads bytes, and asks nobody.
//!
//! It is an untagged `COSE_Sign1` of the prompt envelope's profile (`adam_request_verify::cose`), with the payload attached and
//! a `use` of its own ([`USE_PLEDGE`]), so a pledge never passes as a prompt nor a prompt as a pledge. The payload is
//! deterministic CBOR:
//!
//! `["project-pledge/v1", project id, owner's person id, revision, monthly limit, person limit, currency]`
//!
//! The ids are UUID texts of 36 characters. The limits are millionths of the currency; a person limit of 0 is none, and a
//! monthly limit of 0 ends the pledge. The payload does not name the payer's account: the signer's certificate does.

use adam_request_verify::cbor::{as_int, strict};
use adam_request_verify::cose::{self, sha256};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value;

/// A pledge's `use` in the signature's context (ADR-0034, B3): 2 to 6 are taken.
pub const USE_PLEDGE: i64 = 7;
/// The first element of the payload.
pub const VERSION: &str = "project-pledge/v1";
/// The longest statement read (base64url characters). One is about 330.
pub const MAX_STATEMENT_B64: usize = 1024;
/// How far a revision may be ahead of the statement's own time, seconds: as far as that time may be ahead of the gateway's clock. A
/// revision is the time of signing, and every later statement has to be above it, so an owner who hands the project over must not be
/// able to leave one the next owner cannot pass.
const REVISION_AHEAD_SECS: i64 = 60;

/// A statement that reads. **Its signature is not checked**: [`PledgeVerifier`] does that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pledge {
    /// The project.
    pub project: String,
    /// The owner's id in the project (not an account).
    pub owner_person: String,
    /// A number that only grows over the life of the project.
    pub revision: i64,
    /// The most the project spends in a UTC month, millionths. Zero ends the pledge.
    pub monthly_limit: i64,
    /// The most each person spends in a UTC month, millionths, when the owner set one.
    pub person_limit: Option<i64>,
    /// The currency's code.
    pub currency: String,
    /// The statement as it was signed.
    pub statement: Vec<u8>,
}

impl Pledge {
    /// Read a statement from its base64url text, or `None` for anything that is not exactly one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_STATEMENT_B64 {
            return None;
        }
        let statement = URL_SAFE_NO_PAD.decode(text).ok()?;
        let msg = cose::parse(&statement, true).ok()?;
        let Some(Value::Array(fields)) = strict(msg.payload.as_deref()?) else {
            return None;
        };
        let [
            Value::Text(version),
            Value::Text(project),
            Value::Text(owner_person),
            revision,
            monthly,
            person,
            Value::Text(currency),
        ] = &fields[..]
        else {
            return None;
        };
        let amount = |value: &Value| as_int(value).filter(|n| *n >= 0);
        let (revision, monthly_limit, person_limit) =
            (amount(revision)?, amount(monthly)?, amount(person)?);
        let reads = version == VERSION
            && is_uuid(project)
            && is_uuid(owner_person)
            && (1..=msg.iat.saturating_add(REVISION_AHEAD_SECS)).contains(&revision)
            && currency.len() == 3
            && currency.bytes().all(|b| b.is_ascii_uppercase());
        reads.then(|| Self {
            project: project.clone(),
            owner_person: owner_person.clone(),
            revision,
            monthly_limit,
            person_limit: (person_limit > 0).then_some(person_limit),
            currency: currency.clone(),
            statement,
        })
    }

    /// The statement's name in the ledger: the SHA-256 of its bytes, hex. It holds no personal data and proves which statement
    /// the budget was set from.
    #[must_use]
    pub fn reference(&self) -> String {
        hex::encode(sha256(&self.statement))
    }
}

/// A UUID in its 36-character lowercase form: the one spelling an id has, so two texts never name one project.
#[must_use]
pub fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && uuid::Uuid::parse_str(text).is_ok_and(|id| id.hyphenated().to_string() == text)
}

/// Why a statement's signer could not be named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PledgeError {
    /// The signature, the key or its certificate is refused. A certificate ends days after it was issued, so a statement can
    /// only be checked while its device's certificate is still known.
    Refused,
    /// The keys could not be read.
    Unavailable,
}

/// Names the person whose device signed a statement. [`crate::signed_agents::SignedAgents`] is the adapter: the same key
/// records, denylists and audience as a prompt's.
#[async_trait::async_trait]
pub trait PledgeVerifier: Send + Sync {
    /// The subject of the statement's signer.
    ///
    /// # Errors
    /// [`PledgeError`].
    async fn signer(&self, pledge: &Pledge) -> Result<String, PledgeError>;
}
