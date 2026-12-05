//! The routing key of a call to a model that several providers serve (ADR-AG-0006): what keeps a conversation on one
//! upstream, so the provider's prompt cache serves every turn of it.
//!
//! A call's key is the first rule that applies:
//!
//! 1. **chain**: a create that continues a stored response (`previous_response_id`) goes to the upstream that served
//!    that response, while the model still lists it ([`Routing::chain`]);
//! 2. **`cache_key`**: the caller's `prompt_cache_key` (Responses and Chat Completions), within its account;
//! 3. **conversation**: the account, the model and the conversation's first items: the instructions (or system
//!    prompt) and the first user message. A caller that resends its history sends the same first items on every turn;
//! 4. **account**: the account alone.
//!
//! The catalogue turns the key into an upstream by weighted rendezvous hashing
//! ([`crate::catalogue::SharedModel::pick`]).
//!
//! **The key never leaves the process.** It is a 128-bit digest made here and dropped with the call: its `Debug` names
//! the rule only, and nothing logs, stores or sends it. The metric `llm_upstream_pick_total` names the rule
//! ([`PickReason`]), never the key.

use std::fmt;

use serde_json::Value;
use xxhash_rust::xxh3::Xxh3;

/// The seed of every key digest. It is part of the routing: a new seed moves every conversation to a new upstream once.
const KEY_SEED: u64 = 0x6164_616d_2d72_6b31;

/// Which rule chose a call's upstream: the `reason` label of `llm_upstream_pick_total` (ADR-AG-0006).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PickReason {
    /// The upstream that served the stored response the call continues.
    Chain,
    /// The caller's `prompt_cache_key`.
    CacheKey,
    /// The conversation's first items.
    Conversation,
    /// The account alone.
    Account,
}

impl PickReason {
    /// The label value: `chain`, `cache_key`, `conversation` or `account`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chain => "chain",
            Self::CacheKey => "cache_key",
            Self::Conversation => "conversation",
            Self::Account => "account",
        }
    }
}

/// A call's routing key (rules 2 to 4): a digest of what the rule reads, and the rule. Rule 1 is [`Routing::chain`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RouteKey {
    reason: PickReason,
    digest: u128,
}

impl fmt::Debug for RouteKey {
    // The digest is the key: it is never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteKey")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// A digest of fields, each written with its length, so no two lists of fields write the same bytes.
struct Digest(Xxh3);

impl Digest {
    fn new(rule: &[u8]) -> Self {
        let mut digest = Self(Xxh3::with_seed(KEY_SEED));
        digest.field(rule);
        digest
    }

    fn field(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn tagged(&mut self, tag: u8, bytes: &[u8]) {
        self.0.update(&[tag]);
        self.field(bytes);
    }

    fn finish(&self) -> u128 {
        self.0.digest128()
    }
}

impl RouteKey {
    /// Rule 2: the caller's `prompt_cache_key`, within its account (two accounts that send the same key are two
    /// conversations).
    #[must_use]
    pub fn cache_key(account: &str, key: &str) -> Self {
        let mut digest = Digest::new(b"cache_key");
        digest.field(account.as_bytes());
        digest.field(key.as_bytes());
        Self {
            reason: PickReason::CacheKey,
            digest: digest.finish(),
        }
    }

    /// Rule 3: the conversation of a Responses `request` (the gateway's one internal request, whatever the front door):
    /// its instructions and the system or developer messages before the first user message, then that message. `None`
    /// when the request has neither instructions nor a user message.
    #[must_use]
    pub fn conversation(account: &str, model: &str, request: &Value) -> Option<Self> {
        let first = FirstItems::of(request);
        if first.instructions.is_empty() && first.user.is_none() {
            return None;
        }
        let mut digest = Digest::new(b"conversation");
        digest.field(account.as_bytes());
        digest.field(model.as_bytes());
        for content in first.instructions {
            digest.0.update(b"I");
            write_content(&mut digest, content);
        }
        if let Some(content) = first.user {
            digest.0.update(b"U");
            write_content(&mut digest, content);
        }
        Some(Self {
            reason: PickReason::Conversation,
            digest: digest.finish(),
        })
    }

    /// Rule 4: the account alone.
    #[must_use]
    pub fn account(account: &str) -> Self {
        let mut digest = Digest::new(b"account");
        digest.field(account.as_bytes());
        Self {
            reason: PickReason::Account,
            digest: digest.finish(),
        }
    }

    /// Rules 2 to 4 for one call: `cache_key` when the caller sent a non-empty one, else the conversation of `request`,
    /// else the account.
    #[must_use]
    pub fn of(account: &str, model: &str, request: &Value, cache_key: Option<&str>) -> Self {
        if let Some(key) = cache_key.filter(|key| !key.is_empty()) {
            return Self::cache_key(account, key);
        }
        Self::conversation(account, model, request).unwrap_or_else(|| Self::account(account))
    }

    /// The rule that made this key.
    #[must_use]
    pub fn reason(&self) -> PickReason {
        self.reason
    }

    /// The digest the catalogue scores upstreams with. Never logged, stored or sent.
    pub(crate) fn digest(&self) -> u128 {
        self.digest
    }
}

/// What a call of a shared model is routed by (ADR-AG-0006).
#[derive(Clone, Copy, Debug)]
pub struct Routing<'a> {
    /// Rule 1: the provider and the provider model of the stored response the call continues, when the store recorded
    /// them. It wins while the model still lists that pair; otherwise `key` decides.
    pub chain: Option<(&'a str, &'a str)>,
    /// Rules 2 to 4.
    pub key: RouteKey,
}

/// The first items of a conversation, borrowed from the request.
struct FirstItems<'a> {
    /// `instructions`, then the content of each system or developer message before the first user message.
    instructions: Vec<Content<'a>>,
    /// The content of the first user message.
    user: Option<Content<'a>>,
}

/// A message's content: a string, or a list of parts.
#[derive(Clone, Copy)]
enum Content<'a> {
    Text(&'a str),
    Parts(&'a [Value]),
}

impl<'a> Content<'a> {
    fn of(value: Option<&'a Value>) -> Option<Self> {
        match value? {
            Value::String(text) => Some(Self::Text(text)),
            Value::Array(parts) => Some(Self::Parts(parts)),
            _ => None,
        }
    }
}

impl<'a> FirstItems<'a> {
    fn of(request: &'a Value) -> Self {
        let mut first = Self {
            instructions: Vec::new(),
            user: None,
        };
        match request.get("instructions") {
            Some(Value::String(text)) if !text.is_empty() => {
                first.instructions.push(Content::Text(text));
            }
            Some(Value::Array(items)) => first.messages(items, false),
            _ => {}
        }
        match request.get("input") {
            // A string input is one user message: the same as the list form a later turn resends.
            Some(Value::String(text)) => first.user = Some(Content::Text(text)),
            Some(Value::Array(items)) => first.messages(items, true),
            _ => {}
        }
        first
    }

    /// Walks `items` up to the first user message (when `find_user`), keeping the system and developer messages before it.
    fn messages(&mut self, items: &'a [Value], find_user: bool) {
        for item in items {
            let Some(object) = item.as_object() else {
                continue;
            };
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "message")
            {
                continue;
            }
            let Some(content) = Content::of(object.get("content")) else {
                continue;
            };
            match object.get("role").and_then(Value::as_str) {
                Some("system" | "developer") => self.instructions.push(content),
                Some("user") if find_user => {
                    self.user = Some(content);
                    return;
                }
                _ => {}
            }
        }
    }
}

/// Writes a content so that the forms one conversation may use on different turns write the same bytes: a string and a
/// list of one text part are the same text, and a part's text is read whatever its type calls it (`input_text`, `text`,
/// `output_text`). Any other part is written as its JSON without its `id`, which a caller may add on a later turn.
fn write_content(digest: &mut Digest, content: Content<'_>) {
    match content {
        Content::Text(text) => digest.tagged(b't', text.as_bytes()),
        Content::Parts(parts) => {
            for part in parts {
                let text = part
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|kind| matches!(*kind, "input_text" | "text" | "output_text"))
                    .and(part.get("text"))
                    .and_then(Value::as_str);
                match (text, part) {
                    (Some(text), _) => digest.tagged(b't', text.as_bytes()),
                    (None, Value::Object(object)) => {
                        let mut object = object.clone();
                        object.remove("id");
                        digest.tagged(b'p', Value::Object(object).to_string().as_bytes());
                    }
                    (None, other) => digest.tagged(b'p', other.to_string().as_bytes()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{PickReason, RouteKey};

    fn key(request: &Value) -> RouteKey {
        RouteKey::of("acct", "m", request, None)
    }

    #[test]
    fn a_cache_key_wins_over_the_conversation() {
        let request = json!({"input": "hello", "prompt_cache_key": "ignored here"});
        let keyed = RouteKey::of("acct", "m", &request, Some("conv-1"));
        assert_eq!(keyed.reason(), PickReason::CacheKey);
        assert_eq!(keyed, RouteKey::of("acct", "m", &json!({}), Some("conv-1")));
        // Another account's identical key is another conversation.
        assert_ne!(keyed, RouteKey::of("other", "m", &request, Some("conv-1")));
        // An empty key is no key.
        assert_eq!(
            RouteKey::of("acct", "m", &request, Some("")).reason(),
            PickReason::Conversation
        );
    }

    #[test]
    fn a_request_with_no_first_items_falls_back_to_the_account() {
        for request in [
            json!({}),
            json!({"input": []}),
            json!({"input": [{"type": "function_call_output", "call_id": "c", "output": "x"}]}),
        ] {
            let key = key(&request);
            assert_eq!(key.reason(), PickReason::Account, "{request}");
            assert_eq!(key, RouteKey::account("acct"));
        }
        assert_ne!(RouteKey::account("acct"), RouteKey::account("other"));
    }

    #[test]
    fn a_responses_conversation_keeps_its_key_on_every_turn() {
        let first = json!({"model": "m", "instructions": "be brief", "input": "hello"});
        let second = json!({"model": "m", "instructions": "be brief", "input": [
            {"role": "user", "content": "hello"},
            {"type": "message", "role": "assistant", "id": "msg_1", "content": [{"type": "output_text", "text": "hi"}]},
            {"role": "user", "content": "and then?"},
        ]});
        let third = json!({"model": "m", "instructions": "be brief", "prompt_cache_key": null, "input": [
            {"type": "message", "role": "user", "id": "msg_0", "content": [{"type": "input_text", "text": "hello"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "and then?"}]},
            {"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c", "output": "42"},
        ]});
        let turn = key(&first);
        assert_eq!(turn.reason(), PickReason::Conversation);
        assert_eq!(turn, key(&second));
        assert_eq!(turn, key(&third));
        // Another first message, other instructions, another model or another account is another conversation.
        assert_ne!(
            turn,
            key(&json!({"instructions": "be brief", "input": "hi"}))
        );
        assert_ne!(
            turn,
            key(&json!({"instructions": "be long", "input": "hello"}))
        );
        assert_ne!(turn, RouteKey::of("acct", "other-model", &first, None));
        assert_ne!(turn, RouteKey::of("other", "m", &first, None));
    }

    #[test]
    fn a_chat_completions_conversation_keeps_its_key_on_every_turn() {
        let convert = |body: Value| {
            crate::completions::to_responses_request(&body)
                .expect("a valid Chat Completions request")
                .0
        };
        let first = convert(json!({"model": "m", "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "hello"},
        ]}));
        let second = convert(json!({"model": "m", "messages": [
            {"role": "system", "content": [{"type": "text", "text": "be brief"}]},
            {"role": "user", "content": [{"type": "text", "text": "hello"}]},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "42"},
            {"role": "assistant", "content": "It is 42."},
            {"role": "user", "content": "and then?"},
        ]}));
        let turn = key(&first);
        assert_eq!(turn.reason(), PickReason::Conversation);
        assert_eq!(turn, key(&second));
        let other = convert(json!({"model": "m", "messages": [
            {"role": "system", "content": "be long"},
            {"role": "user", "content": "hello"},
        ]}));
        assert_ne!(turn, key(&other));
    }

    #[test]
    fn a_messages_conversation_keeps_its_key_on_every_turn() {
        let convert = |body: Value| {
            crate::messages::to_responses_request(&body)
                .expect("a valid Messages request")
                .0
        };
        let first = convert(json!({"model": "m", "max_tokens": 100,
            "system": "be brief",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]}]}));
        // A later turn: the system prompt as blocks, and the cache breakpoint moved to the last message.
        let second = convert(json!({"model": "m", "max_tokens": 100,
        "system": [{"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "hello"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Let me look."},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "42"},
                {"type": "text", "text": "and then?", "cache_control": {"type": "ephemeral"}}]},
        ]}));
        let turn = key(&first);
        assert_eq!(turn.reason(), PickReason::Conversation);
        assert_eq!(turn, key(&second));
        let other = convert(json!({"model": "m", "max_tokens": 100,
            "system": "be brief",
            "messages": [{"role": "user", "content": "bonjour"}]}));
        assert_ne!(turn, key(&other));
    }

    #[test]
    fn the_key_is_never_printed() {
        let key = RouteKey::cache_key("acct", "a-secret-conversation-id");
        let printed = format!("{key:?}");
        assert_eq!(printed, "RouteKey { reason: CacheKey, .. }");
        assert!(!printed.contains(&key.digest().to_string()));
        assert!(!printed.contains(&format!("{:x}", key.digest())));
    }
}
