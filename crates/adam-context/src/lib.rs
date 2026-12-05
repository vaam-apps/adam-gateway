//! How much of a model's context window a conversation uses, and on what (ADR-AG-0007).
//!
//! The total comes from the provider: the last turn's real usage. This crate does not guess it. What it estimates is the
//! **split** of that total into eight categories ([`Kind`]), so an app can draw a ring of the context window with each
//! category in its own colour. The rules live here so that the gateway (which answers
//! `GET /openai/v1/responses/{id}/context` for a conversation it stored) and a desktop app (which counts its own
//! conversation locally) show the same numbers for the same conversation.
//!
//! The input is model-agnostic: a list of [`Item`]s, each a [`Kind`] and its [`Part`]s. Map your own messages to it.
//!
//! 1. [`estimate`] counts each item with a [`Counting`] (a BPE tokenizer, or characters when the model has none).
//! 2. [`Estimate::scale_to`] scales the counts so the categories sum to the exact total, with largest-remainder rounding.
//! 3. [`LastTurn::used_tokens`] is the exact total, from the last turn's usage.
//!
//! The crate is synchronous, holds no lock and starts no thread. With the default `tiktoken` feature, counting a long
//! conversation is CPU work: in an async program, run it off the async threads.
//!
//! # Example
//!
//! ```
//! use adam_context::{Counting, Item, Kind, LastTurn, Part, ReasoningReplay, estimate, free_tokens};
//!
//! let items = vec![
//!     Item::text(Kind::Instructions, "You are terse."),
//!     Item::new(Kind::User, vec![Part::text("What is on this picture?"), Part::Image]),
//!     Item::text(Kind::Assistant, "A cat on a chair."),
//! ];
//! // The provider's usage of the last turn: 840 in, 12 out, no reasoning.
//! let last = LastTurn { input_tokens: 840, output_tokens: 12, reasoning_tokens: None };
//! let used = last.used_tokens(ReasoningReplay::Dropped);
//! let breakdown = estimate(&items, Counting::Characters).scale_to(used);
//!
//! assert_eq!(used, 852);
//! assert_eq!(breakdown.total(), used);
//! assert!(breakdown.tokens(Kind::Files) > breakdown.tokens(Kind::User));
//! assert_eq!(free_tokens(128_000, used), 127_148);
//! ```

use std::borrow::Cow;

/// The README's example, compiled and run as a doctest so it stays true.
#[cfg(all(doctest, feature = "tiktoken"))]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

/// Tokens a message costs beyond its text: OpenAI's cookbook figure for chat messages (`tokens_per_message = 3`, the
/// start, role and end markers). Every [`Item`] adds it to its own kind.
pub const PER_ITEM: u64 = 3;

/// The fixed estimate of an image part, in tokens. An image cannot be counted as text. 765 is what OpenAI charges for a
/// 1024×1024 image at high detail (85 + 4 tiles × 170). A provider's own figure varies with the size and the detail.
pub const IMAGE_TOKENS: u64 = 765;

/// The fixed estimate of a file part (a PDF, a document), in tokens. A round figure, not a measurement: a file's real cost
/// depends on its pages and its text, which the conversation does not show.
pub const FILE_TOKENS: u64 = 1_000;

/// The fixed estimate of an audio part, in tokens. A round figure, not a measurement: a clip's real cost depends on its
/// length.
pub const AUDIO_TOKENS: u64 = 1_000;

/// How many characters stand for one token when the split is counted in characters ([`Counting::Characters`]): the
/// fixed estimates and [`PER_ITEM`] are multiplied by it, so they weigh the same against text as with a tokenizer.
pub const CHARS_PER_TOKEN: u64 = 4;

/// A category of the context window. The order of [`Kind::ALL`] is the order of an answer's `categories`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Kind {
    /// The system prompt: `instructions`, and `system` or `developer` messages.
    Instructions,
    /// The tool definitions the model is offered.
    Tools,
    /// What the person wrote.
    User,
    /// What the model wrote as text.
    Assistant,
    /// The model's reasoning that stays in the context.
    Reasoning,
    /// The model's calls of tools: names and arguments.
    ToolCalls,
    /// What the tools answered.
    ToolResults,
    /// Images, files and audio, whoever sent them.
    Files,
}

impl Kind {
    /// Every kind, in the order of an answer.
    pub const ALL: [Self; 8] = [
        Self::Instructions,
        Self::Tools,
        Self::User,
        Self::Assistant,
        Self::Reasoning,
        Self::ToolCalls,
        Self::ToolResults,
        Self::Files,
    ];

    /// The kind's wire name: `instructions`, `tools`, `user`, `assistant`, `reasoning`, `tool_calls`, `tool_results` or
    /// `files`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
            Self::Tools => "tools",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Reasoning => "reasoning",
            Self::ToolCalls => "tool_calls",
            Self::ToolResults => "tool_results",
            Self::Files => "files",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// One part of an [`Item`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part<'a> {
    /// Text, counted with the [`Counting`]. It counts toward the item's kind.
    Text(Cow<'a, str>),
    /// An image: [`IMAGE_TOKENS`], toward [`Kind::Files`] whatever the item's kind.
    Image,
    /// A file: [`FILE_TOKENS`], toward [`Kind::Files`] whatever the item's kind.
    File,
    /// Audio: [`AUDIO_TOKENS`], toward [`Kind::Files`] whatever the item's kind.
    Audio,
    /// Tokens already known (a provider's reasoning count, say). They count toward the item's kind as they are.
    Tokens(u64),
}

impl<'a> Part<'a> {
    /// A text part, borrowed or owned.
    #[must_use]
    pub fn text(text: impl Into<Cow<'a, str>>) -> Self {
        Self::Text(text.into())
    }
}

/// One item of a conversation: a message, a tool call, a tool's answer, a block of reasoning, the instructions or the tool
/// definitions. Each item costs [`PER_ITEM`] beyond its parts, toward its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    /// Where the item's text counts.
    pub kind: Kind,
    /// What the item holds.
    pub parts: Vec<Part<'a>>,
}

impl<'a> Item<'a> {
    /// An item of `kind` with `parts`.
    #[must_use]
    pub fn new(kind: Kind, parts: Vec<Part<'a>>) -> Self {
        Self { kind, parts }
    }

    /// An item of `kind` with one text part.
    #[must_use]
    pub fn text(kind: Kind, text: impl Into<Cow<'a, str>>) -> Self {
        Self::new(kind, vec![Part::text(text)])
    }
}

/// A BPE table to count text with. Both ship inside the `tiktoken-rs` crate, so counting never goes to the network.
#[cfg(feature = "tiktoken")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Tokenizer {
    /// `o200k_base`, the table of OpenAI's current models.
    O200kBase,
    /// `cl100k_base`, the table of the GPT-4 and GPT-3.5 generation.
    Cl100kBase,
}

#[cfg(feature = "tiktoken")]
impl Tokenizer {
    /// The tokens of `text`, special-token text counted as plain text.
    #[must_use]
    pub fn count(self, text: &str) -> u64 {
        let bpe = match self {
            Self::O200kBase => tiktoken_rs::o200k_base_singleton(),
            Self::Cl100kBase => tiktoken_rs::cl100k_base_singleton(),
        };
        u64::try_from(bpe.count_ordinary(text)).unwrap_or(u64::MAX)
    }
}

/// How text is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Counting {
    /// With the model's tokenizer. The split is [`Split::Estimated`].
    #[cfg(feature = "tiktoken")]
    Tokenizer(Tokenizer),
    /// In characters (Unicode scalar values), for a model with no tokenizer. The split is
    /// [`Split::EstimatedByCharacters`].
    Characters,
}

/// How the split was made. The total is exact either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Split {
    /// Counted with the model's tokenizer, then scaled to the total.
    Estimated,
    /// Counted in characters, because the model has no tokenizer, then scaled to the total.
    EstimatedByCharacters,
}

impl Split {
    /// The wire name: `estimated` or `estimated_by_characters`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Estimated => "estimated",
            Self::EstimatedByCharacters => "estimated_by_characters",
        }
    }
}

/// What each category counted, before scaling. With [`Counting::Characters`] the unit is a character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    counts: [u64; 8],
    split: Split,
}

impl Estimate {
    /// The count of one category.
    #[must_use]
    pub const fn get(&self, kind: Kind) -> u64 {
        self.counts[kind.index()]
    }

    /// The sum of the categories.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.counts.iter().fold(0, |sum, n| sum.saturating_add(*n))
    }

    /// How the counts were made.
    #[must_use]
    pub const fn split(&self) -> Split {
        self.split
    }

    /// The counts scaled so the categories sum to `total` exactly ([`scale`]).
    #[must_use]
    pub fn scale_to(&self, total: u64) -> Breakdown {
        let scaled = scale(self.counts, total);
        Breakdown {
            split: self.split,
            categories: Kind::ALL.map(|kind| Category {
                kind,
                tokens: scaled[kind.index()],
            }),
        }
    }
}

/// One category of a [`Breakdown`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Category {
    /// Which category.
    pub kind: Kind,
    /// Its share of the total, in tokens.
    pub tokens: u64,
}

/// The total split into the eight categories. The categories sum to the total exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Breakdown {
    /// How the split was made.
    pub split: Split,
    /// Every category, in the order of [`Kind::ALL`], zeros included.
    pub categories: [Category; 8],
}

impl Breakdown {
    /// The tokens of one category.
    #[must_use]
    pub const fn tokens(&self, kind: Kind) -> u64 {
        self.categories[kind.index()].tokens
    }

    /// The sum of the categories: the total the breakdown was scaled to.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.categories
            .iter()
            .fold(0, |sum, c| sum.saturating_add(c.tokens))
    }
}

/// Count `items` with `counting`, category by category.
///
/// Each item adds [`PER_ITEM`] to its kind. A text part adds its count to the item's kind; an image, file or audio part
/// adds its fixed estimate ([`IMAGE_TOKENS`], [`FILE_TOKENS`], [`AUDIO_TOKENS`]) to [`Kind::Files`]; a
/// [`Part::Tokens`] adds its number to the item's kind. With [`Counting::Characters`], every fixed or known number of
/// tokens is multiplied by [`CHARS_PER_TOKEN`].
///
/// ```
/// use adam_context::{Counting, Item, Kind, PER_ITEM, estimate};
///
/// let counted = estimate(&[Item::text(Kind::User, "hello")], Counting::Characters);
/// assert_eq!(counted.get(Kind::User), 5 + PER_ITEM * 4);
/// ```
#[must_use]
pub fn estimate(items: &[Item<'_>], counting: Counting) -> Estimate {
    let (unit, split) = match counting {
        #[cfg(feature = "tiktoken")]
        Counting::Tokenizer(_) => (1, Split::Estimated),
        Counting::Characters => (CHARS_PER_TOKEN, Split::EstimatedByCharacters),
    };
    let text = |text: &str| -> u64 {
        match counting {
            #[cfg(feature = "tiktoken")]
            Counting::Tokenizer(tokenizer) => tokenizer.count(text),
            Counting::Characters => u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
        }
    };
    let mut counts = [0_u64; 8];
    let mut add = |kind: Kind, n: u64| {
        let at = &mut counts[kind.index()];
        *at = at.saturating_add(n);
    };
    for item in items {
        add(item.kind, PER_ITEM * unit);
        for part in &item.parts {
            match part {
                Part::Text(t) => add(item.kind, text(t)),
                Part::Image => add(Kind::Files, IMAGE_TOKENS * unit),
                Part::File => add(Kind::Files, FILE_TOKENS * unit),
                Part::Audio => add(Kind::Files, AUDIO_TOKENS * unit),
                Part::Tokens(n) => add(item.kind, n.saturating_mul(unit)),
            }
        }
    }
    Estimate { counts, split }
}

/// [`estimate`], then [`Estimate::scale_to`] `total`.
#[must_use]
pub fn breakdown(items: &[Item<'_>], counting: Counting, total: u64) -> Breakdown {
    estimate(items, counting).scale_to(total)
}

/// Scale `counts` (in the order of [`Kind::ALL`]) so they sum to `total` exactly, keeping their proportions.
///
/// Each category first gets the whole part of its share (`count × total / sum`). The tokens still missing, fewer than
/// eight, go one each to the categories with the largest remainders; on a tie, to the one first in [`Kind::ALL`]. A
/// category that counted nothing gets nothing. When nothing was counted at all, the whole total goes to [`Kind::User`].
///
/// ```
/// use adam_context::scale;
///
/// // Three equal thirds of 10: 3, 3, 3, and the last token to the first.
/// assert_eq!(scale([1, 1, 1, 0, 0, 0, 0, 0], 10), [4, 3, 3, 0, 0, 0, 0, 0]);
/// ```
#[must_use]
pub fn scale(counts: [u64; 8], total: u64) -> [u64; 8] {
    let sum: u128 = counts.iter().map(|n| u128::from(*n)).sum();
    let mut out = [0_u64; 8];
    if sum == 0 {
        out[Kind::User.index()] = total;
        return out;
    }
    let mut remainders = [(0_u128, 0_usize); 8];
    let mut given: u64 = 0;
    for (i, count) in counts.iter().enumerate() {
        let product = u128::from(*count) * u128::from(total);
        // The share is at most `total`, so it fits.
        let share = u64::try_from(product / sum).unwrap_or(total);
        out[i] = share;
        given += share;
        remainders[i] = (product % sum, i);
    }
    // Largest remainder first; on a tie, the earlier category.
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let missing = total - given;
    for (_, i) in remainders
        .iter()
        .take(usize::try_from(missing).unwrap_or(usize::MAX))
    {
        out[*i] += 1;
    }
    out
}

/// What the next turn does with the reasoning of the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReasoningReplay {
    /// The provider holds the conversation and keeps the reasoning in it.
    Kept,
    /// The conversation is sent again without its reasoning (the gateway does that when it rebuilds a chain for a
    /// provider that holds none).
    Dropped,
}

/// The usage of the last turn, as the provider reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LastTurn {
    /// Input tokens, cached ones included.
    pub input_tokens: u64,
    /// Output tokens, reasoning tokens included.
    pub output_tokens: u64,
    /// The part of the output spent on reasoning. `None` when the provider did not say.
    pub reasoning_tokens: Option<u64>,
}

impl LastTurn {
    /// The tokens the conversation holds now: the last turn's input and output, as the next turn will send them. With
    /// [`ReasoningReplay::Dropped`], the reasoning tokens are taken off the output (never below zero); an unknown
    /// reasoning count takes nothing off.
    ///
    /// ```
    /// use adam_context::{LastTurn, ReasoningReplay};
    ///
    /// let last = LastTurn { input_tokens: 1000, output_tokens: 300, reasoning_tokens: Some(200) };
    /// assert_eq!(last.used_tokens(ReasoningReplay::Kept), 1300);
    /// assert_eq!(last.used_tokens(ReasoningReplay::Dropped), 1100);
    /// ```
    #[must_use]
    pub fn used_tokens(&self, replay: ReasoningReplay) -> u64 {
        let dropped = match replay {
            ReasoningReplay::Kept => 0,
            ReasoningReplay::Dropped => self.reasoning_tokens.unwrap_or(0).min(self.output_tokens),
        };
        self.input_tokens
            .saturating_add(self.output_tokens - dropped)
    }
}

/// The tokens left in a window of `context_window` when `used` are taken, never below zero.
#[must_use]
pub const fn free_tokens(context_window: u64, used: u64) -> u64 {
    context_window.saturating_sub(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(values: [u64; 8]) -> u64 {
        values.iter().sum()
    }

    #[test]
    fn the_kinds_are_the_eight_of_the_answer_in_order() {
        let names: Vec<&str> = Kind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "instructions",
                "tools",
                "user",
                "assistant",
                "reasoning",
                "tool_calls",
                "tool_results",
                "files"
            ]
        );
        for (i, kind) in Kind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), i);
        }
    }

    #[test]
    fn the_scaled_categories_sum_to_the_total_exactly() {
        let cases: [([u64; 8], u64); 7] = [
            ([1, 1, 1, 0, 0, 0, 0, 0], 10),
            ([7, 0, 13, 29, 0, 3, 5, 765], 1),
            ([7, 0, 13, 29, 0, 3, 5, 765], 0),
            ([7, 0, 13, 29, 0, 3, 5, 765], 999_983),
            ([1, 2, 3, 4, 5, 6, 7, 8], 7),
            ([u64::MAX, u64::MAX, 1, 0, 0, 0, 0, 0], u64::MAX),
            ([3, 3, 3, 3, 3, 3, 3, 3], 13),
        ];
        for (counts, total) in cases {
            let scaled = scale(counts, total);
            assert_eq!(sum(scaled), total, "{counts:?} to {total}");
            for (count, got) in counts.iter().zip(scaled) {
                if *count == 0 {
                    assert_eq!(got, 0, "a category that counted nothing gets nothing");
                }
            }
        }
    }

    #[test]
    fn the_missing_tokens_go_to_the_largest_remainders_then_the_earliest() {
        // 10 × (2, 3, 5) / 10 is exact.
        assert_eq!(
            scale([2, 3, 5, 0, 0, 0, 0, 0], 10),
            [2, 3, 5, 0, 0, 0, 0, 0]
        );
        // 7 × (1, 2, 3, 4) / 10 = 0.7, 1.4, 2.1, 2.8: whole parts 0, 1, 2, 2 (5); the two missing go to .8 then .7.
        assert_eq!(scale([1, 2, 3, 4, 0, 0, 0, 0], 7), [1, 1, 2, 3, 0, 0, 0, 0]);
        // Equal remainders: the earlier categories win.
        assert_eq!(scale([1, 1, 1, 1, 0, 0, 0, 0], 2), [1, 1, 0, 0, 0, 0, 0, 0]);
        // Scaling up keeps the proportions.
        assert_eq!(
            scale([1, 3, 0, 0, 0, 0, 0, 0], 400),
            [100, 300, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn nothing_counted_puts_the_total_on_the_user() {
        assert_eq!(scale([0; 8], 42), [0, 0, 42, 0, 0, 0, 0, 0]);
        let empty = breakdown(&[], Counting::Characters, 42);
        assert_eq!(empty.tokens(Kind::User), 42);
        assert_eq!(empty.total(), 42);
    }

    #[test]
    fn a_non_text_part_counts_its_fixed_estimate_toward_files() {
        let items = [
            Item::new(Kind::User, vec![Part::text("look"), Part::Image]),
            Item::new(Kind::ToolResults, vec![Part::File, Part::Audio]),
        ];
        let counted = estimate(&items, Counting::Characters);
        assert_eq!(
            counted.get(Kind::Files),
            (IMAGE_TOKENS + FILE_TOKENS + AUDIO_TOKENS) * CHARS_PER_TOKEN
        );
        assert_eq!(counted.get(Kind::User), 4 + PER_ITEM * CHARS_PER_TOKEN);
        assert_eq!(counted.get(Kind::ToolResults), PER_ITEM * CHARS_PER_TOKEN);
        assert_eq!(counted.split(), Split::EstimatedByCharacters);
    }

    #[test]
    fn known_tokens_count_as_they_are() {
        let items = [Item::new(Kind::Reasoning, vec![Part::Tokens(500)])];
        assert_eq!(
            estimate(&items, Counting::Characters).get(Kind::Reasoning),
            (500 + PER_ITEM) * CHARS_PER_TOKEN
        );
    }

    #[test]
    fn without_a_tokenizer_the_split_follows_the_characters() {
        let items = [
            Item::text(Kind::User, "a".repeat(88)),
            Item::text(Kind::Assistant, "b".repeat(288)),
        ];
        // 88 + 12 and 288 + 12 characters: a quarter and three quarters.
        let split = breakdown(&items, Counting::Characters, 1000);
        assert_eq!(split.split, Split::EstimatedByCharacters);
        assert_eq!(split.tokens(Kind::User), 250);
        assert_eq!(split.tokens(Kind::Assistant), 750);
        assert_eq!(split.total(), 1000);
    }

    #[cfg(feature = "tiktoken")]
    #[test]
    fn a_tokenizer_counts_tokens_not_characters() {
        let tokenizer = Tokenizer::O200kBase;
        // "hello world" is two tokens in both tables.
        assert_eq!(tokenizer.count("hello world"), 2);
        assert_eq!(Tokenizer::Cl100kBase.count("hello world"), 2);
        let items = [
            Item::text(Kind::Instructions, "hello world"),
            Item::new(Kind::User, vec![Part::Image]),
        ];
        let counted = estimate(&items, Counting::Tokenizer(tokenizer));
        assert_eq!(counted.split(), Split::Estimated);
        assert_eq!(counted.get(Kind::Instructions), 2 + PER_ITEM);
        assert_eq!(counted.get(Kind::User), PER_ITEM);
        assert_eq!(counted.get(Kind::Files), IMAGE_TOKENS);
        assert_eq!(counted.total(), 2 + 2 * PER_ITEM + IMAGE_TOKENS);
    }

    #[test]
    fn the_used_tokens_take_off_dropped_reasoning_only() {
        let last = LastTurn {
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: Some(80),
        };
        // A reasoning count above the output is bounded by it.
        assert_eq!(last.used_tokens(ReasoningReplay::Dropped), 100);
        assert_eq!(last.used_tokens(ReasoningReplay::Kept), 150);
        let unknown = LastTurn {
            reasoning_tokens: None,
            ..last
        };
        assert_eq!(unknown.used_tokens(ReasoningReplay::Dropped), 150);
        assert_eq!(free_tokens(120, 150), 0);
        assert_eq!(free_tokens(200, 150), 50);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn the_wire_names_are_the_answers() {
        let split = breakdown(&[Item::text(Kind::ToolCalls, "f")], Counting::Characters, 3);
        let json = serde_json::to_value(split).expect("json");
        assert_eq!(json["split"], "estimated_by_characters");
        assert_eq!(json["categories"][5]["kind"], "tool_calls");
        assert_eq!(json["categories"][5]["tokens"], 3);
    }
}
