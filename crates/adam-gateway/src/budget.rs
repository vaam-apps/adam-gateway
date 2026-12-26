//! The balance check (ADR-0058): the port that reads an account's balance, and the gate that decides
//! what to do with its answer. **enforce** refuses an empty balance with 402 and a balance it cannot
//! read with 503 `budget_unavailable` (fail closed). There is no shadow mode: a call is never let
//! through unmetered because the balance is unknown (decision 245 of 2026-11-28). `off` does not
//! ask, and is for a developer's machine.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::GatewayError;
use crate::identity::Caller;
use crate::telemetry::Telemetry;

/// What the gateway does with the balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetMode {
    /// Do not ask.
    Off,
    /// Ask, and refuse (402) or fail closed (503).
    Enforce,
}

impl BudgetMode {
    fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Enforce => "enforce",
        }
    }
}

/// What the balance says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetDecision {
    /// The account may spend.
    Allowed,
    /// The account's balance is spent.
    Exhausted,
    /// The call is of a shared project, and its owner does not pay for it now.
    Project(ProjectStop),
}

/// Why a project's owner does not pay for a call now ([`crate::project`]). Each is a 402: the message waits until the owner
/// raises a limit, adds credit or signs again, or the next month starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectStop {
    /// The project's limit of the month is reached.
    ProjectLimit,
    /// The sender's limit of the month in this project is reached.
    PersonLimit,
    /// The owner's own balance is spent.
    OwnerBalance,
    /// No statement of the owner's holds: they have to sign one.
    PledgeRequired,
}

/// The balance could not be read. Carries nothing the source answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the balance could not be read")]
pub struct BudgetUnavailable;

/// The budget port. Its adapter for a deployment is [`crate::budget_treasury::TreasuryBudget`], adam-treasury's
/// `getAllowed` (ADR-0058, slice 3); which of a person's accounts (whatever currencies it holds) it reads is adam-treasury's choice, not
/// this port's.
#[async_trait]
pub trait BudgetSource: Send + Sync {
    /// Whether `caller` may spend now.
    ///
    /// # Errors
    /// [`BudgetUnavailable`] when the answer is not known.
    async fn check(&self, caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable>;
}

/// The source when the file names none (`budget.treasury` absent): no balance can be read, so with `enforce` every
/// metered call is a 503 `budget_unavailable` (fail closed, ADR-0004). That is the owner's choice, not a fault.
#[derive(Clone, Copy, Debug, Default)]
pub struct Unwired;

#[async_trait]
impl BudgetSource for Unwired {
    async fn check(&self, _caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable> {
        Err(BudgetUnavailable)
    }
}

/// The mode and the source, together.
#[derive(Clone)]
pub struct BudgetGate {
    mode: BudgetMode,
    source: Arc<dyn BudgetSource>,
    telemetry: Telemetry,
}

impl BudgetGate {
    /// A gate over `source`.
    #[must_use]
    pub fn new(mode: BudgetMode, source: Arc<dyn BudgetSource>, telemetry: Telemetry) -> Self {
        Self {
            mode,
            source,
            telemetry,
        }
    }

    /// Let the call through or refuse it.
    ///
    /// # Errors
    /// [`GatewayError::BudgetExhausted`] (enforce, empty balance) or
    /// [`GatewayError::BudgetUnavailable`] (enforce, unreadable balance).
    pub async fn admit(&self, caller: &Caller) -> Result<(), GatewayError> {
        if self.mode == BudgetMode::Off {
            // Nobody asked the owner's budget, so nobody may say the owner pays. The file cannot have both.
            return match caller.project {
                None => Ok(()),
                Some(_) => Err(GatewayError::BudgetUnavailable),
            };
        }
        let decision = self.source.check(caller).await;
        let word = match decision {
            Ok(BudgetDecision::Allowed) => "allowed",
            Ok(BudgetDecision::Exhausted | BudgetDecision::Project(_)) => "exhausted",
            Err(BudgetUnavailable) => "unknown",
        };
        self.telemetry.budget_decision(self.mode.word(), word);
        match decision {
            Ok(BudgetDecision::Allowed) => Ok(()),
            Ok(BudgetDecision::Exhausted) => Err(GatewayError::BudgetExhausted),
            Ok(BudgetDecision::Project(stop)) => Err(GatewayError::ProjectStopped(stop)),
            Err(BudgetUnavailable) => Err(GatewayError::BudgetUnavailable),
        }
    }
}
