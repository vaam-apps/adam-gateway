# Postman collection for the gateway

A Postman collection that exercises the gateway through its public API host: sign-in discovery, the model lists, the Responses
API (JSON, SSE and the compact stream), the Messages API, a reasoning model, the refusals and billing. Every request has tests.

| File | What it is |
|---|---|
| `adam-gateway.postman_collection.json` | The collection (v2.1). Its authorization is OAuth 2.0 |
| `production.postman_environment.json` | The environment: host, endpoints from discovery, client, scope, audience, two models |

## Import

1. In Postman choose **Import** and drop both files.
2. Select the environment **adam-gateway production** (top right).

The collection also holds the same values as collection variables, so it runs without the environment.

## Sign in

The gateway issues no API keys. A tool gets a bearer token through OAuth 2.0 with the public client `another-postman`: Authorization Code with PKCE, no client secret. The collection is already set up for it.

1. Open the collection, then **Authorization**. The type is OAuth 2.0 and the grant type is **Authorization Code (With PKCE)**.
2. Choose **Get New Access Token**. Postman opens a sign-in page. Sign in with your Another account.
3. Choose **Use Token**. Every request that has no auth of its own inherits it.

What is set, and what the server accepts:

| Setting | Value |
|---|---|
| Issuer | `{{issuer}}`, `https://idp.another.camer.digital`: the identity provider's own host, not the API host |
| Auth URL | `{{authUrl}}`, the `authorization_endpoint` of `/.well-known/openid-configuration` on the issuer, with `?audience=gateway` |
| Access token URL | `{{tokenUrl}}`, the `token_endpoint` of the same document |
| Client ID | `another-postman` (public; leave the client secret empty) |
| Scope | `offline_access` |
| Code challenge method | `S256` (required) |
| Callback URL | `https://oauth.pstmn.io/v1/callback` (Postman in the browser and the desktop app's default) |
| Alternative callback | `https://oauth.pstmn.io/v1/browser-callback` (desktop app, **Authorize using browser**) |

The server allows exactly those two callback URLs for this client. Any other redirect is refused with a 400 before sign-in.
In the desktop app, **Authorize using browser** uses the second one.

### The token lasts 15 minutes

The access token expires after 15 minutes. `offline_access` gives a refresh token, and each refresh issues a new one, so use the latest. In Postman, choose **Refresh Token** under the token, or **Get New Access Token** to sign in again. A request sent after expiry gets 401.

A bearer token is accepted only on `/openai/v1` and `/anthropic/v1`. Every other route needs a device signature that Postman cannot make.

### Without the browser (newman, CI)

Set the environment variable `bearerToken` to a token you already have. A pre-request script adds it to every request that does not declare `No Auth`. The public requests and the no-token refusals never get it.

```sh
npx newman run adam-gateway.postman_collection.json -e production.postman_environment.json \
  --env-var bearerToken="$TOKEN"
```

## What each folder proves

| Folder | Token | Proves |
|---|---|---|
| 1 Public | none | Discovery, read on the issuer's host, names the authorization and token endpoints there and offers PKCE `S256`, `authorization_code`, `refresh_token` and `offline_access`. The JWKS has an Ed25519 key. Both model lists and a model by id answer without a token |
| 2 OpenAI Responses | yes | `POST /openai/v1/responses` as JSON, as SSE (starts with `response.created`, ends with `response.completed`, carries usage) and as the compact CBOR stream (`Accept: application/cbor-seq`, header `Another-Stream: llm/1`; the body is binary and only its size is checked) |
| 3 Anthropic Messages | yes | `POST /anthropic/v1/messages`, whole and streamed, on the same bearer token and no `x-api-key` |
| 4 Reasoning | yes | The same on `qwen3-4b-thinking`, which always thinks. The Messages call asks for thinking explicitly. The tests do not require a reasoning count, because that model's server does not report one |
| 5 Refusals | mixed | No token gives 401 on both endpoints. Forged `x-edge-*` and `x-account-id` headers with no token give 401. A garbage bearer gives 401. A valid token sent to `/core/...` is refused (401 or 403), since that route takes signatures only. An unknown model gives 404 `model_not_found` on both endpoints |
| 6 Billing | yes | One call's `usage` is checked and written to the Console. An account with no balance gets 402 `budget_exhausted`; the request passes on 200 for a funded account |
| 7 Response store | yes | Stores a response (`store: true`), continues it with `previous_response_id` (the answer must name the first turn's "Maya"), retrieves it and its input items, deletes it, and gets 404 `response_not_found` after. The first request saves `storedResponseId` for the others: run the folder in order. A gateway without `responses.store` answers 501 |
| 8 Chat Completions (legacy) | yes | `POST /openai/v1/chat/completions` whole, streamed (chunks end with `data: [DONE]`, and the usage chunk has no choices) and with a tool call. `previous_response_id` and `n: 2` are refused with 400. Every answer, refusals included, carries `Deprecation` and `Link: </openai/v1/responses>; rel="successor-version"` |
| 9 Continue a conversation | yes | On `qwen3-4b-thinking`: a first turn saves `previous_response_id`; a follow-up that sends it answers 42 and its `usage.input_tokens` is above the first turn's; the response and its input items read back; an unknown id gives 404 `response_not_found` on a read and on a follow-up; the first turn is deleted at the end. Run the folder in order. A gateway without `responses.store` answers 501 |

Folders 2, 3, 4, 6, 7, 8 and 9 call a model and are billed to the signed-in account. Folder 5 runs the two 404 requests and the `/core` request with the token.

## Check it

The public requests run with no sign-in. So do the first five requests of folder 5, which send no token:

```sh
npx newman run adam-gateway.postman_collection.json -e production.postman_environment.json --folder "1 Public (no token)"
```

## Notes

- The tests for folders 2 to 4 and 6 were written from the gateway's behaviour and tests in this repository. They have not yet run against a signed-in account.
- Folders 7 and 8 ran with newman 6.2.1 against the 4.3.0 release binary, with a fake provider and a Redis Cluster store: 13 and 26 assertions passed. They have not yet run against a signed-in account.
- The `audience=gateway` query on the Auth URL is there so the token is for the gateway. The authorization endpoint accepts it; whether it is needed at all is *unverified*.
