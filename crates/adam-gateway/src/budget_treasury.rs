//! The balance source of slice 3 (ADR-0058): adam-treasury's `getAllowed`, asked through the repository's adam-treasury port
//! ([`adam_billing`], ADR-0052) in adam-treasury's headers mode (`auth.mode: headers`, adam-treasury ADR 0016): no token.
//!
//! * **Who is asked about.** The caller's account id, the value of the edge's `x-account-id`. The edge stamps it with
//!   the value of `x-edge-sub`, the person's `sub` at the identity provider (ADR-0058, decision 1), so the same id is the owner and
//!   the member. It is forwarded as adam-treasury's two headers (`x-account-id`, `x-edge-sub`) and given as the `owner`
//!   and `member` arguments, which adam-treasury requires to equal the headers. It is the id the usage event books the
//!   spend to (`usage.rs`, `account_id`), and the owner commerce credits a top-up to.
//! * **In which currency.** None is sent: adam-treasury chooses it from the owner's accounts by its own configuration
//!   (adam-treasury ADR 0017; the owner's decision of 2026-12-02). An owner with no account at all is refused.
//! * **The answer.** Allowed passes. Refused (`balance`, `debt_limit`, `member_cap`, `unknown_account`: adam-treasury's
//!   checks) is a 402. No answer within the timeout, an error, or an answer that does not read as a verdict is a 503
//!   `budget_unavailable`: fail closed (ADR-0004). A 4xx (adam-treasury refusing the headers or the arguments) means the
//!   deployment is wrong; it is a 503 too, with a log line. The whole check is bounded by one timeout, and nothing is
//!   retried.
//! * **Nothing is cached.** Every call asks again (ADR-0058 allows no cache of a verdict), so a refusal holds from the
//!   next call.

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{Allowed, Billing, Caller as BillingCaller, ErrorClass, Stamp};
use async_trait::async_trait;

use crate::budget::{BudgetDecision, BudgetSource, BudgetUnavailable};
use crate::identity::Caller;

/// The default of `budget.treasury.timeoutMs`: the longest a model call waits for its balance.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2000);

/// [`BudgetSource`] over adam-treasury's `getAllowed`.
pub struct TreasuryBudget {
    billing: Arc<dyn Billing>,
    timeout: Duration,
}

impl std::fmt::Debug for TreasuryBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreasuryBudget")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl TreasuryBudget {
    /// Ask `billing` about the caller's account, giving up after `timeout`.
    #[must_use]
    pub fn new(billing: Arc<dyn Billing>, timeout: Duration) -> Self {
        Self { billing, timeout }
    }
}

#[async_trait]
impl BudgetSource for TreasuryBudget {
    async fn check(&self, caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable> {
        // A project call is never answered from the sender's account: `project::budget::ProjectBudget` asks for it.
        if caller.project.is_some() {
            return Err(BudgetUnavailable);
        }
        let id = &caller.account_id;
        let who = BillingCaller::Edge(Stamp {
            owner: id.clone(),
            subject: id.clone(),
        });
        let ask = self.billing.allowed(&who, id, None, id);
        match tokio::time::timeout(self.timeout, ask).await {
            Ok(Ok(Allowed::Yes)) => Ok(BudgetDecision::Allowed),
            Ok(Ok(Allowed::Refused(check))) => {
                // A fixed word of adam-treasury's (`balance`, `debt_limit`, `member_cap`, `unknown_account`), never an
                // amount or an id.
                tracing::debug!(check, "adam-treasury refused the spend");
                Ok(BudgetDecision::Exhausted)
            }
            Ok(Err(error)) if error.class() == ErrorClass::Unavailable => {
                tracing::warn!(
                    class = error.word(),
                    "the balance could not be read from adam-treasury"
                );
                Err(BudgetUnavailable)
            }
            Ok(Err(error)) => {
                // A 4xx or an answer that is not a verdict: adam-treasury is reachable but the two disagree. In a
                // deployment that is configuration (adam-treasury not in `auth.mode: headers`, other header names, a
                // contract drift), never the caller's doing.
                tracing::error!(
                    class = error.word(),
                    rule = error.rule(),
                    "adam-treasury refused the balance check: check its auth.mode and the gateway's configuration"
                );
                Err(BudgetUnavailable)
            }
            Err(_elapsed) => {
                tracing::warn!(
                    timeout_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
                    "adam-treasury did not answer the balance check in time"
                );
                Err(BudgetUnavailable)
            }
        }
    }
}
