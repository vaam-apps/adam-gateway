//! A project's budget in the ledger: whether the owner pays for this call now, and how the ledger learns the owner's terms.

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{
    Allowed, Billing, BillingError, BudgetMonth, BudgetQuestion, BudgetTerms,
    Caller as BillingCaller, ErrorClass, MemberSpend, Stamp,
};
use async_trait::async_trait;

use super::ProjectCall;
use super::pledge::{Pledge, PledgeError, PledgeVerifier};
use crate::budget::{BudgetDecision, BudgetSource, BudgetUnavailable, ProjectStop};
use crate::identity::Caller;

/// Why a statement was not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepError {
    /// Its signature does not hold, its signer is not the owner, or the ledger does not take its terms.
    Refused,
    /// The ledger holds a higher revision, or this one with other terms.
    Stale,
    /// The keys or the ledger did not answer.
    Unavailable,
}

/// The ledger's budgets of projects, set only from statements whose signature holds.
#[derive(Clone)]
pub struct ProjectLedger {
    billing: Arc<dyn Billing>,
    verifier: Arc<dyn PledgeVerifier>,
    subject: Arc<str>,
}

fn stamp(owner: &str, subject: &str) -> BillingCaller {
    BillingCaller::Edge(Stamp {
        owner: owner.to_owned(),
        subject: subject.to_owned(),
    })
}

impl ProjectLedger {
    /// Budgets in `billing`, from statements `verifier` names the signer of. `subject` is the gateway's own name in the ledger, which
    /// takes a budget from the services it lists and from nobody else.
    #[must_use]
    pub fn new(
        billing: Arc<dyn Billing>,
        verifier: Arc<dyn PledgeVerifier>,
        subject: &str,
    ) -> Self {
        Self {
            billing,
            verifier,
            subject: subject.into(),
        }
    }

    /// Check the statement and set the project's budget from it. `owner` is who the orchestrator says owns the project; the
    /// statement must be signed by that very person. Safe to repeat.
    ///
    /// # Errors
    /// [`KeepError`].
    pub async fn keep(&self, owner: &str, pledge: &Pledge) -> Result<(), KeepError> {
        let signer = self
            .verifier
            .signer(pledge)
            .await
            .map_err(|error| match error {
                PledgeError::Refused => KeepError::Refused,
                PledgeError::Unavailable => KeepError::Unavailable,
            })?;
        // The one check that keeps the orchestrator from naming a payer: the account that pays signed this statement.
        if signer != owner {
            tracing::warn!("a project's statement was refused: its signer is not the owner named");
            return Err(KeepError::Refused);
        }
        let terms = BudgetTerms {
            budget: pledge.project.clone(),
            owner: signer.clone(),
            currency: pledge.currency.clone(),
            revision: pledge.revision,
            cap_micros: pledge.monthly_limit,
            member_cap_micros: pledge.person_limit,
            reference: pledge.reference(),
        };
        match self
            .billing
            .set_budget(&stamp(&signer, &self.subject), &terms)
            .await
        {
            Ok(_replayed) => Ok(()),
            Err(error) => {
                let kept = match (error.class(), error.rule()) {
                    (_, Some("budget_revision")) => KeepError::Stale,
                    // The ledger read the terms and does not take them: a currency it does not count in.
                    (ErrorClass::Invalid, Some(_)) => KeepError::Refused,
                    _ => KeepError::Unavailable,
                };
                tracing::warn!(
                    class = error.word(),
                    rule = error.rule(),
                    "adam-treasury did not take a project's budget"
                );
                Err(kept)
            }
        }
    }

    /// What each person spent on the project in a month, of what `owner` paid.
    ///
    /// # Errors
    /// The ledger's.
    pub async fn usage(&self, month: &BudgetMonth) -> Result<Vec<MemberSpend>, BillingError> {
        self.billing
            .budget_usage(&stamp(&month.owner, &month.owner), month)
            .await
    }

    async fn ask(&self, sender: &str, call: &ProjectCall) -> Result<Allowed, BudgetUnavailable> {
        let question = BudgetQuestion {
            budget: call.pledge.project.clone(),
            owner: call.owner.clone(),
            currency: call.pledge.currency.clone(),
            revision: call.pledge.revision,
            reference: call.pledge.reference(),
            member: sender.to_owned(),
        };
        self.billing
            .budget_allowed(&stamp(&call.owner, sender), &question)
            .await
            .map_err(|error| {
                tracing::warn!(
                    class = error.word(),
                    rule = error.rule(),
                    "a project's budget could not be read from adam-treasury"
                );
                BudgetUnavailable
            })
    }

    async fn decide(
        &self,
        sender: &str,
        call: &ProjectCall,
    ) -> Result<BudgetDecision, BudgetUnavailable> {
        let mut answer = self.ask(sender, call).await?;
        if answer == Allowed::Refused("budget_unset".to_owned()) {
            match self.keep(&call.owner, &call.pledge).await {
                Ok(()) => {}
                Err(KeepError::Refused) => {
                    return Ok(BudgetDecision::Project(ProjectStop::PledgeRequired));
                }
                // Another statement got there first: the next try reads it.
                Err(KeepError::Stale | KeepError::Unavailable) => return Err(BudgetUnavailable),
            }
            answer = self.ask(sender, call).await?;
        }
        let Allowed::Refused(check) = answer else {
            return Ok(BudgetDecision::Allowed);
        };
        tracing::debug!(check, "adam-treasury refused a project's spend");
        match check.as_str() {
            // The orchestrator and the ledger disagree on which statement is in force: a newer one is on its way.
            "budget_unset" | "budget_superseded" => Err(BudgetUnavailable),
            "budget_cap" => Ok(BudgetDecision::Project(ProjectStop::ProjectLimit)),
            "budget_member_cap" => Ok(BudgetDecision::Project(ProjectStop::PersonLimit)),
            // `unknown_account`, `balance`, `debt_limit`, `member_cap`: the owner's own account, and any word this build does
            // not know, which is a refusal too.
            _ => Ok(BudgetDecision::Project(ProjectStop::OwnerBalance)),
        }
    }
}

/// The balance check of a gateway with projects: a project call asks for the project's budget, any other call goes to `person`.
pub struct ProjectBudget {
    person: Arc<dyn BudgetSource>,
    ledger: ProjectLedger,
    timeout: Duration,
}

impl ProjectBudget {
    /// The check of a project call takes at most `timeout`, all its steps together.
    #[must_use]
    pub fn new(person: Arc<dyn BudgetSource>, ledger: ProjectLedger, timeout: Duration) -> Self {
        Self {
            person,
            ledger,
            timeout,
        }
    }
}

#[async_trait]
impl BudgetSource for ProjectBudget {
    async fn check(&self, caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable> {
        let Some(call) = &caller.project else {
            return self.person.check(caller).await;
        };
        tokio::time::timeout(self.timeout, self.ledger.decide(&caller.account_id, call))
            .await
            .unwrap_or_else(|_elapsed| {
                tracing::warn!("a project's budget was not decided in time");
                Err(BudgetUnavailable)
            })
    }
}
