//! What the gateway does with a person's own keys: check, forget, cap, status, served, and the lookup a call makes.
//!
//! One value, [`OwnKeys`], holds the ports (directory, vault, checker) and the cache. The internal API, the model lists and the
//! call path all go through it, so the rules are in one place:
//!
//! * the key belongs to the person id and to nobody else; every method takes it and reads that person's entries only;
//! * a store or a vault that does not answer is an error, never an empty answer: an unreadable cap is not "no cap";
//! * a key is read from the vault by id and version, held for at most 60 s, and wiped.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::cache::KeyCache;
use super::checker::{CheckFailure, Checker};
use super::directory::{DirEntry, KeyState, OwnKeyDirectory, StoreError};
use super::name::{self, OwnModel};
use super::provider::OwnProvider;
use super::secret::OwnKey;
use super::vault::{OwnKeyVault, VaultError, is_vault_id};

/// The largest daily cap: 2^53 - 1, what a JSON number holds exactly.
pub const MAX_CAP: u64 = (1 << 53) - 1;

/// Why a check, forget or cap did not go through. Each is one answer of the contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnKeyError {
    /// The provider is not in the closed list, or the deployment did not turn it on.
    UnknownProvider,
    /// The request is not what the route reads.
    BadRequest,
    /// The version is lower than the one that serves.
    StaleVersion,
    /// The vault did not give the key.
    Vault,
    /// The provider refused the check.
    Provider(CheckFailure),
    /// The store of the directory did not answer.
    Store,
    /// The person holds no key for the provider.
    NoKey,
    /// The cap is not a whole number from 1 to [`MAX_CAP`].
    BadCap,
    /// The person's entry changed while the check ran (a forget, a cap, another check): nothing was stored, and the caller
    /// repeats the check.
    Changed,
}

impl From<StoreError> for OwnKeyError {
    fn from(_: StoreError) -> Self {
        Self::Store
    }
}

/// The most time all the vault work of a check or a call may take.
pub const VAULT_DEADLINE: Duration = Duration::from_secs(3);

/// The most time a whole check may take: the vault, the provider and the write.
pub const CHECK_DEADLINE: Duration = Duration::from_secs(20);

/// A model of a person's own, found by its chat name for a call. The entry is shared by every model of one provider: a lookup
/// never copies the person's whole list.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// The provider.
    pub provider: OwnProvider,
    /// The model.
    pub model: OwnModel,
    /// The entry of the key.
    pub entry: Arc<DirEntry>,
}

/// The own keys of a deployment.
pub struct OwnKeys {
    on: BTreeSet<OwnProvider>,
    directory: Arc<dyn OwnKeyDirectory>,
    vault: Arc<dyn OwnKeyVault>,
    checker: Checker,
    cache: Arc<KeyCache>,
}

impl std::fmt::Debug for OwnKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnKeys")
    }
}

fn rfc3339(secs: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp(secs, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// What the status route lists for one provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLine {
    /// The provider id.
    pub provider: &'static str,
    /// `ready` or `refused`.
    pub state: &'static str,
    /// RFC 3339 in UTC, or none.
    pub last_used_at: Option<String>,
}

impl OwnKeys {
    /// The own keys of `providers` over the given ports. `cache_ttl` is capped at 60 s.
    #[must_use]
    pub fn new(
        providers: impl IntoIterator<Item = OwnProvider>,
        directory: Arc<dyn OwnKeyDirectory>,
        vault: Arc<dyn OwnKeyVault>,
        checker: Checker,
        cache_ttl: Duration,
    ) -> Self {
        Self {
            // A provider whose check cannot tell a key from none is never on, whatever the caller says.
            on: providers.into_iter().filter(|p| p.verifiable()).collect(),
            directory,
            vault,
            checker,
            cache: Arc::new(KeyCache::new(cache_ttl)),
        }
    }

    /// The cache, for a test.
    #[must_use]
    pub fn cache(&self) -> &KeyCache {
        &self.cache
    }

    /// Start the sweeper that drops the keys that ended. Call it once, from the root, inside the runtime.
    pub fn spawn_sweeper(&self) {
        super::cache::spawn_sweeper(&self.cache);
    }

    /// Whether the deployment serves `provider`.
    #[must_use]
    pub fn serves(&self, provider: OwnProvider) -> bool {
        self.on.contains(&provider)
    }

    fn provider(&self, id: &str) -> Result<OwnProvider, OwnKeyError> {
        OwnProvider::parse(id)
            .filter(|p| self.on.contains(p))
            .ok_or(OwnKeyError::UnknownProvider)
    }

    /// Check a new version of a person's key and, on a pass, serve it from then on, with `cap` as its daily cap (the caller is the
    /// source of truth for it, so a repeated check can never bring a capped key back uncapped).
    ///
    /// The whole check is bound by [`CHECK_DEADLINE`], and the vault work by [`VAULT_DEADLINE`]. A check whose caller has gone is
    /// dropped where it stands and stores nothing; the write is one step that happens only if the entry is as the check read it.
    ///
    /// # Errors
    /// [`OwnKeyError`]. A failed check changes nothing.
    pub async fn check(
        &self,
        person: &str,
        provider: &str,
        vault_id: &str,
        version: u64,
        cap: Option<u64>,
    ) -> Result<Vec<OwnModel>, OwnKeyError> {
        tokio::time::timeout(
            CHECK_DEADLINE,
            self.check_within(person, provider, vault_id, version, cap),
        )
        .await
        .unwrap_or(Err(OwnKeyError::Provider(CheckFailure::Unreachable)))
    }

    async fn check_within(
        &self,
        person: &str,
        provider: &str,
        vault_id: &str,
        version: u64,
        cap: Option<u64>,
    ) -> Result<Vec<OwnModel>, OwnKeyError> {
        let provider = self.provider(provider)?;
        if !is_vault_id(vault_id) || version == 0 {
            return Err(OwnKeyError::BadRequest);
        }
        if cap.is_some_and(|c| c == 0 || c > MAX_CAP) {
            return Err(OwnKeyError::BadCap);
        }
        let (old, stamp) = self.directory.get_stamped(person, provider).await?;
        if old.as_ref().is_some_and(|e| version < e.version) {
            return Err(OwnKeyError::StaleVersion);
        }
        // Held here only: wiped when this function ends.
        let key =
            tokio::time::timeout(VAULT_DEADLINE, self.vault.read(vault_id, provider, version))
                .await
                .map_err(|_| OwnKeyError::Vault)?
                .map_err(|_: VaultError| OwnKeyError::Vault)?;
        let listed = self
            .checker
            .list(provider, &key)
            .await
            .map_err(OwnKeyError::Provider)?;
        // A provider that echoes the key in a model's id or name must not make the directory, or the answer, hold it.
        let text = key.expose();
        let listed = listed
            .into_iter()
            .filter(|(id, _)| !id.contains(text))
            .map(|(id, label)| (id, label.filter(|l| !l.contains(text))))
            .collect();
        let models = name::entries(provider, listed);
        let entry = DirEntry {
            vault_id: vault_id.to_owned(),
            version,
            models: models.clone(),
            state: KeyState::Ready,
            cap,
            last_used_at: None,
            eid: String::new(),
        };
        if !self
            .directory
            .put_checked(person, provider, &stamp, &entry)
            .await?
        {
            return Err(OwnKeyError::Changed);
        }
        // The next call reads the new version.
        self.cache.forget(person, provider).await;
        Ok(models)
    }

    /// Drop everything held for one provider of a person. The cache goes first, so it is gone even when the store is down.
    ///
    /// # Errors
    /// [`OwnKeyError::UnknownProvider`] and [`OwnKeyError::Store`].
    pub async fn forget(&self, person: &str, provider: &str) -> Result<(), OwnKeyError> {
        let provider = OwnProvider::parse(provider).ok_or(OwnKeyError::UnknownProvider)?;
        self.cache.forget(person, provider).await;
        let removed = self.directory.remove(person, provider).await;
        // A call may have read the key between the two steps, while the entry still stood: clear it again, whatever the store said.
        self.cache.forget(person, provider).await;
        removed?;
        Ok(())
    }

    /// Drop everything held for a person, the monthly meter included.
    ///
    /// # Errors
    /// [`OwnKeyError::Store`].
    pub async fn forget_all(&self, person: &str) -> Result<(), OwnKeyError> {
        self.cache.forget_person(person).await;
        let removed = self.directory.remove_person(person).await;
        self.cache.forget_person(person).await;
        removed?;
        Ok(())
    }

    /// Set (or clear) the daily token cap of one key.
    ///
    /// # Errors
    /// [`OwnKeyError`].
    pub async fn set_cap(
        &self,
        person: &str,
        provider: &str,
        cap: Option<u64>,
    ) -> Result<(), OwnKeyError> {
        let provider = self.provider(provider)?;
        if cap.is_some_and(|c| c == 0 || c > MAX_CAP) {
            return Err(OwnKeyError::BadCap);
        }
        if self.directory.set_cap(person, provider, cap).await? {
            Ok(())
        } else {
            Err(OwnKeyError::NoKey)
        }
    }

    /// The state of each key the person holds.
    ///
    /// # Errors
    /// [`OwnKeyError::Store`].
    pub async fn status(&self, person: &str) -> Result<Vec<StatusLine>, OwnKeyError> {
        let mut lines: Vec<_> = self
            .directory
            .all(person)
            .await?
            .into_iter()
            // A provider the deployment switched off is left out: "no news" for the caller, never `refused` (that word is the
            // provider's own refusal of a key).
            .filter(|(provider, _)| self.on.contains(provider))
            .map(|(provider, entry)| StatusLine {
                provider: provider.id(),
                state: match entry.state {
                    KeyState::Ready => "ready",
                    KeyState::Refused => "refused",
                },
                last_used_at: entry.last_used_at.and_then(rfc3339),
            })
            .collect();
        lines.sort_by_key(|l| l.provider);
        Ok(lines)
    }

    /// The tokens served on the person's keys in `month` (`YYYY-MM`), by chat name.
    ///
    /// # Errors
    /// [`OwnKeyError::BadRequest`] for a month that is not `YYYY-MM`, [`OwnKeyError::Store`].
    pub async fn served(
        &self,
        person: &str,
        month: &str,
    ) -> Result<std::collections::BTreeMap<String, u64>, OwnKeyError> {
        let bytes = month.as_bytes();
        let shaped = bytes.len() == 7
            && bytes[4] == b'-'
            && bytes[..4].iter().all(u8::is_ascii_digit)
            && bytes[5..].iter().all(u8::is_ascii_digit)
            && matches!(
                &month[5..],
                "01" | "02" | "03" | "04" | "05" | "06" | "07" | "08" | "09" | "10" | "11" | "12"
            );
        if !shaped {
            return Err(OwnKeyError::BadRequest);
        }
        Ok(self.directory.served(person, month).await?)
    }

    /// The models of the person's keys that are `ready` and whose provider is on, sorted by name. A store that does not answer is
    /// an error: the caller decides what a list shows then.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn models_of(&self, person: &str) -> Result<Vec<Resolved>, StoreError> {
        let mut out = Vec::new();
        for (provider, entry) in self.directory.all(person).await? {
            if entry.state != KeyState::Ready || !self.on.contains(&provider) {
                continue;
            }
            let entry = Arc::new(entry);
            for model in &entry.models {
                out.push(Resolved {
                    provider,
                    model: model.clone(),
                    entry: Arc::clone(&entry),
                });
            }
        }
        out.sort_by(|a, b| a.model.name.cmp(&b.model.name));
        Ok(out)
    }

    /// The model `name` of this person, when it is in the person's list, its key is `ready` and its provider is on. Another
    /// person's name, an unknown name, a refused key and a provider that is off all give `None`, the same answer. Only the
    /// provider the name carries is read.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn resolve(&self, person: &str, name: &str) -> Result<Option<Resolved>, StoreError> {
        let Some(provider) = name
            .strip_prefix("own.")
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(provider, _)| OwnProvider::parse(provider))
            .filter(|p| self.on.contains(p))
        else {
            return Ok(None);
        };
        let Some(entry) = self.directory.get(person, provider).await? else {
            return Ok(None);
        };
        if entry.state != KeyState::Ready {
            return Ok(None);
        }
        let entry = Arc::new(entry);
        Ok(entry
            .models
            .iter()
            .find(|m| m.name == name)
            .cloned()
            .map(|model| Resolved {
                provider,
                model,
                entry: Arc::clone(&entry),
            }))
    }

    /// The key to put on a call to `provider`: from the cache when it holds this vault id and version, else read from the vault and
    /// held for at most 60 s. The key is kept only if the person's entry is still the one it was read for, and no forget came in
    /// while it was read.
    ///
    /// # Errors
    /// [`VaultError`]: `Missing` when the entry changed or went while the key was read.
    pub async fn key_for(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<Arc<OwnKey>, VaultError> {
        if !self.on.contains(&provider) {
            return Err(VaultError::Missing);
        }
        if let Some(key) = self
            .cache
            .get(person, provider, &entry.vault_id, entry.version)
            .await
        {
            return Ok(key);
        }
        let began = self.cache.begin().await;
        let key = Arc::new(
            tokio::time::timeout(
                VAULT_DEADLINE,
                self.vault.read(&entry.vault_id, provider, entry.version),
            )
            .await
            .map_err(|_| VaultError::Unavailable)??,
        );
        // The entry may have been forgotten, replaced or refused while the vault was read.
        match self.directory.get(person, provider).await {
            Ok(Some(now))
                if now.vault_id == entry.vault_id
                    && now.version == entry.version
                    && now.state == KeyState::Ready => {}
            Ok(_) => return Err(VaultError::Missing),
            Err(_) => return Err(VaultError::Unavailable),
        }
        self.cache
            .put(
                person,
                provider,
                &entry.vault_id,
                entry.version,
                Arc::clone(&key),
                began,
            )
            .await;
        Ok(key)
    }
}
