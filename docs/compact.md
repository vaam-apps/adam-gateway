# Compact

`POST {openai}/responses/compact` takes the body of OpenAI's `responses.compact` (`model`, `input`, `instructions`, `previous_response_id`) and answers OpenAI's `CompactedResponse` (`id`, `object: "response.compaction"`, `created_at`, `output`, `usage`). It goes through the same steps as a create: identity (401), model, the model's rate limit, the budget. It writes one usage event, with `operation` `compact`.

Two ways to serve it:

- **Pass through.** A provider with `upstreamWire: responses` and `supports: [compact]` is called at `{baseUrl}/responses/compact`. Its answer comes back as it is, and its usage is metered.
- **Emulate.** Every other provider gets one non-streamed call to the same model. The call asks for a summary of the input, under a fixed instruction (`SUMMARY_INSTRUCTION` in `compaction.rs`). The `output` of the answer is the user messages of the input as they were, then one `compaction` item: `{"type": "compaction", "id": "cmp_…", "encrypted_content": "agc1.…"}`. The `usage` is the summarising call's.

`encrypted_content` is `agc1.` and the base64url of `{"summary": …}`. It is opaque by contract and not secret: it holds only the caller's own conversation.

On a later create (and a later compact), the gateway turns each of its own `compaction` items in `input` into a `developer` message. The message is `Summary of the earlier conversation:` and the summary, and no provider sees the request before this. That includes a Responses provider, because no provider can read the gateway's blob. An `agc1.` blob that does not decode is a 400 `invalid_compaction_item`. A `compaction` item that is not the gateway's (OpenAI's own) goes only to a Responses provider. A Chat Completions, Anthropic (direct, on Bedrock or on Vertex AI) or Gemini provider answers 400 `compaction_item_unsupported`.
