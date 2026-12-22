//! A person's provider key in memory: wiped when dropped, never printed.

use zeroize::Zeroizing;

/// A key. It has no `Debug`, `Display`, `Clone` or `Serialize`: the only way to see it is [`Self::expose`], which the code
/// that puts it on a request to the provider's fixed host calls. It is wiped when it is dropped.
pub struct OwnKey(Zeroizing<String>);

impl OwnKey {
    /// A key from its text.
    #[must_use]
    pub fn new(text: String) -> Self {
        Self(Zeroizing::new(text))
    }

    /// The key's text, for the one request that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for OwnKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_key() {
        let key = OwnKey::new("sk-PLANTED-SECRET".to_owned());
        assert!(!format!("{key:?}").contains("PLANTED"));
        assert!(!format!("{:?}", Some(&key)).contains("PLANTED"));
        assert_eq!(key.expose(), "sk-PLANTED-SECRET");
    }
}
