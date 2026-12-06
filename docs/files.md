# A person's files

A client uploads each file once, under the person's account. A model call names it by id, and the gateway reads it from the
store and puts the bytes only into its call to the provider (ADR-AG-0009, amended). Requests stay small, and the response store
keeps ids, not bytes.

It is **off unless configured**. A provider with no `files` setting is not touched: its calls go as they did before.

## What a call names

| Part | Form |
|---|---|
| A file | `{"type": "input_file", "file_id": "file-<thread uuid>-<sha256>", "filename": "a.txt"}` |
| An image | `{"type": "input_image", "file_id": "file-<thread uuid>-<sha256>", "detail": "low"}` |
| A small file, inline | `{"type": "input_file", "file_data": "data:application/pdf;base64,..."}` |

The id is matched whole, in lower case: `file-` and a UUID, a hyphen, 64 hex digits of the content's SHA-256. It names no account.
A part may not carry both an id and its bytes, and a `file_url` is refused: the gateway fetches no link.

## Where a file comes from

`files.store.s3` names the bucket (`endpoint`, `region`, `bucket`, `prefix`, `pathStyle`, the credential as `{env}` or `{file}`,
`timeoutSecs`). The gateway builds the object's key from the **caller's** account, never from the request:

```
<prefix><hex(sha256(account id))>/<thread uuid>/<sha256>        prefix defaults to `files/`
```

- An id of another account, an id that does not exist and an id that is not an id are all `404 input_file_not_found`.
- The read is raw (no gzip is undone) and at most 10 MiB; a larger object is refused from its `Content-Length`.
- The bytes must hash to the id's SHA-256, else the call is refused (`input_file_unreadable`).
- The gateway's S3 client only reads. Which key it holds is the deployment's choice.

Each replica caches the bytes by account and id for 10 minutes, 128 MiB in all, so each turn of a conversation does not read
the store again. A deleted thread's files stop answering within that time.

## What the provider gets

| `providers[].files` | An `input_file` | An `input_image` by id |
|---|---|---|
| absent | untouched | untouched |
| `native` | its bytes as a base64 `data:` URL. Only with `upstreamWire: responses` | a base64 `data:` URL |
| `extract` | its text as an `input_text`, fenced by the first 16 hex digits of its hash and marked as data, not the person's words | a base64 `data:` URL |
| `refuse` | `400 input_file_unsupported` | a base64 `data:` URL |

`extract` works on every wire. A PDF is read in a child process (ADR-AG-0009, decision 4); a PDF with no text becomes one line
that says so; text over 256 KiB is refused, never cut. The response store keeps the ids. `GET /models` lists `file` for a model
whose every route has `native` or `extract`. An input token count counts the text it would send.

### Images

The type of an image is read from its bytes: PNG, JPEG, GIF or WebP. An image in a format the provider does not take is converted
to PNG before the call leaves (the owner's row 670), whether it came by id or as a base64 `data:` URL. A GIF becomes its first
frame. The default per wire, each *verified* 2026-12-06:

| Wire | Takes | Source |
|---|---|---|
| `deepinfra` | PNG, JPEG, WebP | <https://docs.deepinfra.com/chat/vision.md> |
| `gemini_generate_content` | PNG, JPEG, WebP (and HEIC, HEIF, which pass untouched) | <https://ai.google.dev/gemini-api/docs/image-understanding> |
| `anthropic_messages` | PNG, JPEG, GIF, WebP | <https://platform.claude.com/docs/en/build-with-claude/vision> |
| `mistral` | PNG, JPEG, WebP, and a GIF of one frame (an animation is the provider's to refuse) | <https://docs.mistral.ai/capabilities/vision> |
| Any other wire | Everything: *unverified*, nothing is converted. `providers[].imageFormats` sets it | |

Conversion uses the `image` crate, 0.25.10 (*verified* 2026-12-06 on crates.io, the latest stable), pure Rust with the PNG, GIF,
JPEG and WebP codecs only. It is bounded: at most 10 MiB in, at most 16 million pixels (read from the header, before a pixel is
decoded), a 96 MiB allocation limit, 10 seconds of wall clock on a blocking thread, and two conversions at once per replica.

## What a call carries

A conversation names its files on every turn. A call carries the **newest turn's files first** (the last `user` message and what
follows it), then earlier ones, newest first, up to **10 files and 100 MiB**. A file left out is named in a marked line, so the
model knows it exists:

```
[file <first 16 hex digits of its hash> "<name>" <type>: sent earlier, not resent]
```

Only a part that names a `file_id` counts: an inline file is already in the body, which the 32 MiB body limit bounds. A replica
also counts the bytes of resolved files in flight against a budget of 256 MiB. A call that cannot get its share in 5 seconds is
refused with `503 file_budget_busy` and `Retry-After: 1`.

## Refusal codes

| Code | Status | When |
|---|---|---|
| `input_file_unsupported` | 400 | `files: refuse`; a `file_url`; an id with bytes; a file id when no store is configured |
| `input_file_not_found` | 404 | no such file for this account, or an id that is not one |
| `input_file_store_unavailable` | 503 | the store did not answer or refused the gateway's key |
| `input_file_too_large` | 400 | a file or image over 10 MiB, or an image over 16 million pixels |
| `input_file_type_not_allowed` | 400 | not on the allow-list (PDF, plain text, Markdown, CSV, JSON), an image in `input_file`, or a non-image in `input_image` |
| `input_file_unreadable` | 400 | bad base64, a hash that is not the id's, a PDF that cannot be read, an image that cannot be decoded in time |
| `input_file_text_too_long` | 400 | the text passed 256 KiB |
| `document_text_busy` | 503 | too many PDFs are being read |
| `file_budget_busy` | 503 | too many resolved bytes are in flight on this replica |

A refusal names the limit it passed. It never carries a name, bytes or text, and the logs carry only the kind, the size and the
outcome.
