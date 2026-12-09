# Stored responses

`responses.store` (off when absent) keeps each response the gateway answered, so a caller can read it again and continue from it
(ADR-AG-0001). Without it, `GET`, `DELETE` and `GET …/input_items` of `{openai}/responses/{id}` answer `501`
`response_store_disabled`, and a create keeps nothing.

- **Where.** `redis: { url: { file }, mode, caFile, keyPrefix, timeoutMs }`, shaped like `limits.redis`, default prefix `gw:responses:`.
  Or `memory: {}` for tests and one local process: nothing survives a restart and replicas do not share it.
- **Whose.** Every key carries the account: `{prefix}{account_id}:{response_id}`, and the input items sit in `{…}#input`. The account is
  the edge's `x-account-id`, or the payer on the signed-agent path. Another account's id is `404` `response_not_found`, never `403`.
- **How long.** `responses.retention` (`30d` by default) is the TTL of every key. It is personal data: use Redis with TLS and ACLs.
- **What is kept.** On `POST /responses`, when `store` is not `false`: the final `Response` object as the caller got it (from a JSON
  answer, or the terminal event of the stream, SSE or compact), the input items (a string `input` is one user message; an item with no
  `id` gets `msg_…`), `instructions`, the model id, the provider id and the provider's model name. The write runs after the answer ends, from its own task. A
  store that fails is a warning and a metric, never a failed call. No provider key and no request header is stored.
- **Ids.** A Responses upstream's answer keeps its own id. A translated answer (Chat Completions, Anthropic, Gemini) gets
  `resp_` and a simple UUID from the gateway, never the provider's id. It also repeats the create's settings (`instructions`,
  `tools`, `tool_choice`, `temperature`, `metadata` and the rest) with OpenAI's defaults for those the create left out, and `null`
  where only the provider knows the value.
- **Reads.** `GET {openai}/responses/{id}` (`include[]` is accepted and ignored; `stream=true` follows a [background response](background.md); on any other it is `400` `stream_not_supported`).
  `DELETE` answers `{"id", "object": "response", "deleted": true}`, then asks a provider that keeps Responses state (not one with
  `keepsResponses: false`) to delete it too
  (best effort, `llm_response_upstream_delete_failures_total`). `GET …/input_items` takes `after`, `limit` (1 to 100, default 20),
  `order` (`asc` or `desc`, default `desc`) and `include[]`. A read is not metered, needs the identity a create needs (`401`), and
  the limits and the balance do not apply to it. A store that does not answer is `503` `response_store_unavailable`.
- **The billing id.** A response of a metered and debited call keeps `usage.billing_id`, the id its debit goes under ([DEBIT.md](../crates/adam-gateway/DEBIT.md)), so a read gives the value the create gave. A call that was not debited has none.
- **Context.** `GET {openai}/responses/{id}/context` reads the chain that ends with `{id}` and answers how much of the model's
  context window it uses, by category. The same rules apply as for the other reads. Details: [context breakdown](context.md).
- **`previous_response_id`.** With a store, an id the account does not have is `404`. On a model that several providers serve, the
  create goes to the upstream that served the stored response, while the model still lists it (ADR-AG-0006). An older record, written
  before the gateway kept the provider model, does not name one: that create is routed by its other keys. A Responses provider that answered the stored
  response gets the id as it is, unless the file says it keeps none (`providers[].keepsResponses: false`, for a server such as
  llama.cpp that speaks the Responses wire but stores nothing and refuses the id). Any other upstream, and such a provider, gets the input items and the output items of the whole chain, oldest first
  (each stored response records the id it continued), then the new input, in `input`, with the id removed. A chain with a missing
  link (expired or deleted), or longer than 4096 responses, is `404` `response_not_found` like an unknown id: the caller sends the
  whole conversation again. The earlier `instructions` are not carried over, and reasoning items are dropped. `conversation` is still refused on a translated upstream. Without a store, nothing changes.
- **Purge an account.** `adam-gateway --config FILE purge-account ACCOUNT_ID` deletes every key under the account's prefix (`SCAN`,
  every primary on a cluster) and prints how many went. It needs a Redis store.
