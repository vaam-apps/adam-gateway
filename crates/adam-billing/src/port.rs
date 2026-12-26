//! The port and its types, in micro-units of the account's own currency (never floats, never converted).

use chrono::{DateTime, Utc};

use crate::BillingError;

/// The idempotency-key prefix of the live debit's `recordRawUsage`: the key is this and the batch's first event id. It is a
/// wire value, never changed.
pub const LIVE_USAGE_KEY_PREFIX: &str = "adam-gateway:record-usage:";

/// The person a call is for, as the edge stamps them (ADR-0071 decision 2): the two headers of adam-treasury's headers mode
/// (`auth.mode: headers`, adam-treasury ADR 0016, *verified* 2026-12-02 in adam-treasury v0.12.0). In that mode adam-treasury
/// verifies no token: a call that acts for a person sends these headers, and every argument that names the owner or the
/// member must equal them, or adam-treasury refuses the call with a 403 (decision 457 of 2026-12-02).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The owner whose accounts pay, sent as [`OWNER_HEADER`](crate::OWNER_HEADER): the edge's `x-account-id`.
    pub owner: String,
    /// The person acting (the member of `getAllowed`), sent as [`SUBJECT_HEADER`](crate::SUBJECT_HEADER): the edge's
    /// `x-edge-sub`.
    pub subject: String,
}

impl Stamp {
    /// The stamp of a person acting for their own personal account: the edge stamps both headers with the person's
    /// `sub`, which is also the id of their personal account.
    #[must_use]
    pub fn person(sub: impl Into<String>) -> Self {
        let sub = sub.into();
        Self {
            owner: sub.clone(),
            subject: sub,
        }
    }
}

/// Whose authority a call carries.
#[derive(Clone, Debug)]
pub enum Caller {
    /// This service itself, with no token and no [`Stamp`]: a call no person started (a reconciliation, a webhook, an
    /// operator's procedure). A headers-mode adam-treasury reads no header for those; its NetworkPolicy names the callers.
    Service,
    /// A person's own access token, passed through (ADR-0007), and the [`Stamp`] of the same person. A token-mode
    /// adam-treasury reads the token and lets it read what it owns (`sub` is the owner) and nothing else; a headers-mode
    /// one ignores the token and holds the call to the stamp. Both are sent, so the call works against either mode.
    Person {
        /// The access token, without its scheme.
        token: String,
        /// The person the token was issued to.
        stamp: Stamp,
    },
    /// No token: only the [`Stamp`], for a headers-mode adam-treasury. adam-treasury verifies nothing in that mode; the
    /// network decides who reaches it (a NetworkPolicy).
    Edge(Stamp),
}

/// What kind of credit a lot holds (adam-treasury's `LotKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LotKind {
    /// The monthly allowance.
    Allowance,
    /// A promotion.
    Promotion,
    /// An operator's adjustment.
    Adjustment,
    /// A payment.
    Payment,
}

/// A pot of credit and what is left of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lot {
    /// The lot's id.
    pub lot_id: String,
    /// The adam-treasury account that holds it.
    pub account_id: String,
    /// The kind.
    pub kind: LotKind,
    /// The credit id that opened it, for a payment the payment id.
    pub credit_id: Option<String>,
    /// What it opened with.
    pub amount_micros: i64,
    /// What is left.
    pub remaining_micros: i64,
    /// When it stops being spendable, if ever.
    pub expires_at: Option<DateTime<Utc>>,
    /// When it opened.
    pub opened_at: DateTime<Utc>,
}

/// One of an owner's accounts in the currency, in draw order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountBalance {
    /// The account's id.
    pub account_id: String,
    /// Its label (`main`, `promo`).
    pub label: String,
    /// What its drawable lots hold now.
    pub available_micros: i64,
}

/// An owner's balance in one currency, as adam-treasury reads it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Balance {
    /// The owner (a person's account id, or an organisation's).
    pub owner: String,
    /// The currency.
    pub currency: String,
    /// Each account, in draw order. Empty for an owner adam-treasury has never seen.
    pub accounts: Vec<AccountBalance>,
    /// What the owner can draw, all accounts together.
    pub available_micros: i64,
    /// What the owner owes (usage that found no credit).
    pub debt_micros: i64,
    /// Available less debt: signed.
    pub net_micros: i64,
    /// The owner's debt limit, if one is set.
    pub debt_limit_micros: Option<i64>,
    /// Whether the debt is above the limit.
    pub past_limit: bool,
    /// Every lot of every account, open and spent, as adam-treasury lists them.
    pub lots: Vec<Lot>,
}

/// Where a credit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreditSource {
    /// A payment the provider confirmed.
    Payment,
    /// A promotion.
    Promotion,
    /// An operator's adjustment.
    Adjustment,
}

/// One credit booked on an owner's accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    /// Its source.
    pub source: CreditSource,
    /// Its id: the payment id for a payment.
    pub credit_id: String,
    /// The account it went to.
    pub account_id: String,
    /// The amount, positive.
    pub amount_micros: i64,
    /// When it stops being spendable, if ever.
    pub expires_at: Option<DateTime<Utc>>,
    /// When it was booked.
    pub booked_at: DateTime<Utc>,
}

/// Applied usage on one UTC day (`YYYY-MM-DD`). A day with no usage has no row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayUsage {
    /// The UTC day.
    pub day: String,
    /// What was applied, positive.
    pub amount_micros: i64,
}

/// An account opened, or found open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    /// adam-treasury's account id.
    pub account_id: String,
    /// True when it already existed.
    pub replayed: bool,
}

/// A payment credited or a refund reversed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settled {
    /// adam-treasury's account id.
    pub account_id: String,
    /// The ledger transaction: stored on the order as its entry id.
    pub transaction: String,
    /// True when it had been booked before (a retry).
    pub replayed: bool,
}

/// A top-up adam-treasury started at the payment provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopUp {
    /// The provider's payment id: the id the credit is booked under once it succeeds.
    pub payment_id: String,
    /// The provider's checkout id.
    pub checkout_id: String,
    /// Where the payer pays, when the provider gave one.
    pub checkout_url: Option<String>,
}

/// adam-treasury's verdict on whether a member may spend for an owner now (`getAllowed`). adam-treasury decides it by the
/// deployer's policy (its configuration file); this crate reads the verdict and applies no rule of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Allowed {
    /// The member may spend.
    Yes,
    /// The member may not, by the check that decided: `debt_limit`, `balance` or `member_cap`, or `unknown_account` when
    /// no currency was given and the owner holds no account to choose from (a word of `[a-z0-9_]`, safe to log).
    Refused(String),
}

/// One measured use of a meter, for adam-treasury to rate and charge (`recordRawUsage`): the meter (`tokens.input`), how
/// much (`quantity`, in the meter's unit) and the dimensions that pick its price (`model`). It names no currency and no
/// amount: adam-treasury rates it by the price book in force at `occurred_at` and charges the owner's account in the
/// currency it chooses (adam-treasury ADR 0017; the owner's decision of 2026-12-02), never converting a float.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeteredUsage {
    /// The caller's id for this event: adam-treasury takes it once by this id (and its UTC day), so a retry is a replay.
    pub event_id: String,
    /// The owner that pays (a person's account id).
    pub owner: String,
    /// The person the use is booked to (for a headers-mode adam-treasury, equal to the stamp's subject).
    pub member: String,
    /// The budget it is spent on (adam-treasury ADR 0020) and the currency that budget is counted in. `None` for a person's
    /// own use: adam-treasury then chooses the currency.
    pub budget: Option<BudgetSpend>,
    /// The meter's name in the price book.
    pub meter: String,
    /// How much was used, in the meter's unit. Positive.
    pub quantity: i64,
    /// The dimensions of the price (`model`), as the price book names them.
    pub dimensions: Vec<(String, String)>,
    /// When the use happened: the price book version in force then rates it.
    pub occurred_at: DateTime<Utc>,
}

/// The budget a use is spent on. adam-treasury refuses an event that names a budget and no currency, so the two travel
/// together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetSpend {
    /// The budget's id.
    pub budget: String,
    /// The budget's currency.
    pub currency: String,
}

/// The terms of a budget (`setBudget`, adam-treasury ADR 0020): `owner` pays what every member spends on it, up to the caps,
/// each UTC month. The highest revision wins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetTerms {
    /// The budget's id.
    pub budget: String,
    /// Who pays.
    pub owner: String,
    /// The currency of the caps and of the spend.
    pub currency: String,
    /// A number that only grows.
    pub revision: i64,
    /// The most all members spend in a UTC month together. Zero ends the budget.
    pub cap_micros: i64,
    /// The most each member spends in a UTC month, if limited.
    pub member_cap_micros: Option<i64>,
    /// Names the proof of the owner's consent. adam-treasury only compares it: the caller has checked the proof.
    pub reference: String,
}

/// May `member` spend on a budget now (`getBudgetAllowed`)? The caller names the terms it believes the budget has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetQuestion {
    /// The budget's id.
    pub budget: String,
    /// Who pays.
    pub owner: String,
    /// The budget's currency.
    pub currency: String,
    /// The budget's revision.
    pub revision: i64,
    /// The proof's name, as it was set.
    pub reference: String,
    /// The person who would spend.
    pub member: String,
}

/// Whose spend is read (`getBudgetUsage`), in one UTC month.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetMonth {
    /// The budget's id.
    pub budget: String,
    /// Who paid. After a hand-over each owner reads what they paid themselves.
    pub owner: String,
    /// The currency.
    pub currency: String,
    /// The year.
    pub year: i32,
    /// The month, 1 to 12.
    pub month: u32,
}

/// What one member spent on a budget in a month.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberSpend {
    /// The member.
    pub member: String,
    /// What was debited, positive.
    pub amount_micros: i64,
}

/// What adam-treasury answered for one event of a batch: its `eventId` and the word of its answer (`accepted` or
/// `replayed`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventAnswer {
    /// The event's id, as it was sent.
    pub event_id: String,
    /// The answer's word, as adam-treasury wrote it.
    pub answer: String,
}

/// What adam-treasury did with a batch of [`MeteredUsage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// Events taken in now.
    pub accepted: u32,
    /// Events it had taken in before (a retry).
    pub replayed: u32,
    /// Its answer for each event, when it gives them (the debit ignores them; the reconciler, ADR-AG-0008, reads them).
    /// Empty when adam-treasury sent none: the two counts are then all there is.
    pub answers: Vec<EventAnswer>,
}

/// What the Another services ask of adam-treasury.
#[async_trait::async_trait]
pub trait Billing: Send + Sync {
    /// The currencies this deployment offers (configuration), the first being the one shown when a caller has no
    /// other. An owner holds one account per currency and nothing ever converts between them (ADR-0052).
    fn currencies(&self) -> Vec<String>;

    /// The owner's balance in `currency`, with its lots. An owner adam-treasury has never seen reads as zero, never as an
    /// error. A currency the deployment does not offer is a `BadValue`.
    async fn balance(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Balance, BillingError>;

    /// Whether `member` may spend for `owner` now (`getAllowed`). With a `currency`, in that currency: an owner with no
    /// account in it holds no credit, so adam-treasury refuses it on the balance. With none, adam-treasury chooses the
    /// currency from the owner's accounts (adam-treasury ADR 0017), and an owner with no account at all is refused
    /// `unknown_account`. An answer that contradicts itself (allowed and refused, or neither) is a `BadValue`, never a
    /// verdict. (`Caller::Service` with role `producer` or `operator`, or a `Caller` with a [`Stamp`] against a
    /// headers-mode adam-treasury.)
    async fn allowed(
        &self,
        who: &Caller,
        owner: &str,
        currency: Option<&str>,
        member: &str,
    ) -> Result<Allowed, BillingError>;

    /// Sets a budget's terms, once per revision (`setBudget`). `true` when it already had exactly these. A lower revision, or
    /// the same one with other terms, is a `Conflict` that names `budget_revision`. The caller has checked the owner's consent.
    async fn set_budget(&self, who: &Caller, terms: &BudgetTerms) -> Result<bool, BillingError>;

    /// Whether a member may spend on a budget now (`getBudgetAllowed`). The refusals are words: `budget_unset` (set it and ask
    /// again), `budget_superseded` (a newer revision, or other terms), `budget_cap`, `budget_member_cap`, then the owner's own
    /// (`unknown_account`, `debt_limit`, `balance`, `member_cap`).
    async fn budget_allowed(
        &self,
        who: &Caller,
        question: &BudgetQuestion,
    ) -> Result<Allowed, BillingError>;

    /// What each member spent on a budget in a month, most first (`getBudgetUsage`).
    async fn budget_usage(
        &self,
        who: &Caller,
        month: &BudgetMonth,
    ) -> Result<Vec<MemberSpend>, BillingError>;

    /// Hands adam-treasury measured usage to rate and charge (`recordRawUsage`), all or nothing, once by each event's id: a
    /// repeat of an event is a replay and charges nothing twice. An unpriced meter or model is refused whole (a
    /// [`BillingError::Rejected`] that retrying does not change); an unreachable adam-treasury is `Unavailable`, and the
    /// same batch may be sent again. (`Caller::Edge` with the stamp of the paying person against a headers-mode
    /// treasury, which holds `owner` and `member` to it.)
    async fn record_usage(
        &self,
        who: &Caller,
        events: &[MeteredUsage],
    ) -> Result<Recorded, BillingError> {
        self.record_usage_keyed(who, events, LIVE_USAGE_KEY_PREFIX)
            .await
    }

    /// [`Billing::record_usage`] with its own idempotency-key prefix: the key of the call is `{key_prefix}{first event's
    /// id}`. A sender that is not the live debit uses its own prefix, so adam-treasury never answers it from the stored
    /// response of the live call (adam-treasury keeps the first response of a key for 24 hours). The ledger still takes
    /// each event once by its id and day, whatever the key. The prefix must end so that the whole key stays a valid
    /// idempotency key (printable, short).
    async fn record_usage_keyed(
        &self,
        who: &Caller,
        events: &[MeteredUsage],
        key_prefix: &str,
    ) -> Result<Recorded, BillingError>;

    /// Every credit booked on the owner's accounts in `currency`, newest first.
    async fn credits(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Vec<Credit>, BillingError>;

    /// The owner's applied usage in `currency` per UTC day from the day of `from` to the day of `to`, both included,
    /// oldest first.
    async fn usage_days(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DayUsage>, BillingError>;

    /// Opens the owner's account in `currency`, once. A repeat is `replayed`. (`Caller::Service`, role `operator`.)
    async fn open_account(&self, owner: &str, currency: &str) -> Result<Opened, BillingError>;

    /// Asks adam-treasury to start a payment in `currency` that credits `owner`'s account in that currency `amount_micros`
    /// (micro-units of `currency`) once it succeeds. adam-treasury records the terms and asks the provider for the payment and its checkout, so a payment it
    /// later reads back is compared with what was asked. `key` makes a repeat answer the first start. A top-up is always
    /// a person's (their order), so it carries the service's token (role `operator`, for a token-mode adam-treasury) and
    /// the `stamp` of the person who asked (for a headers-mode one, which refuses an `owner` that is not the stamp's).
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
    ) -> Result<TopUp, BillingError>;

    /// Has adam-treasury read the payment `payment_id` back from the provider and credit it, once by that id. A payment
    /// that is not paid yet is [`BillingError::NotSettled`]; one that differs from what adam-treasury expects is a
    /// `Conflict`. (`Caller::Service`, role `operator`.)
    async fn settle_payment(&self, payment_id: &str) -> Result<Settled, BillingError>;

    /// Has adam-treasury read the refund `refund_id` back from the provider and reverse it, once by that id, capped at
    /// its payment. (`Caller::Service`, role `operator`.)
    async fn settle_refund(&self, refund_id: &str) -> Result<Settled, BillingError>;
}
