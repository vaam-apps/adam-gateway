# ADR-AG-NNNN: A model that takes a token budget gets one from `reasoning.effort`

Status: Proposed. The number is the owner's to assign; this repository holds no ADR files (they live in `adr/adam-gateway/`,
kept by the maintainers, see `docs/how-we-work.md`).

## Context

A caller sends `reasoning.effort`, a named level (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Most upstreams
take a level. Some models do not: llama.cpp serving Qwen3.5 reasons, but only `none`/`off` is a real switch there (thinking
off). Any other level is handed to the chat template and bounds nothing; worse, a template that does not know the word makes
the call fail. What bounds thinking is a token budget: llama-server
reads the top-level `thinking_budget_tokens` (and, in newer versions, `reasoning_budget_tokens`).

The app and the adam agents already send `reasoning.effort`. A new wire member in adam would be a second way to say the same
thing, to be kept in step in every client.

## Decision

1. The catalogue entry may carry `reasoning.budgets`, a table from effort to tokens, per model
   and configurable. The recommended entry is `{ low: 512, medium: 2048, high: 8192, max: null }`. Its keys are the efforts
   the catalogue already knows, except `none`. A value is at least 1 and below the model's `maxCompletionTokens`, or `null`:
   a listed level with no limit. The load refuses anything else.
2. The efforts the model lists are derived from the table: `none` when reasoning is optional (`mandatory: false`), then the
   keys, lowest first. A written `supportedEfforts` must say the same or the load fails. `defaultEffort` stays as written and
   must be one of the derived efforts. The numbers are not listed in `GET /openai/v1/models`.
3. On a Responses create, and so on the legacy Chat door, which is translated to one: `none` is passed as `none`; an effort
   with a budget is not passed on: the gateway removes `reasoning.effort` (and the `reasoning` object when it ends empty) and adds
   the top-level `thinking_budget_tokens` with that budget, because the template can refuse the level word; a level with `null`
   loses its `effort` the same way and gets no budget (thinking on, unrestricted); an effort the
   entry does not list is refused as today (`reasoning_effort_not_supported`). A call with no effort gets no budget.
4. The budget is cut to the call's `max_output_tokens` when the caller set a lower one, so the call works.
5. A caller who sends `thinking_budget_tokens` or `reasoning_budget_tokens` to a model with a table is refused
   (`unknown_parameter`, the code the Chat door already uses for an unknown field). One winner, no silent override.
6. The table is accepted only for a model served by providers with `upstreamWire: responses`, the wire that passes the body on.
   Another wire would drop the field, so the load refuses the pairing.
7. A model with no table is untouched, byte for byte: its listing and the body sent upstream do not change.

`thinking_budget_tokens` is used because both old and new llama.cpp read it.

## Consequences

- Clients change nothing. An operator tunes the numbers in the catalogue, per model.
- The recommended numbers are sized for about 30 tokens per second and remain to be measured on the served model.
- A budget is a ceiling, not a promise: the model may think less.
- A model served through a Chat Completions wire cannot use a table until that adapter maps the budget. That is a later decision.
- llama.cpp's own behaviour (the field names, `none` as thinking off) was read from its sources and is not verified against a
  running server by this change.
