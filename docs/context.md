# Context breakdown

`GET /openai/v1/responses/{id}/context` tells how much of the model's context window a stored conversation uses, and on what
(ADR-AG-0007). `{id}` is the conversation's latest response. The total is exact. The split into categories is an estimate,
scaled so that it sums to the total.

```json
{
  "object": "response.context",
  "response_id": "resp_t3",
  "model": "m-tok",
  "context_window": 262144,
  "max_output_tokens": 16384,
  "used_tokens": 1000,
  "cached_tokens": 512,
  "free_tokens": 261144,
  "split": "estimated",
  "categories": [
    {"kind": "instructions", "tokens": 16},
    {"kind": "tools", "tokens": 41},
    {"kind": "user", "tokens": 21},
    {"kind": "assistant", "tokens": 23},
    {"kind": "reasoning", "tokens": 0},
    {"kind": "tool_calls", "tokens": 11},
    {"kind": "tool_results", "tokens": 16},
    {"kind": "files", "tokens": 872}
  ],
  "turns": 3
}
```

## The call

- **Who.** The call needs the identity a create needs (`401` without one). It finds only the caller's own responses: another
  account's id is `404` `response_not_found`, as for any stored response.
- **Store.** Without `responses.store` the call answers `501` `response_store_disabled`, as the other stored-response reads do.
  A store that does not answer is `503` `response_store_unavailable`.
- **Cost.** The call is not metered. The rate limits and the balance check do not apply. The gateway calls no provider.
- **Chain.** The gateway reads the response, then each response it continued, back to the first. A chain with a missing link
  (expired or deleted), or longer than 4096 responses, is `404` `response_not_found`, as a continuation from it would be.
- **No total.** A response with no usage, such as a background response still running or one that failed before the provider
  counted it, is `400` `context_unavailable`.
- **No model.** A response whose model is no longer in the catalogue is `404` `model_not_found`.

## The fields

| Field | What it holds |
|---|---|
| `response_id` | The id you asked for |
| `model` | The catalogue id of the model that answered the latest response |
| `context_window` | The model's `contextLength` in the catalogue |
| `max_output_tokens` | The model's `maxCompletionTokens` in the catalogue |
| `used_tokens` | The tokens the conversation holds now, exact (next section) |
| `cached_tokens` | `usage.input_tokens_details.cached_tokens` of the latest response; `null` when the usage does not name it |
| `free_tokens` | `context_window` minus `used_tokens`, never below 0 |
| `split` | `estimated`, or `estimated_by_characters` when the model has no `countTokenizer` |
| `categories` | The eight categories below, in this order, zeros included. They sum to `used_tokens` |
| `turns` | How many responses the chain holds |

## The total

`used_tokens` is the latest turn's usage as the provider reported it: `input_tokens` plus `output_tokens`, as the next turn sends
them. The reasoning rule decides one detail:

- **The provider keeps the chain.** The latest response came from a Responses provider and was not a background one. The next
  turn passes `previous_response_id` to that provider, which holds the reasoning. The total keeps the reasoning tokens.
- **The gateway rebuilds the chain.** Any other provider, or a background response. The gateway sends the stored history and
  drops its reasoning items, so the total takes off `output_tokens_details.reasoning_tokens`. When the usage names no
  reasoning count, nothing is taken off.

The rule assumes that the next turn goes to the same provider. A model that several providers serve can send the next turn to
another one, and the gateway then rebuilds the chain.

## The split

The rules live in the `adam-context` crate ([its README](../crates/adam-context/README.md)), which a desktop app can use for the
same numbers. The gateway maps the stored chain to that crate's items:

| Category | What counts toward it |
|---|---|
| `instructions` | The latest response's `instructions` (earlier ones are not carried over), and `system` or `developer` messages |
| `tools` | Each tool of the latest response's `tools`, as its compact JSON |
| `user` | The text of `user` messages |
| `assistant` | The text of `assistant` messages, and the summary in a compaction item |
| `reasoning` | When the provider keeps the chain: each turn's `reasoning_tokens`, or the text of its reasoning items when the usage names no count |
| `tool_calls` | A function or custom tool call's name and arguments; a hosted tool call (`…_call`) as its JSON |
| `tool_results` | The output of a call (`…_output`) |
| `files` | Every image, file and audio part, whoever sent it |

Each item also costs 3 tokens of framing, toward its own category. An `item_reference` counts nothing.

1. **Count.** Text is counted with the model's `countTokenizer` (`o200k_base` or `cl100k_base`). A model with none is counted
   in characters, and `split` says `estimated_by_characters`.
2. **Fixed estimates.** An image, a file or an audio part cannot be counted as text. Each counts a fixed number of tokens: an
   image 765 (a 1024×1024 image at OpenAI's high detail), a file 1000 and an audio part 1000. In characters, each token
   weighs 4 characters.
3. **Scale.** Each category gets its share of `used_tokens`, rounded down. The tokens left go one each to the categories with
   the largest remainders, the earlier category first on a tie. The categories then sum to `used_tokens` exactly, and a
   category that counted nothing stays at 0.

The split is close for a text conversation. Images and files move it most: their real cost depends on their size, which the
stored conversation does not show.
