//! [`Billing`] over adam-treasury's API, through the `adam-treasury-sdk`.

use std::future::Future;
use std::time::Duration;

use adam_treasury_sdk::generated::cratestack_schema::{procedures, types};
use adam_treasury_sdk::{Client, Error as SdkError, ErrorClass as SdkClass, IdempotencyKey};
use chrono::{DateTime, Utc};

use crate::{
    AccountBalance, Allowed, Balance, Billing, BillingError, BudgetMonth, BudgetQuestion,
    BudgetTerms, Caller, Credit, CreditSource, DayUsage, ErrorClass, EventAnswer, Lot, LotKind,
    MemberSpend, MeteredUsage, Opened, Recorded, Settled, Stamp, TopUp, rule_of,
};

/// How many lots one page asks for. An account holds a handful.
const LOTS_PER_PAGE: &str = "200";

/// The header that names the owner to a headers-mode adam-treasury ([`Stamp::owner`]): adam-treasury's default
/// `auth.owner_header` (adam-treasury ADR 0016, *verified* 2026-12-02 in adam-treasury v0.12.0).
pub const OWNER_HEADER: &str = "x-account-id";

/// The header that names the person acting to a headers-mode adam-treasury ([`Stamp::subject`]): adam-treasury's default
/// `auth.subject_header` (adam-treasury ADR 0016, *verified* 2026-12-02 in adam-treasury v0.12.0).
pub const SUBJECT_HEADER: &str = "x-edge-sub";

/// Where adam-treasury is and what it counts in. The deployment's configuration; none of it is a rule.
#[derive(Clone, Debug)]
pub struct Settings {
    /// adam-treasury's root URL, such as `https://adam-treasury.billing.svc`; `/v1` is added.
    pub url: String,
    /// The currencies offered, in order (configuration, ADR-0052): an owner holds one account in each they use, a payment is
    /// credited to the account of its own currency, and nothing converts. The first is the one shown by default.
    pub currencies: Vec<String>,
    /// The label of the account an owner is credited into (`main` by default).
    pub label: String,
    /// How long one call to adam-treasury may take before it is given up as unavailable (10 s by default). The SDK's HTTP
    /// client sets none of its own.
    pub timeout: Duration,
}

/// The default of [`Settings::timeout`], and of a service's `billing.timeoutSecs`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A service's `billing.timeoutSecs`: whole seconds from 1 to 120, [`DEFAULT_TIMEOUT`] when absent.
///
/// # Errors
/// A sentence naming the rule, for the loader to report under its key.
pub fn timeout_from_secs(secs: Option<u64>) -> Result<Duration, &'static str> {
    match secs {
        None => Ok(DEFAULT_TIMEOUT),
        Some(n @ 1..=120) => Ok(Duration::from_secs(n)),
        Some(_) => Err("timeoutSecs must be a whole number of seconds from 1 to 120"),
    }
}

impl Settings {
    /// The same settings offering `currencies` and with the accounts' `label`.
    #[must_use]
    pub fn account<C: Into<String>>(
        mut self,
        currencies: impl IntoIterator<Item = C>,
        label: impl Into<String>,
    ) -> Self {
        self.currencies = currencies.into_iter().map(Into::into).collect();
        self.label = label.into();
        self
    }

    /// The same settings with each call bounded to `timeout`.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The settings for `url` offering `USD` (ADR-0010) and label `main`.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            currencies: vec!["USD".to_owned()],
            label: "main".to_owned(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// treasury, over its API.
pub struct Treasury {
    settings: Settings,
    service: Client,
}

impl std::fmt::Debug for Treasury {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Treasury(..)")
    }
}

impl Treasury {
    /// The adapter for `settings`. A service sends no token of its own: adam-treasury runs in its headers mode in Another's
    /// deployment, where an operator's procedure reads no header and the NetworkPolicy decides who reaches it (the owner,
    /// 2026-12-03: "Drop tokens, trust CNI").
    ///
    /// # Errors
    /// [`BillingError::NotConfigured`] when the URL is not an `http` or `https` URL.
    pub fn new(settings: Settings) -> Result<Self, BillingError> {
        let service = Client::new(&settings.url).map_err(|_| {
            BillingError::NotConfigured("the adam-treasury URL is not an http(s) URL")
        })?;
        Ok(Self { settings, service })
    }

    /// A client of its own for one caller, so a person's token or headers never touch the shared client.
    fn own_client(&self) -> Result<Client, BillingError> {
        Client::new(&self.settings.url)
            .map_err(|_| BillingError::NotConfigured("the adam-treasury URL is not an http(s) URL"))
    }

    /// The client that carries `who`'s authority: nothing (the service itself), a person's token and stamp, or a stamp
    /// alone.
    async fn client(&self, who: &Caller) -> Result<Client, BillingError> {
        match who {
            Caller::Service => Ok(self.service.clone()),
            Caller::Person { token, stamp } => {
                let client = self.own_client()?;
                client.set_token(token.clone());
                stamped(client, stamp)
            }
            Caller::Edge(stamp) => stamped(self.own_client()?, stamp),
        }
    }

    /// A client of its own with `stamp`: a call this service makes because a person asked.
    fn service_for(&self, stamp: &Stamp) -> Result<Client, BillingError> {
        stamped(self.own_client()?, stamp)
    }

    /// One account per owner, currency and label.
    fn account_id(&self, owner: &str, currency: &str) -> String {
        format!("{owner}:{currency}:{}", self.settings.label)
    }

    /// `currency` when this deployment offers it.
    fn offered<'a>(&self, currency: &'a str) -> Result<&'a str, BillingError> {
        if self.settings.currencies.iter().any(|c| c == currency) {
            Ok(currency)
        } else {
            Err(BillingError::BadValue(
                "a currency this deployment does not offer",
            ))
        }
    }
}

/// `client` with the two headers of adam-treasury's headers mode set from `stamp`. A token-mode adam-treasury reads neither.
fn stamped(client: Client, stamp: &Stamp) -> Result<Client, BillingError> {
    for (name, value) in [
        (OWNER_HEADER, &stamp.owner),
        (SUBJECT_HEADER, &stamp.subject),
    ] {
        client
            .set_header(name, value.clone())
            .map_err(|_| BillingError::BadValue("an id that is not a header value"))?;
    }
    Ok(client)
}

/// `call` under the settings' timeout; running out of time is `Unavailable`.
async fn bounded<T>(
    limit: Duration,
    call: impl Future<Output = Result<T, SdkError>>,
) -> Result<T, BillingError> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(fail(&error)),
        Err(_elapsed) => {
            tracing::warn!("adam-treasury did not answer in time");
            Err(BillingError::Failed(ErrorClass::Unavailable))
        }
    }
}

/// One fresh key per call. Every write of adam-treasury is once-only by the id it carries (the account, the payment, the
/// refund), so the header only guards a retry of the same bytes; a fresh key can never book twice, and a fixed one would
/// make the API replay a first answer of "not settled yet" after the payment settled.
fn fresh_key(kind: &str) -> Result<IdempotencyKey, BillingError> {
    IdempotencyKey::new(format!("adam-gateway:{kind}:{}", uuid::Uuid::new_v4()))
        .map_err(|_| BillingError::BadValue("an idempotency key"))
}

fn fail(error: &SdkError) -> BillingError {
    use adam_treasury_sdk::Classify as _;
    let class = match (error.status(), error.class()) {
        (Some(401 | 403), _) => ErrorClass::Refused,
        (Some(409), _) => ErrorClass::Conflict,
        (_, SdkClass::Unavailable | SdkClass::Internal) => ErrorClass::Unavailable,
        (_, SdkClass::Conflict) => ErrorClass::Conflict,
        (_, SdkClass::Invalid) => ErrorClass::Invalid,
    };
    // A fixed word, never the SDK's text, which can name the URL. A refusal of adam-treasury's own (`422`, `409`) starts
    // its message with the rule's name; that word is what the log carries.
    let rule = match error {
        SdkError::Remote {
            status: 400..=499,
            message,
        } => rule_of(message),
        _ => None,
    };
    match rule {
        Some(rule) => {
            tracing::warn!(
                rule,
                status = error.status(),
                "adam-treasury refused a call ({class:?})"
            );
            BillingError::Rejected {
                class,
                rule: rule.to_owned(),
            }
        }
        None => {
            tracing::warn!(
                status = error.status(),
                "adam-treasury did not answer a call ({class:?})"
            );
            BillingError::Failed(class)
        }
    }
}

/// An instant as the SDK takes it. Its type is CrateStack's own, and RFC 3339 is the form both sides write and read exactly.
fn to_wire<T: std::str::FromStr>(at: DateTime<Utc>) -> Result<T, BillingError> {
    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        .parse()
        .map_err(|_| BillingError::BadValue("an instant the ledger cannot hold"))
}

/// An instant as the SDK gives it.
fn from_wire(at: impl std::fmt::Display) -> Result<DateTime<Utc>, BillingError> {
    DateTime::parse_from_rfc3339(&at.to_string())
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| BillingError::BadValue("an instant that is not one"))
}

fn micros<T: Into<i64>>(value: T) -> i64 {
    value.into()
}

fn kind(kind: types::LotKind) -> LotKind {
    match kind {
        types::LotKind::allowance => LotKind::Allowance,
        types::LotKind::promotion => LotKind::Promotion,
        types::LotKind::adjustment => LotKind::Adjustment,
        types::LotKind::payment => LotKind::Payment,
    }
}

fn source(source: &str) -> Option<CreditSource> {
    match source {
        "payment" => Some(CreditSource::Payment),
        "promotion" => Some(CreditSource::Promotion),
        "adjustment" => Some(CreditSource::Adjustment),
        _ => None,
    }
}

#[async_trait::async_trait]
impl Billing for Treasury {
    fn currencies(&self) -> Vec<String> {
        self.settings.currencies.clone()
    }

    async fn balance(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Balance, BillingError> {
        let currency = self.offered(currency)?;
        let client = self.client(who).await?;
        let rows = bounded(
            self.settings.timeout,
            client.get_balance(&procedures::get_balance::Args {
                args: types::OwnerCurrency {
                    owner: owner.to_owned(),
                    currency: currency.to_owned(),
                },
            }),
        )
        .await?;
        let mut accounts = Vec::new();
        let mut lots = Vec::new();
        for row in &rows {
            accounts.push(AccountBalance {
                account_id: row.accountId.clone(),
                label: row.label.clone(),
                available_micros: micros(row.availableMicros),
            });
            let page = bounded(self.settings.timeout, async {
                client
                    .raw()
                    .lots()
                    .list(
                        &[
                            ("accountId", row.accountId.as_str()),
                            ("limit", LOTS_PER_PAGE),
                        ],
                        &[],
                    )
                    .await
                    .map_err(SdkError::from)
            })
            .await?;
            for lot in page.items {
                lots.push(Lot {
                    lot_id: lot.lotId.to_string(),
                    account_id: lot.accountId,
                    kind: kind(lot.kind),
                    credit_id: lot.creditId,
                    amount_micros: micros(lot.amount),
                    remaining_micros: micros(lot.remaining),
                    expires_at: lot.expiresAt.map(from_wire).transpose()?,
                    opened_at: from_wire(lot.openedAt)?,
                });
            }
        }
        // Owner-wide figures repeat on every row; the first row speaks for the owner.
        let first = rows.first();
        Ok(Balance {
            owner: owner.to_owned(),
            currency: currency.to_owned(),
            available_micros: first.map_or(0, |r| micros(r.ownerAvailableMicros)),
            debt_micros: first.map_or(0, |r| micros(r.debtMicros)),
            net_micros: first.map_or(0, |r| micros(r.netMicros)),
            debt_limit_micros: first.and_then(|r| r.debtLimitMicros).map(micros),
            past_limit: first.is_some_and(|r| r.pastLimit),
            accounts,
            lots,
        })
    }

    async fn allowed(
        &self,
        who: &Caller,
        owner: &str,
        currency: Option<&str>,
        member: &str,
    ) -> Result<Allowed, BillingError> {
        let currency = currency.map(|c| self.offered(c)).transpose()?;
        let client = self.client(who).await?;
        let answer = bounded(
            self.settings.timeout,
            client.get_allowed(&procedures::get_allowed::Args {
                args: types::AllowedInput {
                    owner: owner.to_owned(),
                    currency: currency.map(str::to_owned),
                    member: member.to_owned(),
                },
            }),
        )
        .await;
        match answer {
            Ok(row) => verdict(row.allowed, row.refused.as_deref()),
            // With no currency, adam-treasury chooses one from the owner's accounts; an owner with none has nothing to
            // spend, which is a refusal and not a fault (adam-treasury ADR 0017, point 3).
            Err(BillingError::Rejected { rule, .. })
                if currency.is_none() && rule == "unknown_account" =>
            {
                Ok(Allowed::Refused(rule))
            }
            Err(error) => Err(error),
        }
    }

    async fn set_budget(&self, who: &Caller, terms: &BudgetTerms) -> Result<bool, BillingError> {
        let client = self.client(who).await?;
        // The write is once-only by the revision, so a fresh key can never set twice, and a repeat after a lost answer is a replay.
        let key = fresh_key("set-budget")?;
        let set = bounded(
            self.settings.timeout,
            client.set_budget(
                &procedures::set_budget::Args {
                    args: types::BudgetInput {
                        budget: terms.budget.clone(),
                        owner: terms.owner.clone(),
                        currency: terms.currency.clone(),
                        revision: terms.revision.into(),
                        capMicros: terms.cap_micros.into(),
                        memberCapMicros: terms.member_cap_micros.map(Into::into),
                        reference: terms.reference.clone(),
                    },
                },
                &key,
            ),
        )
        .await?;
        Ok(set.replayed)
    }

    async fn budget_allowed(
        &self,
        who: &Caller,
        question: &BudgetQuestion,
    ) -> Result<Allowed, BillingError> {
        let client = self.client(who).await?;
        let row = bounded(
            self.settings.timeout,
            client.get_budget_allowed(&procedures::get_budget_allowed::Args {
                args: types::BudgetAllowedInput {
                    budget: question.budget.clone(),
                    owner: question.owner.clone(),
                    currency: question.currency.clone(),
                    revision: question.revision.into(),
                    reference: question.reference.clone(),
                    member: question.member.clone(),
                },
            }),
        )
        .await?;
        verdict(row.allowed, row.refused.as_deref())
    }

    async fn budget_usage(
        &self,
        who: &Caller,
        month: &BudgetMonth,
    ) -> Result<Vec<MemberSpend>, BillingError> {
        let client = self.client(who).await?;
        let rows = bounded(
            self.settings.timeout,
            client.get_budget_usage(&procedures::get_budget_usage::Args {
                args: types::BudgetUsageInput {
                    budget: month.budget.clone(),
                    owner: month.owner.clone(),
                    currency: month.currency.clone(),
                    year: month.year.into(),
                    month: month.month.into(),
                },
            }),
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| MemberSpend {
                member: row.member,
                amount_micros: micros(row.amountMicros),
            })
            .collect())
    }

    async fn record_usage_keyed(
        &self,
        who: &Caller,
        events: &[MeteredUsage],
        key_prefix: &str,
    ) -> Result<Recorded, BillingError> {
        let Some(first) = events.first() else {
            return Ok(Recorded {
                accepted: 0,
                replayed: 0,
                answers: Vec::new(),
            });
        };
        let client = self.client(who).await?;
        // The key of the batch is the sender's prefix and its first event's id: a retry of the same bytes is the same key,
        // and adam-treasury's own once-only by event id and day is what makes a retry of any batch safe. The live debit's
        // prefix is `LIVE_USAGE_KEY_PREFIX`; the reconciler sends its own (ADR-AG-0008).
        let key = IdempotencyKey::new(format!("{key_prefix}{}", first.event_id))
            .map_err(|_| BillingError::BadValue("an event id that is not a valid key"))?;
        let events = events
            .iter()
            .map(|event| {
                Ok(types::RawUsageEventInput {
                    eventId: event.event_id.clone(),
                    owner: event.owner.clone(),
                    member: event.member.clone(),
                    budget: event.budget.as_ref().map(|b| b.budget.clone()),
                    currency: event.budget.as_ref().map(|b| b.currency.clone()),
                    meter: event.meter.clone(),
                    quantity: event.quantity.into(),
                    dimensions: event
                        .dimensions
                        .iter()
                        .map(|(key, value)| types::DimensionInput {
                            key: key.clone(),
                            value: value.clone(),
                        })
                        .collect(),
                    occurredAt: to_wire(event.occurred_at)?,
                })
            })
            .collect::<Result<_, BillingError>>()?;
        let result = bounded(
            self.settings.timeout,
            client.record_raw_usage(
                &procedures::record_raw_usage::Args {
                    args: types::RawUsageBatch { events },
                },
                &key,
            ),
        )
        .await?;
        Ok(Recorded {
            accepted: u32::try_from(result.accepted).unwrap_or(u32::MAX),
            replayed: u32::try_from(result.replayed).unwrap_or(u32::MAX),
            answers: result
                .answers
                .into_iter()
                .map(|answer| EventAnswer {
                    event_id: answer.eventId,
                    answer: answer.answer,
                })
                .collect(),
        })
    }

    async fn credits(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
    ) -> Result<Vec<Credit>, BillingError> {
        let currency = self.offered(currency)?;
        let client = self.client(who).await?;
        let rows = bounded(
            self.settings.timeout,
            client.list_credits(&procedures::list_credits::Args {
                args: types::OwnerCurrency {
                    owner: owner.to_owned(),
                    currency: currency.to_owned(),
                },
            }),
        )
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(Credit {
                    source: source(&row.source).ok_or(BillingError::BadValue(
                        "a credit source this build does not know",
                    ))?,
                    credit_id: row.creditId,
                    account_id: row.accountId,
                    amount_micros: micros(row.amountMicros),
                    expires_at: row.expiresAt.map(from_wire).transpose()?,
                    booked_at: from_wire(row.bookedAt)?,
                })
            })
            .collect()
    }

    async fn usage_days(
        &self,
        who: &Caller,
        owner: &str,
        currency: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DayUsage>, BillingError> {
        let currency = self.offered(currency)?;
        let client = self.client(who).await?;
        let rows = bounded(
            self.settings.timeout,
            client.get_usage_series(&procedures::get_usage_series::Args {
                args: types::UsageSeriesInput {
                    owner: owner.to_owned(),
                    currency: currency.to_owned(),
                    fromTime: to_wire(from)?,
                    toTime: to_wire(to)?,
                },
            }),
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| DayUsage {
                day: row.day,
                amount_micros: micros(row.amountMicros),
            })
            .collect())
    }

    async fn open_account(&self, owner: &str, currency: &str) -> Result<Opened, BillingError> {
        let currency = self.offered(currency)?;
        let client = self.client(&Caller::Service).await?;
        let key = fresh_key("open-account")?;
        let opened = bounded(
            self.settings.timeout,
            client.open_account(
                &procedures::open_account::Args {
                    args: types::NewAccountInput {
                        accountId: self.account_id(owner, currency),
                        owner: owner.to_owned(),
                        currency: currency.to_owned(),
                        label: self.settings.label.clone(),
                    },
                },
                &key,
            ),
        )
        .await?;
        Ok(Opened {
            account_id: opened.accountId,
            replayed: opened.replayed,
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
        let currency = self.offered(currency)?;
        let client = self.service_for(stamp)?;
        // The caller's key is the order: a retry of the same order asks adam-treasury for the same top-up.
        let idempotency = IdempotencyKey::new(format!("adam-gateway:top-up:{key}"))
            .map_err(|_| BillingError::BadValue("an idempotency key"))?;
        let started = bounded(
            self.settings.timeout,
            client.start_top_up(
                &procedures::start_top_up::Args {
                    args: types::TopUpInput {
                        key: key.to_owned(),
                        owner: owner.to_owned(),
                        currency: currency.to_owned(),
                        label: self.settings.label.clone(),
                        amountMicros: amount_micros.into(),
                        successUrl: success_url.to_owned(),
                        cancelUrl: cancel_url.to_owned(),
                    },
                },
                &idempotency,
            ),
        )
        .await?;
        Ok(TopUp {
            payment_id: started.payment,
            checkout_id: started.checkoutId,
            checkout_url: started.checkoutUrl,
        })
    }

    async fn settle_payment(&self, payment_id: &str) -> Result<Settled, BillingError> {
        let client = self.client(&Caller::Service).await?;
        let key = fresh_key("settle-payment")?;
        let settlement = bounded(
            self.settings.timeout,
            client.reconcile_payment(
                &procedures::reconcile_payment::Args {
                    args: types::ProviderObject {
                        id: payment_id.to_owned(),
                    },
                },
                &key,
            ),
        )
        .await?;
        settled(settlement, "credited")
    }

    async fn settle_refund(&self, refund_id: &str) -> Result<Settled, BillingError> {
        let client = self.client(&Caller::Service).await?;
        let key = fresh_key("settle-refund")?;
        let settlement = bounded(
            self.settings.timeout,
            client.reconcile_refund(
                &procedures::reconcile_refund::Args {
                    args: types::ProviderObject {
                        id: refund_id.to_owned(),
                    },
                },
                &key,
            ),
        )
        .await?;
        settled(settlement, "reversed")
    }
}

/// `getAllowed`'s `allowed` and `refused` as one verdict. They must agree: allowed with no check named, or refused by a
/// check whose name is a fixed word. Anything else is not read as a verdict.
fn verdict(allowed: bool, refused: Option<&str>) -> Result<Allowed, BillingError> {
    match (allowed, refused) {
        (true, None) => Ok(Allowed::Yes),
        (false, Some(check)) if rule_of(&format!("{check}:")).is_some() => {
            Ok(Allowed::Refused(check.to_owned()))
        }
        _ => Err(BillingError::BadValue(
            "an allowed answer whose verdict and check disagree",
        )),
    }
}

/// adam-treasury's answer as ours: only the outcome that moved credit is a success. Anything else (the payment is not paid
/// yet, it is not one adam-treasury asked for) booked nothing and is told as such.
fn settled(settlement: types::Settlement, expected: &'static str) -> Result<Settled, BillingError> {
    if settlement.outcome != expected {
        return Err(BillingError::NotSettled(settlement.outcome));
    }
    match (settlement.accountId, settlement.transaction) {
        (Some(account_id), Some(transaction)) => Ok(Settled {
            account_id,
            transaction,
            replayed: settlement.replayed,
        }),
        _ => Err(BillingError::BadValue("a settlement with no transaction")),
    }
}
