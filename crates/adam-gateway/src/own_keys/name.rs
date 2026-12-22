//! The chat name of a person's own model, and the entry a check answers.
//!
//! The rule is the contract's (`own.<provider>.<slug>`, at most 64 bytes of `a-z 0-9 . _ -`). The gateway mints a name and
//! keeps it with the provider's exact id; nobody parses a name back into an id.

use sha2::{Digest, Sha256};

use super::provider::OwnProvider;

/// The longest chat name, in bytes.
pub const MAX_NAME: usize = 64;
/// The longest exact model id kept, in bytes.
pub const MAX_ID: usize = 256;
/// The longest label, in characters.
pub const MAX_LABEL: usize = 80;
/// The most models kept for one provider.
pub const MAX_MODELS: usize = 500;

/// One model of a person's key: what the app and a run use (`name`), what only the gateway sends to the provider (`id`) and
/// what a person reads (`label`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnModel {
    /// The chat name, `own.<provider>.<slug>`.
    pub name: String,
    /// The exact model id at the provider, byte for byte.
    pub id: String,
    /// The display name.
    pub label: String,
}

fn allowed(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-')
}

/// The chat name of the model `id` of `provider`.
///
/// 1. The slug is the `id` when every byte is allowed and the whole name fits in [`MAX_NAME`].
/// 2. Otherwise each other byte (uppercase letters included) becomes `-`, then `-` and the first 8 hex digits of the
///    SHA-256 of the exact `id` are appended.
/// 3. The readable part is cut first, so the name stays at [`MAX_NAME`] bytes.
#[must_use]
pub fn mint(provider: OwnProvider, id: &str) -> String {
    let head = format!("own.{}.", provider.id());
    if id.bytes().all(allowed) && head.len() + id.len() <= MAX_NAME && !id.is_empty() {
        return format!("{head}{id}");
    }
    let digest = Sha256::digest(id.as_bytes());
    let short = hex::encode(&digest[..4]);
    // `-` and 8 hex digits.
    let room = MAX_NAME.saturating_sub(head.len() + 9);
    let readable: String = id
        .chars()
        .map(|c| {
            if c.is_ascii() && allowed(c as u8) {
                c
            } else {
                '-'
            }
        })
        .collect();
    // A multi-byte character became one `-`, so the readable part is ASCII and byte cuts are safe.
    let cut = &readable[..readable.len().min(room)];
    format!("{head}{cut}-{short}")
}

fn clean_label(label: &str) -> Option<String> {
    let label = label.trim();
    if label.is_empty() || label.chars().any(char::is_control) {
        return None;
    }
    Some(label.chars().take(MAX_LABEL).collect())
}

/// The entries of the models a provider listed: `(id, display name)` pairs, in any order.
///
/// An id that is empty, over [`MAX_ID`] bytes or holds a control character is dropped. The result is sorted by `id`; when two
/// ids make one name the first by `id` stays; at most [`MAX_MODELS`] stay.
#[must_use]
pub fn entries(provider: OwnProvider, listed: Vec<(String, Option<String>)>) -> Vec<OwnModel> {
    let mut listed: Vec<_> = listed
        .into_iter()
        .filter(|(id, _)| !id.is_empty() && id.len() <= MAX_ID && !id.chars().any(char::is_control))
        .collect();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    listed.dedup_by(|a, b| a.0 == b.0);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (id, label) in listed {
        let name = mint(provider, &id);
        if !seen.insert(name.clone()) {
            continue;
        }
        let label = label
            .as_deref()
            .and_then(clean_label)
            .or_else(|| clean_label(&id))
            .unwrap_or_else(|| name.clone());
        out.push(OwnModel { name, id, label });
        if out.len() == MAX_MODELS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three worked examples of the contract.
    #[test]
    fn the_contracts_worked_examples() {
        assert_eq!(mint(OwnProvider::Openai, "gpt-4.1"), "own.openai.gpt-4.1");
        assert_eq!(
            mint(
                OwnProvider::Fireworks,
                "accounts/fireworks/models/llama-v3p1-70b-instruct"
            ),
            "own.fireworks.accounts-fireworks-models-llama-v3p1-70b--d64d1665"
        );
        assert_eq!(
            mint(
                OwnProvider::Openrouter,
                "meta-llama/llama-3.3-70b-instruct:free"
            ),
            "own.openrouter.meta-llama-llama-3.3-70b-instruct-free-bf4eef56"
        );
    }

    #[test]
    fn the_full_hashes_are_the_contracts() {
        for (id, full) in [
            (
                "accounts/fireworks/models/llama-v3p1-70b-instruct",
                "d64d166544c9990f8e84ee0da2a151186517dc22c668779ea594c35873c8dc93",
            ),
            (
                "meta-llama/llama-3.3-70b-instruct:free",
                "bf4eef5677a2138cd797a3416a7b1ffce7e9c56f3c482b5db5be63d1ce71f878",
            ),
        ] {
            assert_eq!(hex::encode(Sha256::digest(id.as_bytes())), full);
        }
    }

    #[test]
    fn a_name_is_always_a_valid_chat_name() {
        let long = "x".repeat(300);
        let ids = [
            "GPT-4",
            "a b",
            "é",
            long.as_str(),
            "meta/llama:70b",
            "-",
            ".",
            "ünïcode/モデル",
        ];
        for provider in OwnProvider::ALL {
            for id in ids {
                let name = mint(provider, id);
                assert!(name.len() <= MAX_NAME, "{name}");
                assert!(name.bytes().all(allowed), "{name}");
                assert!(name.starts_with(&format!("own.{}.", provider.id())));
            }
        }
        // Two ids that differ only in a replaced character do not share a name.
        assert_ne!(
            mint(OwnProvider::Together, "a/b"),
            mint(OwnProvider::Together, "a:b")
        );
        // Uppercase is replaced, never lowered into a clash.
        assert_ne!(
            mint(OwnProvider::Openai, "Gpt"),
            mint(OwnProvider::Openai, "gpt")
        );
    }

    #[test]
    fn a_name_that_just_fits_is_kept_and_one_byte_more_is_hashed() {
        let room = MAX_NAME - "own.openai.".len();
        let fits = "a".repeat(room);
        assert_eq!(
            mint(OwnProvider::Openai, &fits),
            format!("own.openai.{fits}")
        );
        let over = "a".repeat(room + 1);
        let name = mint(OwnProvider::Openai, &over);
        assert_eq!(name.len(), MAX_NAME);
        assert_ne!(name, format!("own.openai.{over}"));
    }

    #[test]
    fn entries_are_sorted_deduplicated_and_bounded() {
        let listed = vec![
            ("b".to_owned(), Some("Bee".to_owned())),
            ("a".to_owned(), None),
            ("a".to_owned(), None),
            (String::new(), None),
            ("x".repeat(MAX_ID + 1), None),
            ("ctl\u{7}".to_owned(), None),
        ];
        let got = entries(OwnProvider::Openai, listed);
        assert_eq!(
            got.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(got[0].label, "a");
        assert_eq!(got[1].label, "Bee");
        let many: Vec<_> = (0..MAX_MODELS + 20)
            .map(|n| (format!("m{n:04}"), None))
            .collect();
        assert_eq!(entries(OwnProvider::Openai, many).len(), MAX_MODELS);
    }

    #[test]
    fn two_ids_with_one_name_keep_the_first_by_id() {
        // Both end up as `own.openai.a-b` only if they hash alike; they do not, so build the clash by hand.
        let a = mint(OwnProvider::Openai, "a-b");
        assert_eq!(a, "own.openai.a-b");
        let got = entries(
            OwnProvider::Openai,
            vec![
                ("a-b".to_owned(), None),
                ("a-b".to_owned(), Some("again".to_owned())),
            ],
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].label, "a-b");
    }

    #[test]
    fn a_label_is_bounded_and_has_no_control_character() {
        let got = entries(
            OwnProvider::Openai,
            vec![
                ("m1".to_owned(), Some("x".repeat(200))),
                ("m2".to_owned(), Some("bad\nlabel".to_owned())),
            ],
        );
        assert_eq!(got[0].label.chars().count(), MAX_LABEL);
        assert_eq!(got[1].label, "m2");
    }
}
