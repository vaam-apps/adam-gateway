//! Why adam-treasury gave no answer. The class decides what a caller does; the text is never an audit field, because it can
//! name a URL.

/// What a caller does about a failure, never read from the variant's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// adam-treasury could not be reached, answered 5xx, or gave no token: the same call may be sent again.
    Unavailable,
    /// adam-treasury answered 401 or 403: this service's token is not accepted, or (headers mode) the headers are missing
    /// or differ from the arguments. A deployment fault.
    Refused,
    /// The call is wrong (400 or 422): a contract drift between the two services.
    Invalid,
    /// The answer is a refusal that retrying does not change (409): a payment that differs from what was recorded, a
    /// reversal over its cap.
    Conflict,
}

/// A failure of a call to adam-treasury.
#[derive(Debug, thiserror::Error)]
pub enum BillingError {
    /// The call failed; the class says how.
    #[error("adam-treasury did not answer ({0:?})")]
    Failed(ErrorClass),
    /// adam-treasury answered with a refusal that names its rule (`unknown_currency`, `unknown_account`: the word its
    /// message starts with, `[a-z0-9_]` only). The text after the word is never kept: it can name a value.
    #[error("adam-treasury refused: {rule} ({class:?})")]
    Rejected {
        /// How a caller treats it.
        class: ErrorClass,
        /// The rule's name.
        rule: String,
    },
    /// The payment or the refund is not settled at the provider (pending, canceled, not ours): nothing was booked and a
    /// later call may book it.
    #[error("adam-treasury booked nothing: {0}")]
    NotSettled(String),
    /// The adapter is not configured (no URL, or a service call with no token source).
    #[error("adam-treasury is not configured: {0}")]
    NotConfigured(&'static str),
    /// A value this crate cannot send or read (an amount outside i64, an id with a character the API refuses).
    #[error("a value adam-treasury cannot take: {0}")]
    BadValue(&'static str),
}

impl BillingError {
    /// The class, for an audit row's `failed:<class>` and for deciding to retry.
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Failed(class) | Self::Rejected { class, .. } => *class,
            Self::NotConfigured(_) => ErrorClass::Unavailable,
            Self::NotSettled(_) => ErrorClass::Conflict,
            Self::BadValue(_) => ErrorClass::Invalid,
        }
    }

    /// The word of the class, `[a-z_]` only.
    #[must_use]
    pub fn word(&self) -> &'static str {
        match self.class() {
            ErrorClass::Unavailable => "unreachable",
            ErrorClass::Refused => "upstream_refused",
            ErrorClass::Invalid => "upstream_invalid",
            ErrorClass::Conflict => "upstream_conflict",
        }
    }
}

impl BillingError {
    /// The name of the rule adam-treasury refused the call by (`unknown_currency`), when it named one. A fixed word, safe
    /// to log and to put in an audit row.
    #[must_use]
    pub fn rule(&self) -> Option<&str> {
        match self {
            Self::Rejected { rule, .. } => Some(rule),
            _ => None,
        }
    }
}

/// The rule name a refusal message starts with: `unknown_currency: a currency the operator has not named` gives
/// `unknown_currency`. `None` when the message does not start with a word of lower-case letters, digits and `_` of at
/// most 40 characters followed by `:` (a proxy's page, an empty body): such text is never logged.
#[must_use]
pub fn rule_of(message: &str) -> Option<&str> {
    let (word, _) = message.split_once(':')?;
    let word = word.trim();
    let fixed = !word.is_empty()
        && word.len() <= 40
        && word
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    fixed.then_some(word)
}

#[cfg(test)]
mod tests {
    use super::rule_of;

    #[test]
    fn a_rule_is_the_word_before_the_colon_and_nothing_else_is_kept() {
        assert_eq!(
            rule_of("unknown_currency: a currency the operator has not named"),
            Some("unknown_currency")
        );
        assert_eq!(rule_of("unknown_account:x"), Some("unknown_account"));
        for text in [
            "",
            "no colon here",
            "<html>502: bad gateway</html>",
            "Unknown_Currency: x",
            ": x",
            &format!("{}: x", "a".repeat(41)),
        ] {
            assert_eq!(rule_of(text), None, "{text:?}");
        }
    }
}
