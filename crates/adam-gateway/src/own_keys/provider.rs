//! The closed list of providers a person may bring a key for, each with its fixed host.
//!
//! No address ever comes from a person, a request or the configuration: the host of each provider is in this file. The
//! configuration only says which of the seven are on. The paths of the model lists are *unverified* (no real call was made
//! while writing this; each is the path the provider documents for listing models), so a wrong one shows as a failed check
//! on the first real key, never as a call to another host.

/// How a provider lists its models and reads a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListWire {
    /// `GET {base}{path}` with `Authorization: Bearer <key>`; the answer is `{data: [{id, name?}]}`.
    Bearer,
    /// `GET {base}{path}` with `x-api-key: <key>` and `anthropic-version`; the answer is `{data: [{id, display_name?}]}`.
    Anthropic,
}

/// One of the seven providers of ADR 0137. A closed enum: a new provider is a new variant, which every `match` must handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OwnProvider {
    /// OpenAI.
    Openai,
    /// Anthropic.
    Anthropic,
    /// DeepInfra.
    Deepinfra,
    /// OpenRouter.
    Openrouter,
    /// Fireworks.
    Fireworks,
    /// Together.
    Together,
    /// Mistral.
    Mistral,
}

impl OwnProvider {
    /// Every provider, in the order of the contract.
    pub const ALL: [Self; 7] = [
        Self::Openai,
        Self::Anthropic,
        Self::Deepinfra,
        Self::Openrouter,
        Self::Fireworks,
        Self::Together,
        Self::Mistral,
    ];

    /// Whether a check of this provider can tell a key from none. DeepInfra's model list answers an anonymous caller when a key lacks
    /// the scope that the list asks for (*verified* 2026-12-22 against its documentation), and the one route its documentation
    /// names that needs a key (`/v1/me`) needs the `account:read` scope, which a key made for inference does not carry. So a check
    /// could store a key that was never valid as `ready`: DeepInfra stays off, whatever the file says, until a check that needs only
    /// an inference key has been tried with a real key.
    #[must_use]
    pub const fn verifiable(self) -> bool {
        !matches!(self, Self::Deepinfra)
    }

    /// The id the contract and the chat names use.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Deepinfra => "deepinfra",
            Self::Openrouter => "openrouter",
            Self::Fireworks => "fireworks",
            Self::Together => "together",
            Self::Mistral => "mistral",
        }
    }

    /// The provider with this id, or `None`: the list is closed.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    /// The fixed origin of the provider's API.
    #[must_use]
    pub const fn host(self) -> &'static str {
        match self {
            Self::Openai => "https://api.openai.com",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Deepinfra => "https://api.deepinfra.com",
            Self::Openrouter => "https://openrouter.ai",
            Self::Fireworks => "https://api.fireworks.ai",
            Self::Together => "https://api.together.xyz",
            Self::Mistral => "https://api.mistral.ai",
        }
    }

    /// The path of the model list, under [`Self::host`].
    #[must_use]
    pub const fn list_path(self) -> &'static str {
        match self {
            Self::Openai | Self::Anthropic | Self::Together | Self::Mistral => "/v1/models",
            Self::Deepinfra => "/v1/openai/models",
            // `/api/v1/models` is public and answers any string: the user's own list needs the key.
            Self::Openrouter => "/api/v1/models/user",
            Self::Fireworks => "/inference/v1/models",
        }
    }

    /// How the list is asked for and read.
    #[must_use]
    pub const fn wire(self) -> ListWire {
        match self {
            Self::Anthropic => ListWire::Anthropic,
            _ => ListWire::Bearer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_closed_and_each_host_is_https_and_fixed() {
        assert_eq!(OwnProvider::ALL.len(), 7);
        for provider in OwnProvider::ALL {
            assert_eq!(OwnProvider::parse(provider.id()), Some(provider));
            assert!(provider.host().starts_with("https://"));
            assert!(!provider.host().ends_with('/'));
            assert!(provider.list_path().starts_with('/'));
        }
        for bad in ["", "OpenAI", "openai ", "acme", "openai/x", "own.openai"] {
            assert_eq!(OwnProvider::parse(bad), None, "{bad:?}");
        }
    }
}
