# The adapter matrix

What the gateway does with each endpoint of the Responses API and with each create field the adapters treat specially, for each
upstream wire. The wire is `providers[].upstreamWire`. The front door is the Responses API. The one exception is the **legacy** Chat
Completions front door, `POST /chat/completions` ([its page](chat-completions.md)): it is translated to a Responses create at the
gateway's edge, so every wire serves it the way it serves a create. Its successor is `POST /responses`.

- **pass**: the upstream does the work. The call goes to it as it is, or translated to its own wire.
- **emulate**: the gateway does the work itself, from its response store or with its own code.
- **refuse**: the gateway answers `400` with the `error.code` shown.

Without `responses.store`, an endpoint that reads the store answers `501` `response_store_disabled`, and `background` answers
`400` `background_requires_store`.

A Responses provider can list `input_tokens` and `compact` in `providers[].supports`. A listed endpoint is passed to the
provider as it is, instead of emulated. The other wires ignore `supports`.

<!-- matrix:begin -->

| Endpoint | Responses | Chat Completions | Anthropic Messages | Gemini | Anthropic on Bedrock | Anthropic on Vertex AI |
|---|---|---|---|---|---|---|
| `POST /responses` | pass: as it is | pass: translated to the upstream's wire | pass: translated to the upstream's wire | pass: translated to the upstream's wire | pass: translated to the upstream's wire | pass: translated to the upstream's wire |
| `GET /responses/{id}` | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store |
| `DELETE /responses/{id}` | emulate: from the store, then a best-effort `DELETE` upstream | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store |
| `GET /responses/{id}/input_items` | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store | emulate: from the response store |
| `GET /responses/{id}/context` | emulate: from the response store and the catalogue; no provider call | emulate: from the response store and the catalogue; no provider call | emulate: from the response store and the catalogue; no provider call | emulate: from the response store and the catalogue; no provider call | emulate: from the response store and the catalogue; no provider call | emulate: from the response store and the catalogue; no provider call |
| `POST /responses/{id}/cancel` | emulate: the gateway runs and stops the task | emulate: the gateway runs and stops the task | emulate: the gateway runs and stops the task | emulate: the gateway runs and stops the task | emulate: the gateway runs and stops the task | emulate: the gateway runs and stops the task |
| `POST /responses/input_tokens` | emulate (pass with `supports: [input_tokens]`): the catalogue's tokenizer; refuse `input_tokens_unsupported` without one | emulate: the catalogue's tokenizer; refuse `input_tokens_unsupported` without one | pass: `count_tokens` | pass: `countTokens` | emulate: the catalogue's tokenizer; refuse `input_tokens_unsupported` without one | emulate: the catalogue's tokenizer; refuse `input_tokens_unsupported` without one |
| `POST /responses/compact` | emulate (pass with `supports: [compact]`): a summarising call to the same model | emulate: a summarising call to the same model | emulate: a summarising call to the same model | emulate: a summarising call to the same model | emulate: a summarising call to the same model | emulate: a summarising call to the same model |
| `GET /responses` (WebSocket) | emulate: the gateway serves the socket and runs each frame as a create | emulate: the gateway serves the socket and runs each frame as a create | emulate: the gateway serves the socket and runs each frame as a create | emulate: the gateway serves the socket and runs each frame as a create | emulate: the gateway serves the socket and runs each frame as a create | emulate: the gateway serves the socket and runs each frame as a create |
| `POST /chat/completions` (legacy) | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry | pass: legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry |

| Create field | Responses | Chat Completions | Anthropic Messages | Gemini | Anthropic on Bedrock | Anthropic on Vertex AI |
|---|---|---|---|---|---|---|
| `previous_response_id` | pass: when the same provider kept the response; otherwise emulated from the store | emulate: the stored history goes in `input`; refuse `unsupported_for_model` without a store | emulate: the stored history goes in `input`; refuse `unsupported_for_model` without a store | emulate: the stored history goes in `input`; refuse `unsupported_for_model` without a store | emulate: the stored history goes in `input`; refuse `unsupported_for_model` without a store | emulate: the stored history goes in `input`; refuse `unsupported_for_model` without a store |
| `conversation` | pass: as it is | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` |
| `background` | emulate: the gateway runs the call; refuse `background_requires_store` without a store | emulate: the gateway runs the call; refuse `background_requires_store` without a store | emulate: the gateway runs the call; refuse `background_requires_store` without a store | emulate: the gateway runs the call; refuse `background_requires_store` without a store | emulate: the gateway runs the call; refuse `background_requires_store` without a store | emulate: the gateway runs the call; refuse `background_requires_store` without a store |
| `store` | pass: as it is; the gateway keeps its own copy too | emulate: the gateway keeps the response; the upstream is not told | emulate: the gateway keeps the response; the upstream is not told | emulate: the gateway keeps the response; the upstream is not told | emulate: the gateway keeps the response; the upstream is not told | emulate: the gateway keeps the response; the upstream is not told |
| `tools` (function) | pass: as it is | pass: translated | pass: translated | pass: translated | pass: translated | pass: translated |
| `tools` (hosted) | pass: as it is | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` |
| `text.format` (JSON) | pass: as it is | pass: translated to `response_format` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` | refuse `unsupported_for_model` |
| `reasoning.effort` | pass: refuse `reasoning_effort_not_supported` when the model lists other efforts | pass: translated; refuse `reasoning_effort_not_supported` when the model lists other efforts | pass: translated; refuse `reasoning_effort_not_supported` when the model lists other efforts | pass: translated; refuse `reasoning_effort_not_supported` when the model lists other efforts | pass: translated; refuse `reasoning_effort_not_supported` when the model lists other efforts | pass: translated; refuse `reasoning_effort_not_supported` when the model lists other efforts |
| `compaction` item in `input` | pass: as it is | refuse `compaction_item_unsupported`: the gateway's own items are emulated | refuse `compaction_item_unsupported`: the gateway's own items are emulated | refuse `compaction_item_unsupported`: the gateway's own items are emulated | refuse `compaction_item_unsupported`: the gateway's own items are emulated | refuse `compaction_item_unsupported`: the gateway's own items are emulated |
<!-- matrix:end -->

## Keep this page true

The tables are generated from `crates/adam-gateway/src/matrix.rs`. Edit that file, not the tables. A test
(`cargo test -p adam-gateway --test adapter_matrix`) fails when the page and the code differ. To write the tables again:

```sh
UPDATE_ADAPTER_MATRIX=1 cargo test -p adam-gateway --test adapter_matrix
```
