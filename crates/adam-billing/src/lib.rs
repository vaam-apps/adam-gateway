//! The port to adam-treasury (ADR-0052), and what implements it.
//!
//! The gateway does not keep a ledger. The balance of a paying account, its credits, its debt and the
//! once-only booking of a payment or a refund are adam-treasury's (vaam-apps/adam-treasury, deployed as its own
//! service); this crate is the only place that knows how to ask. A service holds an `Arc<dyn Billing>`, so a
//! test swaps in [`FakeBilling`] and the owner's standing rule (ports, adapters, configuration) holds.
//!
//! * [`Billing`] is the port: what the Another services ask, in Another's own types.
//! * [`Treasury`] is the adapter over the `adam-treasury-sdk`.
//! * [`FakeBilling`] is an in-memory implementation for tests.
//!
//! An account is opened when its owner needs it, never in advance (ADR-0063): the call that needs one in a currency
//! (a top-up, a grant) opens it first with [`Billing::open_account`], once-only by its id; a read of a currency with no
//! account answers zero and opens nothing.
//!
//! Nothing here applies a rule of money. Whether a payment may credit, what a refund may take back, the draw
//! order and the debt are adam-treasury's SQL; a question this crate cannot put to it is a [`BillingError`] the
//! caller turns into a typed refusal, never an invented answer.

mod error;
mod fake;
mod port;
mod treasury;

pub use error::{BillingError, ErrorClass, rule_of};
pub use fake::{Call, FakeBilling, TopUpFuture, TopUpHook, TopUpRequest};
pub use port::{
    AccountBalance, Allowed, Balance, Billing, BudgetMonth, BudgetQuestion, BudgetSpend,
    BudgetTerms, Caller, Credit, CreditSource, DayUsage, EventAnswer, LIVE_USAGE_KEY_PREFIX, Lot,
    LotKind, MemberSpend, MeteredUsage, Opened, Recorded, Settled, Stamp, TopUp,
};
pub use treasury::{
    DEFAULT_TIMEOUT, OWNER_HEADER, SUBJECT_HEADER, Settings, Treasury, timeout_from_secs,
};
