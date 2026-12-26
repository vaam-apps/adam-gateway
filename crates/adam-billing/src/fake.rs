//! An in-memory [`Billing`] for tests: what a service's tests use instead of a server.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::{
    Allowed, Balance, Billing, BillingError, BudgetMonth, BudgetQuestion, BudgetTerms, Caller,
    Credit, DayUsage, ErrorClass, MemberSpend, MeteredUsage, Opened, Recorded, Settled, Stamp,
    TopUp,
};

/// One call that reached the fake, replays included, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// `open_account(owner, currency)`.
    OpenAccount(String, String),
    /// `start_top_up(key, owner, currency, amount)`, and the stamp of the person it was started for.
    StartTopUp(String, String, String, i64, Stamp),
    /// `settle_payment(payment id)`.
    SettlePayment(String),
    /// `settle_refund(refund id)`.
    SettleRefund(String),
    /// `allowed(owner, currency, member)`; `None` when the caller left the currency to adam-treasury. Then the stamp the
    /// call sent, if any.
    Allowed(String, Option<String>, String, Option<Stamp>),
    /// `balance`, `credits` or `usage_days` for an owner in a currency, with the person's token (`Some`) or the
    /// service's own authority (`None`), and the stamp the call sent, if any.
    Read(String, String, Option<String>, Option<Stamp>),
    /// `record_usage(events)`, replays included, and the stamp the call sent, if any.
    RecordUsage(Vec<MeteredUsage>, Option<Stamp>),
    /// `set_budget(terms)`, replays included, and the stamp the call sent, if any.
    SetBudget(BudgetTerms, Option<Stamp>),
    /// `budget_allowed(question)`, and the stamp the call sent, if any.
    BudgetAllowed(BudgetQuestion, Option<Stamp>),
    /// `budget_usage(month)`, and the stamp the call sent, if any.
    BudgetUsage(BudgetMonth, Option<Stamp>),
}

#[derive(Default)]
struct State {
    calls: Vec<Call>,
    opened: BTreeSet<(String, String)>,
    paid: BTreeMap<String, String>,
    reversed: BTreeMap<String, String>,
    balances: BTreeMap<(String, String), Balance>,
    credits: BTreeMap<(String, String), Vec<Credit>>,
    days: BTreeMap<(String, String), Vec<DayUsage>>,
    allowed: BTreeMap<(String, Option<String>), Allowed>,
    usage: BTreeMap<String, MeteredUsage>,
    budgets: BTreeMap<String, BudgetTerms>,
    budget_refusals: BTreeMap<String, String>,
    spends: Vec<(BudgetMonth, Vec<MemberSpend>)>,
}

fn token_of(who: &Caller) -> Option<String> {
    match who {
        Caller::Person { token, .. } => Some(token.clone()),
        Caller::Service | Caller::Edge(_) => None,
    }
}

fn stamp_of(who: &Caller) -> Option<Stamp> {
    match who {
        Caller::Person { stamp, .. } | Caller::Edge(stamp) => Some(stamp.clone()),
        Caller::Service => None,
    }
}

/// What a started top-up was asked for: the arguments of [`Billing::start_top_up`], owned so a hook can keep them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopUpRequest {
    /// The caller's idempotency key.
    pub key: String,
    /// The owner the top-up is for.
    pub owner: String,
    /// The currency of the account to credit.
    pub currency: String,
    /// The amount, in micro-units.
    pub amount_micros: i64,
    /// Where the payer lands after paying.
    pub success_url: String,
    /// Where the payer lands after cancelling.
    pub cancel_url: String,
}

/// What a hook answers: a future, so a hook that reads a test's own (asynchronously locked) state can wait for it.
pub type TopUpFuture = std::pin::Pin<Box<dyn Future<Output = Result<TopUp, BillingError>> + Send>>;

/// What a test says a started top-up does, for a test that has a payment provider of its own to open the payment at.
pub type TopUpHook = Box<dyn Fn(TopUpRequest) -> TopUpFuture + Send + Sync>;

/// A billing service in memory. Booking is once-only by id, as adam-treasury's is; the numbers it reads are what a test
/// puts in. It applies no rule of money.
#[derive(Default)]
pub struct FakeBilling {
    state: Mutex<State>,
    top_up_hook: Mutex<Option<TopUpHook>>,
    offered: Vec<String>,
    /// While true, every call fails as `Unavailable`.
    pub down: AtomicBool,
    /// While set, every call fails with this class (a refused token, a malformed call).
    pub failure: Mutex<Option<ErrorClass>>,
    /// While set, every call is refused with this class and the rule it names (an unpriced model: `Invalid` and
    /// `unpriced_model`), as adam-treasury refuses with a rule. `failure` is checked first.
    pub rejection: Mutex<Option<(ErrorClass, String)>>,
    /// While true, a settlement answers "not settled yet" (the payment is still pending at the provider).
    pub pending: AtomicBool,
}

impl FakeBilling {
    /// An empty fake.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty fake whose [`Billing::currencies`] answers `currencies` (default: `USD`). Fixed at construction: the
    /// trait method is synchronous, and nothing locks to answer it.
    #[must_use]
    pub fn offering(mut self, currencies: &[&str]) -> Self {
        self.offered = currencies.iter().map(|c| (*c).to_owned()).collect();
        self
    }

    async fn state(&self) -> tokio::sync::MutexGuard<'_, State> {
        self.state.lock().await
    }

    /// Every call so far.
    #[must_use]
    pub async fn calls(&self) -> Vec<Call> {
        self.state().await.calls.clone()
    }

    /// The payment ids that were credited, once each.
    #[must_use]
    pub async fn paid(&self) -> Vec<String> {
        self.state().await.paid.keys().cloned().collect()
    }

    /// The refund ids that were reversed, once each.
    #[must_use]
    pub async fn reversed(&self) -> Vec<String> {
        self.state().await.reversed.keys().cloned().collect()
    }

    /// The `(owner, currency)` accounts that were opened.
    #[must_use]
    pub async fn opened(&self) -> Vec<(String, String)> {
        self.state().await.opened.iter().cloned().collect()
    }

    /// Has `start_top_up` call `hook` for its answer instead of making one up.
    pub async fn on_top_up(&self, hook: TopUpHook) {
        *self.top_up_hook.lock().await = Some(hook);
    }

    /// What `balance` answers for `owner`.
    pub async fn set_balance(&self, balance: Balance) {
        let key = (balance.owner.clone(), balance.currency.clone());
        self.state().await.balances.insert(key, balance);
    }

    /// What `credits` answers for `owner`.
    pub async fn set_credits(&self, owner: &str, currency: &str, credits: Vec<Credit>) {
        self.state()
            .await
            .credits
            .insert((owner.to_owned(), currency.to_owned()), credits);
    }

    /// Adds one credit to what `credits` answers for `owner`.
    pub async fn add_credit(&self, owner: &str, currency: &str, credit: Credit) {
        self.state()
            .await
            .credits
            .entry((owner.to_owned(), currency.to_owned()))
            .or_default()
            .push(credit);
    }

    /// What `allowed` answers for `owner` asked in `currency`, or asked with no currency (`None`). An owner with no answer
    /// set is refused on the balance, as adam-treasury refuses an owner it has never seen.
    pub async fn set_allowed(&self, owner: &str, currency: Option<&str>, answer: Allowed) {
        self.state()
            .await
            .allowed
            .insert((owner.to_owned(), currency.map(str::to_owned)), answer);
    }

    /// The terms a budget has now.
    pub async fn budget(&self, budget: &str) -> Option<BudgetTerms> {
        self.state().await.budgets.get(budget).cloned()
    }

    /// What refuses every member of `budget` from now on, once its terms are known (`budget_cap`, `balance`); `None` lets them
    /// spend again. The fake adds nothing up: a test says when a cap is reached.
    pub async fn refuse_budget(&self, budget: &str, check: Option<&str>) {
        let mut state = self.state().await;
        match check {
            Some(check) => state
                .budget_refusals
                .insert(budget.to_owned(), check.to_owned()),
            None => state.budget_refusals.remove(budget),
        };
    }

    /// What `budget_usage` answers for `month`.
    pub async fn set_budget_usage(&self, month: BudgetMonth, spends: Vec<MemberSpend>) {
        self.state().await.spends.push((month, spends));
    }

    /// The usage events adam-treasury took in, once each by id, in the order of their ids.
    #[must_use]
    pub async fn recorded(&self) -> Vec<MeteredUsage> {
        self.state().await.usage.values().cloned().collect()
    }

    /// What `usage_days` answers for `owner`.
    pub async fn set_days(&self, owner: &str, currency: &str, days: Vec<DayUsage>) {
        self.state()
            .await
            .days
            .insert((owner.to_owned(), currency.to_owned()), days);
    }

    async fn check(&self) -> Result<(), BillingError> {
        if let Some(class) = *self.failure.lock().await {
            return Err(BillingError::Failed(class));
        }
        if let Some((class, rule)) = self.rejection.lock().await.clone() {
            return Err(BillingError::Rejected { class, rule });
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(BillingError::Failed(ErrorClass::Unavailable));
        }
        Ok(())
    }

    async fn book(&self, call: Call, id: &str, reversal: bool) -> Result<Settled, BillingError> {
        self.state().await.calls.push(call);
        self.check().await?;
        if self.pending.load(Ordering::SeqCst) {
            return Err(BillingError::NotSettled("payment_not_settled".to_owned()));
        }
        let mut state = self.state().await;
        let book = if reversal {
            &mut state.reversed
        } else {
            &mut state.paid
        };
        let replayed = book.contains_key(id);
        let transaction = book
            .entry(id.to_owned())
            .or_insert_with(|| format!("tx-{id}"))
            .clone();
        Ok(Settled {
            account_id: "acct".to_owned(),
            transaction,
            replayed,
        })
    }
}

#[async_trait::async_trait]
impl Billing for FakeBilling {
    fn currencies(&self) -> Vec<String> {
        if self.offered.is_empty() {
            vec!["USD".to_owned()]
        } else {
            self.offered.clone()
        }
    }

    async fn balance(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Balance, BillingError> {
        self.state().await.calls.push(Call::Read(
            owner.to_owned(),
            currency.to_owned(),
            token_of(who),
            stamp_of(who),
        ));
        self.check().await?;
        Ok(self
            .state()
            .await
            .balances
            .get(&(owner.to_owned(), currency.to_owned()))
            .cloned()
            .unwrap_or(Balance {
                owner: owner.to_owned(),
                currency: currency.to_owned(),
                accounts: Vec::new(),
                available_micros: 0,
                debt_micros: 0,
                net_micros: 0,
                debt_limit_micros: None,
                past_limit: false,
                lots: Vec::new(),
            }))
    }

    async fn allowed(
        &self,
        who: &Caller,
        owner: &str,
        currency: Option<&str>,
        member: &str,
    ) -> Result<Allowed, BillingError> {
        let currency = currency.map(str::to_owned);
        self.state().await.calls.push(Call::Allowed(
            owner.to_owned(),
            currency.clone(),
            member.to_owned(),
            stamp_of(who),
        ));
        self.check().await?;
        Ok(self
            .state()
            .await
            .allowed
            .get(&(owner.to_owned(), currency))
            .cloned()
            .unwrap_or_else(|| Allowed::Refused("balance".to_owned())))
    }

    async fn set_budget(&self, who: &Caller, terms: &BudgetTerms) -> Result<bool, BillingError> {
        self.state()
            .await
            .calls
            .push(Call::SetBudget(terms.clone(), stamp_of(who)));
        self.check().await?;
        let mut state = self.state().await;
        match state.budgets.get(&terms.budget) {
            Some(held) if held == terms => Ok(true),
            Some(held) if held.revision >= terms.revision => Err(BillingError::Rejected {
                class: ErrorClass::Conflict,
                rule: "budget_revision".to_owned(),
            }),
            _ => {
                state.budgets.insert(terms.budget.clone(), terms.clone());
                Ok(false)
            }
        }
    }

    async fn budget_allowed(
        &self,
        who: &Caller,
        question: &BudgetQuestion,
    ) -> Result<Allowed, BillingError> {
        self.state()
            .await
            .calls
            .push(Call::BudgetAllowed(question.clone(), stamp_of(who)));
        self.check().await?;
        let state = self.state().await;
        let refused = match state.budgets.get(&question.budget) {
            None => Some("budget_unset"),
            Some(held) if held.revision < question.revision => Some("budget_unset"),
            Some(held)
                if held.revision > question.revision
                    || held.owner != question.owner
                    || held.currency != question.currency
                    || held.reference != question.reference =>
            {
                Some("budget_superseded")
            }
            Some(held) if held.cap_micros == 0 => Some("budget_cap"),
            Some(_) => state
                .budget_refusals
                .get(&question.budget)
                .map(String::as_str),
        };
        Ok(refused.map_or(Allowed::Yes, |check| Allowed::Refused(check.to_owned())))
    }

    async fn budget_usage(
        &self,
        who: &Caller,
        month: &BudgetMonth,
    ) -> Result<Vec<MemberSpend>, BillingError> {
        self.state()
            .await
            .calls
            .push(Call::BudgetUsage(month.clone(), stamp_of(who)));
        self.check().await?;
        Ok(self
            .state()
            .await
            .spends
            .iter()
            .find(|(asked, _)| asked == month)
            .map(|(_, spends)| spends.clone())
            .unwrap_or_default())
    }

    async fn record_usage_keyed(
        &self,
        who: &Caller,
        events: &[MeteredUsage],
        _key_prefix: &str,
    ) -> Result<Recorded, BillingError> {
        self.state()
            .await
            .calls
            .push(Call::RecordUsage(events.to_vec(), stamp_of(who)));
        self.check().await?;
        let mut state = self.state().await;
        let (mut accepted, mut replayed) = (0, 0);
        let mut answers = Vec::with_capacity(events.len());
        for event in events {
            let answer = if state.usage.contains_key(&event.event_id) {
                replayed += 1;
                "replayed"
            } else {
                state.usage.insert(event.event_id.clone(), event.clone());
                accepted += 1;
                "accepted"
            };
            answers.push(crate::EventAnswer {
                event_id: event.event_id.clone(),
                answer: answer.to_owned(),
            });
        }
        Ok(Recorded {
            accepted,
            replayed,
            answers,
        })
    }

    async fn credits(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Vec<Credit>, BillingError> {
        self.state().await.calls.push(Call::Read(
            owner.to_owned(),
            currency.to_owned(),
            token_of(who),
            stamp_of(who),
        ));
        self.check().await?;
        Ok(self
            .state()
            .await
            .credits
            .get(&(owner.to_owned(), currency.to_owned()))
            .cloned()
            .unwrap_or_default())
    }

    async fn usage_days(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
        _from: DateTime<Utc>,
        _to: DateTime<Utc>,
    ) -> Result<Vec<DayUsage>, BillingError> {
        self.state().await.calls.push(Call::Read(
            owner.to_owned(),
            currency.to_owned(),
            token_of(who),
            stamp_of(who),
        ));
        self.check().await?;
        Ok(self
            .state()
            .await
            .days
            .get(&(owner.to_owned(), currency.to_owned()))
            .cloned()
            .unwrap_or_default())
    }

    async fn open_account(&self, owner: &str, currency: &str) -> Result<Opened, BillingError> {
        self.state()
            .await
            .calls
            .push(Call::OpenAccount(owner.to_owned(), currency.to_owned()));
        self.check().await?;
        let replayed = !self
            .state()
            .await
            .opened
            .insert((owner.to_owned(), currency.to_owned()));
        Ok(Opened {
            account_id: format!("{owner}:{currency}:main"),
            replayed,
        })
    }

    #[allow(clippy::too_many_arguments)] // the stamp, then the top-up's six terms
    async fn start_top_up(
        &self,
        stamp: &Stamp,
        key: &str,
        owner: &str,
        currency: &str,
        amount_micros: i64,
        success_url: &str,
        cancel_url: &str,
    ) -> Result<TopUp, BillingError> {
        self.state().await.calls.push(Call::StartTopUp(
            key.to_owned(),
            owner.to_owned(),
            currency.to_owned(),
            amount_micros,
            stamp.clone(),
        ));
        self.check().await?;
        // adam-treasury checks the account first (`unknown_account`) and asks the provider for nothing.
        if !self
            .state()
            .await
            .opened
            .contains(&(owner.to_owned(), currency.to_owned()))
        {
            return Err(BillingError::Rejected {
                class: ErrorClass::Invalid,
                rule: "unknown_account".to_owned(),
            });
        }
        if let Some(hook) = self.top_up_hook.lock().await.as_ref() {
            return hook(TopUpRequest {
                key: key.to_owned(),
                owner: owner.to_owned(),
                currency: currency.to_owned(),
                amount_micros,
                success_url: success_url.to_owned(),
                cancel_url: cancel_url.to_owned(),
            })
            .await;
        }
        Ok(TopUp {
            payment_id: format!("pay-{key}"),
            checkout_id: format!("cs-{key}"),
            checkout_url: Some(format!("https://pay.example/checkout/{key}")),
        })
    }

    async fn settle_payment(&self, payment_id: &str) -> Result<Settled, BillingError> {
        self.book(
            Call::SettlePayment(payment_id.to_owned()),
            payment_id,
            false,
        )
        .await
    }

    async fn settle_refund(&self, refund_id: &str) -> Result<Settled, BillingError> {
        self.book(Call::SettleRefund(refund_id.to_owned()), refund_id, true)
            .await
    }
}
