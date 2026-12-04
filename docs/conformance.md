# The conformance suite

OpenAI's official SDKs call the gateway in CI (its Responses API and its legacy Chat Completions front door), so a change that breaks what they parse fails the pull request. Run it with
`tools/ci/conformance.sh` (or `just conformance`). It needs `cargo`, Python 3.10 or newer and Node 22 or newer.

The script builds the gateway, starts it with `conformance/gateway.yaml` and the memory store, and starts a fake upstream
(`conformance/fake_upstream.py`). The fake speaks the Responses wire (JSON and SSE) and Chat Completions. The SDKs take the identity from
`x-edge-*` headers set as default headers. At the end the script checks the usage events the gateway wrote: a model call is metered once (the legacy
Chat Completions calls as `chat_completions_legacy`, 8 per SDK), and a read, a cancel, a count and a refusal are not.

| SDK | Version | Where |
|---|---|---|
| Python `openai` | 3.62.2 (with `websockets` 17.4) | `conformance/python/` |
| JavaScript `openai` | 7.68.0 (with `ws` 8.21.0) | `conformance/js/` |

To change a version, edit `conformance/python/requirements.txt` or `conformance/js/package.json`, refresh the lock file, and check that
the version exists in its registry.

## What each SDK calls

Both suites make the same calls, on three upstreams: a Responses upstream that implements the optional endpoints (`resp-*` models),
a Responses upstream that does not (`plain-*`), and a Chat Completions upstream (`chat-*`). Each check makes the SDK parse the answer
into its own types, then asserts key fields.

- `responses.create`, whole and streamed.
- `retrieve`, `delete` and `input_items.list` (with paging), and the `404` another account gets.
- `previous_response_id`, passed or emulated, and an unknown id.
- `input_tokens.count` and `compact`, passed or emulated.
- `background: true`, retrieve, retrieve with `stream` and `starting_after`, and cancel.
- The WebSocket mode with the SDK's own client (`responses.connect` in Python, `ResponsesWS` in JavaScript), including the refusal of
  `background`.

Python also checks the stream helper (`responses.stream`). Nothing the SDKs offer for these endpoints is skipped.

The **legacy** Chat Completions front door ([its page](chat-completions.md)) has a file of its own in each SDK
(`conformance/python/test_chat_completions.py`, `conformance/js/chat_completions.test.mjs`). Each calls `chat.completions.create`:
whole and streamed with the usage chunk on a Responses upstream and a Chat Completions upstream, a tool call whole and streamed and
its round trip, reasoning as `reasoning_content`, and the refusals (`n: 2`, `previous_response_id`, an unknown field, an unknown
model). Each checks the `Deprecation` and `Link` headers on the answers and on the errors.

The SDKs do not call the gateway's other surfaces (the Anthropic front door, the model list), so those are not here.

## Known gaps the suite shows

The SDKs read translated answers with no error, but a translated answer (from a Chat Completions upstream) does not carry every field
OpenAI's own answer has: `tools`, `tool_choice`, `parallel_tool_calls` and `usage.output_tokens_details`. The suite asserts the fields
that are there.
