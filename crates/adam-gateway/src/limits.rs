//! The rate limit of each model (`limits`, decisions of 2026-12-03): how many calls a model takes in a fixed window, from
//! one person (`per_account`) and from everybody (`total`). Both are optional per model, and `default` covers a model that
//! names none. A call over a limit is refused 429 with `Retry-After`; a counter that cannot be read refuses it 503 (fail
//! closed, no in-memory fallback). The check runs after the model is known and before the balance and the provider are
//! asked, so a limited call costs neither.
//!
//! The counters are the edge's own: [`RateStore::hit_account`] of `adam-request-verify`, fixed windows of `INCR` and
//! `EXPIRE` in Redis (`RedisStore`), shared by every replica. A person's counter is `hit_account("llm:a:<account>", <model>)`
//! and the total's is `hit_account("llm:t", <model>)`. The person is checked first, so a call refused for its person does not
//! use up the total; a call refused for the total has been counted for its person.

use std::collections::BTreeMap;
use std::sync::Arc;

use adam_request_verify::ports::{Clock, RateStore, Window};

use crate::config::ModelLimitSection;
use crate::error::GatewayError;
use crate::identity::Caller;
use crate::telemetry::Telemetry;

/// What a limit counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitScope {
    /// One person's calls.
    Account,
    /// Every caller's calls.
    Total,
}

impl LimitScope {
    /// The word of the metric's `scope` label.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Total => "total",
        }
    }
}

/// The limits of every model.
pub struct ModelLimits {
    store: Arc<dyn RateStore>,
    clock: Arc<dyn Clock>,
    window_secs: u64,
    default: Option<ModelLimitSection>,
    models: BTreeMap<String, ModelLimitSection>,
    telemetry: Telemetry,
}

impl ModelLimits {
    /// Limits over `store`: a window of `window_secs`, the `default` and each model's own entry.
    #[must_use]
    pub fn new(
        window_secs: u64,
        default: Option<ModelLimitSection>,
        models: BTreeMap<String, ModelLimitSection>,
        store: Arc<dyn RateStore>,
        clock: Arc<dyn Clock>,
        telemetry: Telemetry,
    ) -> Self {
        Self {
            store,
            clock,
            window_secs,
            default,
            models,
            telemetry,
        }
    }

    /// The limit of `model`: its own entry, else the default. A model whose entry names neither limit is unlimited.
    fn limit_of(&self, model: &str) -> ModelLimitSection {
        self.models
            .get(model)
            .copied()
            .or(self.default)
            .unwrap_or_default()
    }

    /// Count this call against `model` and let it through or refuse it.
    ///
    /// # Errors
    /// [`GatewayError::RateLimited`] over a limit; [`GatewayError::LimitUnavailable`] when a counter cannot be read.
    pub async fn admit(&self, caller: &Caller, model: &str) -> Result<(), GatewayError> {
        self.admit_scoped(caller, model, true).await
    }

    /// As [`Self::admit`], with the person's own limit alone: the limit that all callers share is not counted. For a name that
    /// anybody can make up, so that no caller can use up what everybody shares.
    ///
    /// # Errors
    /// As [`Self::admit`].
    pub async fn admit_account_only(
        &self,
        caller: &Caller,
        model: &str,
    ) -> Result<(), GatewayError> {
        self.admit_scoped(caller, model, false).await
    }

    async fn admit_scoped(
        &self,
        caller: &Caller,
        model: &str,
        with_total: bool,
    ) -> Result<(), GatewayError> {
        let mut limit = self.limit_of(model);
        if !with_total {
            limit.total = None;
        }
        if limit.per_account.is_none() && limit.total.is_none() {
            return Ok(());
        }
        let now = self.clock.now();
        let window = Window::at(now, self.window_secs);
        let retry_after = u64::try_from(window.end().saturating_sub(now))
            .unwrap_or(1)
            .max(1);
        if let Some(max) = limit.per_account {
            let sub = format!("llm:a:{}", caller.account_id);
            self.count(&sub, model, window, max, LimitScope::Account, retry_after)
                .await?;
        }
        if let Some(max) = limit.total {
            self.count("llm:t", model, window, max, LimitScope::Total, retry_after)
                .await?;
        }
        Ok(())
    }

    async fn count(
        &self,
        sub: &str,
        model: &str,
        window: Window,
        max: u64,
        scope: LimitScope,
        retry_after: u64,
    ) -> Result<(), GatewayError> {
        let hits = self
            .store
            .hit_account(sub, model, window)
            .await
            .map_err(|_| GatewayError::LimitUnavailable)?;
        if hits > max {
            self.telemetry.rate_limited(model, scope.word());
            return Err(GatewayError::RateLimited {
                model: model.to_owned(),
                scope,
                retry_after,
            });
        }
        Ok(())
    }
}
