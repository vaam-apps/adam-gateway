//! The person's own models in their model list, and only there.
//!
//! [`OwnKeyCatalogue`] composes the configured catalogue with the models of the caller's own keys. The configured catalogue is
//! asked first, so an own name can never shadow a platform model (and startup refuses a platform id that starts with `own.`).
//! A model is the caller's when the caller's person id is in the directory with a `ready` key that lists it, and the call is
//! spent on that person's own account. Any other name, another person's included, is unknown here, with no trace of it.

use std::sync::Arc;

use async_trait::async_trait;

use super::service::{OwnKeys, Resolved};
use crate::catalogue::{
    Billing, Catalogue, DisplayPrice, ModelEntry, ModelExtras, ModelKind, SharedModel,
};
use crate::identity::Caller;

/// What a model's `provider` reads for an own model: `own:<provider>`. A configured provider id never holds a colon the
/// file's rules allow here, so the call path can tell the two apart without a lookup that could meet a platform key.
pub const PROVIDER_PREFIX: &str = "own:";

/// The catalogue entry of an own model. Display only: no price (billing is none), no window the gateway does not know.
pub(crate) fn entry_of(resolved: &Resolved) -> ModelEntry {
    ModelEntry {
        id: resolved.model.name.clone(),
        name: resolved.model.label.clone(),
        provider: format!("{PROVIDER_PREFIX}{}", resolved.provider.id()),
        provider_model: resolved.model.id.clone(),
        created: 0,
        context_length: 0,
        input_modalities: vec!["text".to_owned()],
        output_modalities: vec!["text".to_owned()],
        supported_parameters: Vec::new(),
        top_provider_context_length: 0,
        max_completion_tokens: 0,
        price: DisplayPrice::default(),
        extras: ModelExtras {
            kind: ModelKind::Text,
            ..ModelExtras::default()
        },
        // The one place that says it: a person's own key pays the provider, and the platform charges nothing.
        billing: Billing::NoCharge,
    }
}

/// The person whose own keys a caller may use: the person id, and only when the spend is the person's own.
fn owner(caller: Option<&Caller>) -> Option<&str> {
    let caller = caller?;
    let person = caller.person_id.as_deref()?;
    (person == caller.account_id).then_some(person)
}

/// The configured catalogue and the caller's own models.
pub struct OwnKeyCatalogue {
    inner: Arc<dyn Catalogue>,
    keys: Arc<OwnKeys>,
}

impl OwnKeyCatalogue {
    /// `inner` with the own models of `keys`.
    #[must_use]
    pub fn new(inner: Arc<dyn Catalogue>, keys: Arc<OwnKeys>) -> Self {
        Self { inner, keys }
    }
}

#[async_trait]
impl Catalogue for OwnKeyCatalogue {
    async fn models(&self, caller: Option<&Caller>) -> Vec<Arc<ModelEntry>> {
        let mut models = self.inner.models(caller).await;
        if let Some(person) = owner(caller) {
            match self.keys.models_of(person).await {
                Ok(own) => models.extend(own.iter().map(|r| Arc::new(entry_of(r)))),
                // A list never fails because of a store: it shows the platform's models. A call to an own model says 503.
                Err(_) => {
                    tracing::warn!("the own-key store did not answer: no own model is listed")
                }
            }
        }
        models
    }

    async fn model(&self, caller: Option<&Caller>, id: &str) -> Option<Arc<ModelEntry>> {
        if let Some(model) = self.inner.model(caller, id).await {
            return Some(model);
        }
        let person = owner(caller)?;
        match self.keys.resolve(person, id).await {
            Ok(found) => found.map(|r| Arc::new(entry_of(&r))),
            Err(_) => None,
        }
    }

    async fn shared(&self, caller: Option<&Caller>, id: &str) -> Option<Arc<SharedModel>> {
        self.inner.shared(caller, id).await
    }

    async fn all_models(&self) -> Vec<Arc<ModelEntry>> {
        self.inner.all_models().await
    }
}
