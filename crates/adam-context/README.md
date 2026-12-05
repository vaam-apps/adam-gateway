# adam-context

The rules of a conversation's context breakdown (ADR-AG-0007): how much of a model's context window the conversation uses, split
into eight categories. The gateway answers `GET /openai/v1/responses/{id}/context` with them ([the reference](../../docs/context.md)).
A desktop app that counts its own conversations uses the same crate, so every app shows the same numbers.

The crate takes a model-agnostic list of items, a way to count text and an exact total. It returns the total split into
categories that sum to it exactly. It knows no wire format, starts no thread and needs no async runtime.

## Add it

The crate is not on crates.io. Pin it to a gateway release tag:

```toml
[dependencies]
adam-context = { git = "https://github.com/vaam-apps/adam-gateway", tag = "adam-gateway-v5.2.0" }
```

Use the first `adam-gateway-v…` tag that contains the crate, or a later one. The crate follows the gateway's releases and has no
tag of its own. It needs Rust 1.98 or later, the workspace's MSRV.

| Feature | Default | What it adds |
|---|---|---|
| `tiktoken` | on | `Tokenizer` and `Counting::Tokenizer`: OpenAI's `o200k_base` and `cl100k_base` tables, from `tiktoken-rs`. The tables ship inside that crate, so counting never goes to the network |
| `serde` | off | `Serialize` and `Deserialize` for `Kind`, `Split`, `Tokenizer`, `Category` and `Breakdown`, in the gateway's wire names |

Without `tiktoken`, the crate has no dependency, and counts in characters only.

## Use it

```rust
use adam_context::{Counting, Item, Kind, LastTurn, Part, ReasoningReplay, Tokenizer, estimate, free_tokens};

let items = vec![
    Item::text(Kind::Instructions, "You are terse."),
    Item::new(Kind::User, vec![Part::text("What is on this picture?"), Part::Image]),
    Item::text(Kind::Assistant, "A cat on a chair."),
];
// The provider's usage of the last turn.
let last = LastTurn { input_tokens: 840, output_tokens: 12, reasoning_tokens: None };
let used = last.used_tokens(ReasoningReplay::Dropped);
let breakdown = estimate(&items, Counting::Tokenizer(Tokenizer::O200kBase)).scale_to(used);

assert_eq!(breakdown.total(), used);
for category in breakdown.categories {
    println!("{}: {}", category.kind.as_str(), category.tokens);
}
println!("free: {}", free_tokens(128_000, used));
```

Counting a long conversation with a tokenizer is CPU work. In an async program, run it off the async threads.

## The API

| Item | What it is |
|---|---|
| `Kind` | The eight categories, in the answer's order (`Kind::ALL`): `instructions`, `tools`, `user`, `assistant`, `reasoning`, `tool_calls`, `tool_results`, `files`. `as_str` gives the wire name |
| `Item`, `Part` | One item of the conversation: a kind and its parts. A part is text, an image, a file, audio, or a number of tokens already known |
| `Counting` | `Tokenizer(Tokenizer)` with the `tiktoken` feature, or `Characters` |
| `estimate` | Count the items, category by category. Returns an `Estimate` |
| `Estimate::scale_to` | Scale the counts to the exact total. Returns a `Breakdown` |
| `breakdown` | `estimate`, then `scale_to` |
| `scale` | The scaling on its own, for eight counts and a total |
| `Breakdown` | `split` (`Split::Estimated` or `Split::EstimatedByCharacters`) and the eight `Category` values |
| `LastTurn::used_tokens` | The exact total, from the last turn's usage and what the next turn does with its reasoning (`ReasoningReplay`) |
| `free_tokens` | The window minus the used tokens, never below 0 |

## The rules

- **Framing.** Each item costs 3 tokens beyond its parts (`PER_ITEM`, OpenAI's cookbook figure), toward its own kind.
- **Text** counts toward the item's kind, with the tokenizer or in characters.
- **Images, files and audio** count toward `files`, whatever the item's kind. Each part counts a fixed estimate:
  - an image 765 tokens (`IMAGE_TOKENS`, a 1024×1024 image at OpenAI's high detail);
  - a file 1000 tokens (`FILE_TOKENS`) and audio 1000 tokens (`AUDIO_TOKENS`), round numbers, not measurements.
- **Known tokens** (`Part::Tokens`, such as a provider's reasoning count) count as they are.
- **Characters.** When counting in characters, each fixed or known token weighs 4 characters (`CHARS_PER_TOKEN`).
- **Scaling.** Each category gets the whole part of `count × total / sum`. The tokens left, fewer than eight, go one each to
  the largest remainders, the earlier category first on a tie. A category that counted nothing gets nothing. When nothing was
  counted at all, the whole total goes to `user`.
- **The total.** `used_tokens` is the last turn's input plus its output. With `ReasoningReplay::Dropped`, the last turn's
  reasoning tokens come off the output; an unknown reasoning count takes nothing off.

How the gateway maps its stored responses to items is in [the reference](../../docs/context.md#the-split).
