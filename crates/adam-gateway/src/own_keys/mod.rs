//! A person's own model key, as the gateway knows it (ADR 0137, amendment 2).
//!
//! The orchestrator keeps a key in the vault and tells the gateway its id and version through the internal API
//! ([`internal`]). The gateway reads the key from the vault only when a call needs it ([`vault`], [`cache`]), keeps what it
//! knows about each key in the person's directory ([`directory`]) and never holds the key anywhere else. The key goes to the
//! provider's fixed host and nowhere else ([`provider`], [`checker`]).
//!
//! | Part | Module |
//! |---|---|
//! | The seven providers and their hosts | [`provider`] |
//! | The chat name of a model | [`name`] |
//! | The key in memory | [`secret`], [`cache`] |
//! | The read-only vault | [`vault`] |
//! | The directory, the cap and the counters | [`directory`] |
//! | The check against the provider | [`checker`] |
//! | The rules, in one value | [`service`] |
//! | The internal API | [`internal`] |
//! | A call on an own model: cap, key, adapter, count | [`call`] |
//! | The person's models in the catalogue | [`catalogue`] |
//!
//! The call path is [`call`]: the same rules, applied to each call, with no fallback to a platform key or model.

pub mod cache;
pub mod call;
pub mod catalogue;
pub mod checker;
pub mod config;
pub mod directory;
pub mod internal;
pub mod name;
pub mod provider;
pub mod secret;
pub mod service;
pub mod vault;
pub mod watch;

pub use provider::OwnProvider;
pub use service::OwnKeys;
