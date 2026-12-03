//! What the edge and the identity provider agree on about the edge's Redis: the prefix of every key.
//!
//! The identity provider writes the sealed record of each device key (`<prefix>cert:{<kid>}`) and the denials
//! (`<prefix>deny:...`); the edge reads them under its own `redis.keyPrefix`. A record written under
//! another prefix is never found, so no real device's request passes. Both sides take their default from
//! [`KEY_PREFIX`] and check a configured prefix with [`valid_key_prefix`], so the two settings can only
//! differ when a deployment sets one and not the other.

/// The prefix both sides use when their file names none.
pub const KEY_PREFIX: &str = "edge:";

/// Whether `prefix` may prefix the edge's keys: at most 64 characters of letters, digits, `:`, `-`, `_`
/// or `.`. Braces are refused: they are Redis Cluster hash tags, and every key puts its own tag after
/// the prefix. An empty prefix is allowed (a Redis of its own).
#[must_use]
pub fn valid_key_prefix(prefix: &str) -> bool {
    prefix.len() <= 64
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
}

/// The rule's text, for a file error that names the key.
pub const KEY_PREFIX_RULE: &str = "expected at most 64 characters: letters, digits, `:`, `-`, `_` or `.` (no braces: they are hash tags)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_and_a_test_prefix_are_valid_and_a_hash_tag_is_not() {
        assert!(valid_key_prefix(KEY_PREFIX));
        assert!(valid_key_prefix("edge-test:"));
        assert!(valid_key_prefix(""));
        assert!(!valid_key_prefix("a{b}:"));
        assert!(!valid_key_prefix(&"x".repeat(65)));
    }
}
