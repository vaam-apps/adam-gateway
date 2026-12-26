# Changelog

## [6.16.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.15.1...adam-gateway-v6.16.0) (2026-12-26)


### Features

* **own-keys:** bound the memory that own-model calls hold on a replica ([#156](https://github.com/vaam-apps/adam-gateway/issues/156)) ([f4bea28](https://github.com/vaam-apps/adam-gateway/commit/f4bea283734d17601d6e5dc43bcb630079e5f6e8))
* the owner of a shared project pays for its calls ([#164](https://github.com/vaam-apps/adam-gateway/issues/164)) ([90c89ab](https://github.com/vaam-apps/adam-gateway/commit/90c89ab25235833388f1f9404e997397ca052bc3))


### Documentation

* ADR-AG-0013, shared projects, is accepted ([#165](https://github.com/vaam-apps/adam-gateway/issues/165)) ([3b0fc3e](https://github.com/vaam-apps/adam-gateway/commit/3b0fc3e7952f903e0e312609d01fb530c5e83c22))

## [6.15.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.15.0...adam-gateway-v6.15.1) (2026-12-22)


### Bug Fixes

* **gateway:** a chunk of internal events never reaches a front door or the wire ([#154](https://github.com/vaam-apps/adam-gateway/issues/154)) ([29b3fe1](https://github.com/vaam-apps/adam-gateway/commit/29b3fe17d6b8db5141791fbd61290317350f0644))

## [6.15.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.14.0...adam-gateway-v6.15.0) (2026-12-22)


### Features

* **own-keys:** the call path of a person's own model (C2, follows [#148](https://github.com/vaam-apps/adam-gateway/issues/148)) ([#149](https://github.com/vaam-apps/adam-gateway/issues/149)) ([f4354a9](https://github.com/vaam-apps/adam-gateway/commit/f4354a94dfd87220108753bc76b7ef567a4fcf08))


### Bug Fixes

* **own-keys:** a forget keeps the day counter, an unstreamed call streams upstream, more content counts ([#153](https://github.com/vaam-apps/adam-gateway/issues/153)) ([8d0c84a](https://github.com/vaam-apps/adam-gateway/commit/8d0c84affbe7996f75727a32fbab37976caa3345))

## [6.14.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.13.2...adam-gateway-v6.14.0) (2026-12-22)


### Features

* **own-keys:** the gateway knows a person's own model keys, switched off by default ([#148](https://github.com/vaam-apps/adam-gateway/issues/148)) ([a2462c4](https://github.com/vaam-apps/adam-gateway/commit/a2462c44f977ff58041165a41bddd1a099983463))


### Bug Fixes

* **gateway:** decide on the parsed request, not on a peek at the body ([#151](https://github.com/vaam-apps/adam-gateway/issues/151)) ([f2eaa99](https://github.com/vaam-apps/adam-gateway/commit/f2eaa9916e897b23a18a6dda35d40d06a09f0a30))

## [6.13.2](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.13.1...adam-gateway-v6.13.2) (2026-12-18)


### Build System

* **deps:** Bump rustls from 0.23.46 to 0.23.48 ([#135](https://github.com/vaam-apps/adam-gateway/issues/135)) ([e4bb62b](https://github.com/vaam-apps/adam-gateway/commit/e4bb62b3926cf1a5be467ad78100dfeacbc82616))

## [6.13.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.13.0...adam-gateway-v6.13.1) (2026-12-15)


### Bug Fixes

* **gateway:** the phone-direct kind signs a prompt and reads as a person's stamp ([#143](https://github.com/vaam-apps/adam-gateway/issues/143)) ([ad79db0](https://github.com/vaam-apps/adam-gateway/commit/ad79db08fe305c81126823b03d9d0443d901dc8b))

## [6.13.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.12.0...adam-gateway-v6.13.0) (2026-12-14)


### Features

* **gateway:** cap a provider's calls in flight and answer 429 model_busy past it ([#140](https://github.com/vaam-apps/adam-gateway/issues/140)) ([88acda7](https://github.com/vaam-apps/adam-gateway/commit/88acda7c862947f7c474bc2362312b077c65ade4))

## [6.12.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.11.0...adam-gateway-v6.12.0) (2026-12-11)


### Features

* **responses:** map reasoning.effort to a thinking budget for a model with a table ([#138](https://github.com/vaam-apps/adam-gateway/issues/138)) ([202dd1e](https://github.com/vaam-apps/adam-gateway/commit/202dd1e125a2fba7f7b139254716f653b531b87d))

## [6.11.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.10.0...adam-gateway-v6.11.0) (2026-12-09)


### Features

* **responses:** let a Responses provider say it keeps no response ([#128](https://github.com/vaam-apps/adam-gateway/issues/128)) ([a3ac6fc](https://github.com/vaam-apps/adam-gateway/commit/a3ac6fc77f38671f37cf897170b7925e61047c9a))


### Bug Fixes

* **document:** hold the PDF time limit when the task is polled late ([#125](https://github.com/vaam-apps/adam-gateway/issues/125)) ([063a7ed](https://github.com/vaam-apps/adam-gateway/commit/063a7ed3f3108a61ac16d506c830f1d802c7bc94))

## [6.10.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.9.0...adam-gateway-v6.10.0) (2026-12-07)


### Features

* **billing:** a call's billing id is a UUID v7 in Crockford base32 (26 characters, time-ordered) ([#121](https://github.com/vaam-apps/adam-gateway/issues/121)) ([2077dee](https://github.com/vaam-apps/adam-gateway/commit/2077dee4b3eb913426651a424f5b7869f46d503b))

## [6.9.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.8.1...adam-gateway-v6.9.0) (2026-12-07)


### Features

* **chat:** carry the upstream's reasoning as reasoning_content and report reasoning_tokens ([#120](https://github.com/vaam-apps/adam-gateway/issues/120)) ([5040267](https://github.com/vaam-apps/adam-gateway/commit/5040267e69c107123aaec4e2bdadde64c95eb4f7))


### Code Refactoring

* **catalog:** the gateway reads its models through the Catalogue port, the config file its first adapter ([#118](https://github.com/vaam-apps/adam-gateway/issues/118)) ([d2408a3](https://github.com/vaam-apps/adam-gateway/commit/d2408a34e206db69307800b60d7e55b4861a5486))

## [6.8.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.8.0...adam-gateway-v6.8.1) (2026-12-07)


### Bug Fixes

* **speech:** ask whisper.cpp for language=auto, since detect_language stops before transcribing ([#116](https://github.com/vaam-apps/adam-gateway/issues/116)) ([d723452](https://github.com/vaam-apps/adam-gateway/commit/d72345234c71a0c68581c751080d25adee849692))


### Documentation

* **speech:** DeepInfra's OpenAI-compatible speech call answers raw audio ([#114](https://github.com/vaam-apps/adam-gateway/issues/114)) ([9626d21](https://github.com/vaam-apps/adam-gateway/commit/9626d2174529fb5fa56fc0e81c6efdbd49b742b4))

## [6.8.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.7.0...adam-gateway-v6.8.0) (2026-12-06)


### Features

* **speech:** text to speech through an OpenAI-compatible door, billed per character ([#112](https://github.com/vaam-apps/adam-gateway/issues/112)) ([0ed3762](https://github.com/vaam-apps/adam-gateway/commit/0ed3762fbd45e826c3125c174ee4bf09c913ab4d))

## [6.7.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.6.0...adam-gateway-v6.7.0) (2026-12-06)


### Features

* **gateway:** a live dictation session on GET /speech/v1/stream, billed per audio second ([#111](https://github.com/vaam-apps/adam-gateway/issues/111)) ([832fce8](https://github.com/vaam-apps/adam-gateway/commit/832fce8d8891530be3b9d7dadc12d2f8b50abe39))
* **gateway:** transcribe audio through a provider adapter at POST /audio/transcriptions, billed per audio second ([#109](https://github.com/vaam-apps/adam-gateway/issues/109)) ([d182a47](https://github.com/vaam-apps/adam-gateway/commit/d182a471d07ceb5edb00fb543a54bdcd178bade3))

## [6.6.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.5.0...adam-gateway-v6.6.0) (2026-12-06)


### Features

* **gateway:** resolve a person's files toward the provider, and convert images it does not take (G4) ([#107](https://github.com/vaam-apps/adam-gateway/issues/107)) ([1eb8449](https://github.com/vaam-apps/adam-gateway/commit/1eb844999da0ba9cacec9e8a9b35e09aefe66b20))

## [6.5.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.4.0...adam-gateway-v6.5.0) (2026-12-06)


### Features

* **gateway:** S3FileSource, a person's file read by id from S3 (G3) ([#106](https://github.com/vaam-apps/adam-gateway/issues/106)) ([6217661](https://github.com/vaam-apps/adam-gateway/commit/621766147d0f4d4b1f7a07b60e408e093086eb60))
* **gateway:** the DocumentText and FileSource ports and the input_file check ([#103](https://github.com/vaam-apps/adam-gateway/issues/103)) ([bcbce4f](https://github.com/vaam-apps/adam-gateway/commit/bcbce4f1b04f0b5e1290003dcc630dc4a1c0db16))
* **gateway:** the PDF adapter of DocumentText, in a child process (G2) ([#104](https://github.com/vaam-apps/adam-gateway/issues/104)) ([7eca0d1](https://github.com/vaam-apps/adam-gateway/commit/7eca0d193232d00b58d32bfe76489e48cd0ea5ea))

## [6.4.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.3.1...adam-gateway-v6.4.0) (2026-12-06)


### Features

* **gateway:** log a provider's error identifiers, and its reason and body at DEBUG and TRACE ([#101](https://github.com/vaam-apps/adam-gateway/issues/101)) ([b37b0cf](https://github.com/vaam-apps/adam-gateway/commit/b37b0cfd243745c78ee06c331b10e38eb31334f2))

## [6.3.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.3.0...adam-gateway-v6.3.1) (2026-12-06)


### Bug Fixes

* **deepinfra:** send the history's reasoning back as reasoning_content, and log the provider's refusal message ([#99](https://github.com/vaam-apps/adam-gateway/issues/99)) ([182933e](https://github.com/vaam-apps/adam-gateway/commit/182933e15e2ff4cacea04d4f47f24fe3dcd47df7))

## [6.3.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.2.1...adam-gateway-v6.3.0) (2026-12-06)


### Features

* **usage:** tell the caller the id a call is debited under (billing_id) ([#96](https://github.com/vaam-apps/adam-gateway/issues/96)) ([2e7faea](https://github.com/vaam-apps/adam-gateway/commit/2e7faea30f01e30236113664a12223b609e9d808))

## [6.2.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.2.0...adam-gateway-v6.2.1) (2026-12-05)


### Bug Fixes

* **reconcile:** send the reconciler's own idempotency key, per run, so a stored answer never reads as a missed debit ([#91](https://github.com/vaam-apps/adam-gateway/issues/91)) ([813200f](https://github.com/vaam-apps/adam-gateway/commit/813200fbf0dbbe5f9fd14689835a6e67de85f2ad))

## [6.2.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.1.0...adam-gateway-v6.2.0) (2026-12-05)


### Features

* **reconcile:** add adam-gateway reconcile, a daily job that finds the debits the live path lost ([#88](https://github.com/vaam-apps/adam-gateway/issues/88)) ([8955e95](https://github.com/vaam-apps/adam-gateway/commit/8955e95ae9fe592dcd6b7ebe58950cac5e21346f))


### Code Refactoring

* **adam-request-verify:** take the verifier from adam-stream, keep the Redis adapter here ([#86](https://github.com/vaam-apps/adam-gateway/issues/86)) ([d050064](https://github.com/vaam-apps/adam-gateway/commit/d0500645c9566d953f881ebb5d96d800896e773e))

## [6.1.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.0.1...adam-gateway-v6.1.0) (2026-12-05)


### Features

* **gateway:** accept the orchestrator's workload leaf on the signed-agent path ([#84](https://github.com/vaam-apps/adam-gateway/issues/84)) ([327108b](https://github.com/vaam-apps/adam-gateway/commit/327108b51c99671c93efce6ab4e2204bfb1829fc))

## [6.0.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v6.0.0...adam-gateway-v6.0.1) (2026-12-05)


### Bug Fixes

* **gateway:** install the rustls provider at start and answer a provider's refusal with a status, a short reason and a code ([#81](https://github.com/vaam-apps/adam-gateway/issues/81)) ([a86ee80](https://github.com/vaam-apps/adam-gateway/commit/a86ee8019748fad4dcac2fc43bacdf8967b7cef5))

## [6.0.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v5.3.0...adam-gateway-v6.0.0) (2026-12-05)


### ⚠ BREAKING CHANGES

* a caller on the signed path that parses the JSON error body of a refusal now gets CBOR.

### Features

* a refusal on the signed-agent path is never JSON ([#78](https://github.com/vaam-apps/adam-gateway/issues/78)) ([503365f](https://github.com/vaam-apps/adam-gateway/commit/503365f5691abc97ef05de7f378927f4a1ad4461))

## [5.3.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v5.2.0...adam-gateway-v5.3.0) (2026-12-05)


### Features

* **debit:** a cache-write meter behind budget.treasury.debit.cacheWriteMeter ([#72](https://github.com/vaam-apps/adam-gateway/issues/72)) ([66169e7](https://github.com/vaam-apps/adam-gateway/commit/66169e7489329109de3912add3111b33e1c0a4cd))


### Bug Fixes

* **license:** license the repository under Apache-2.0 ([#76](https://github.com/vaam-apps/adam-gateway/issues/76)) ([e02723a](https://github.com/vaam-apps/adam-gateway/commit/e02723aaff6e59d95ff61bd27f3ba3e30215b967))

## [5.2.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v5.1.0...adam-gateway-v5.2.0) (2026-12-05)


### Features

* **budget:** a limits section with only redis counts the in-flight cap alone ([#64](https://github.com/vaam-apps/adam-gateway/issues/64)) ([8ff6d1d](https://github.com/vaam-apps/adam-gateway/commit/8ff6d1d86c7aa200ad3ea1fe35a55099b213227b))
* **budget:** cap a person's metered calls in flight ([#60](https://github.com/vaam-apps/adam-gateway/issues/60)) ([57caea0](https://github.com/vaam-apps/adam-gateway/commit/57caea078fdd1bfb35ca1fb02137aff19d261919))
* **catalogue:** a conversation stays on one upstream ([#67](https://github.com/vaam-apps/adam-gateway/issues/67)) ([b2b7e84](https://github.com/vaam-apps/adam-gateway/commit/b2b7e848fdd1f8314cfa683ee239bb29b2c91638))
* **catalogue:** one provider can serve several of a shared model's upstreams ([#59](https://github.com/vaam-apps/adam-gateway/issues/59)) ([34f73fe](https://github.com/vaam-apps/adam-gateway/commit/34f73fe1fdfc436e06683c52a7cc0ac056186fe5))
* **debit:** resend dropped, refused and stopped debits from an outbox in the store's Redis ([#65](https://github.com/vaam-apps/adam-gateway/issues/65)) ([368446a](https://github.com/vaam-apps/adam-gateway/commit/368446a49ceb6b297d0a504b504140c4b36dca12))
* **provider:** one adapter per named Chat Completions provider ([#70](https://github.com/vaam-apps/adam-gateway/issues/70)) ([514e9f9](https://github.com/vaam-apps/adam-gateway/commit/514e9f9664c9260bbc454e22157178284e001b71))
* **responses:** answer a conversation's context breakdown ([#69](https://github.com/vaam-apps/adam-gateway/issues/69)) ([516660d](https://github.com/vaam-apps/adam-gateway/commit/516660d7dfa8ae058168f1bcf80a890a4385c57a))


### Bug Fixes

* **usage:** carry the cache-write tokens translated wires report ([#71](https://github.com/vaam-apps/adam-gateway/issues/71)) ([2cb46b9](https://github.com/vaam-apps/adam-gateway/commit/2cb46b953e352885b498e68654524936fbfc0221))

## [5.1.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v5.0.0...adam-gateway-v5.1.0) (2026-12-05)


### Features

* **provider:** Anthropic on Amazon Bedrock as an upstream wire ([#54](https://github.com/vaam-apps/adam-gateway/issues/54)) ([d18c419](https://github.com/vaam-apps/adam-gateway/commit/d18c4198bf59ed94a382dba3d38f0e003772ed1a)), closes [#50](https://github.com/vaam-apps/adam-gateway/issues/50)
* **provider:** Anthropic on Vertex AI as an upstream wire ([#55](https://github.com/vaam-apps/adam-gateway/issues/55)) ([9afc137](https://github.com/vaam-apps/adam-gateway/commit/9afc1373ccfbc85ee7b8d363162c461e59eb8432))

## [5.0.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.6.0...adam-gateway-v5.0.0) (2026-12-05)


### ⚠ BREAKING CHANGES

* a signed call with a body must use the new wire. The old media type `application/vnd.another.cose-stream+cbor-seq` and its parameters are no longer accepted, and a signer must send a single message (at most 4096 bytes) or a stream with the new `Stream-Header`.

### Features

* the new signed wire only, one short media type with a signed configuration item, and a single message for small bodies ([#49](https://github.com/vaam-apps/adam-gateway/issues/49)) ([f867844](https://github.com/vaam-apps/adam-gateway/commit/f867844243439778260750d54495b3fa8d496381))

## [4.6.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.5.2...adam-gateway-v4.6.0) (2026-12-05)


### Features

* **catalogue:** serve one model from several providers by weight ([#51](https://github.com/vaam-apps/adam-gateway/issues/51)) ([1136c46](https://github.com/vaam-apps/adam-gateway/commit/1136c46ef11a18943c294b9f63edcd9081c939fb)), closes [#50](https://github.com/vaam-apps/adam-gateway/issues/50)

## [4.5.2](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.5.1...adam-gateway-v4.5.2) (2026-12-05)


### Bug Fixes

* **responses:** an emulated previous_response_id carries the whole chain ([#47](https://github.com/vaam-apps/adam-gateway/issues/47)) ([bfd033d](https://github.com/vaam-apps/adam-gateway/commit/bfd033d2061acc8d66ef2e4084d9bcc1713c5bba))

## [4.5.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.5.0...adam-gateway-v4.5.1) (2026-12-04)


### Bug Fixes

* **background:** on a stop, drain then fail and meter running background responses ([#46](https://github.com/vaam-apps/adam-gateway/issues/46)) ([7888264](https://github.com/vaam-apps/adam-gateway/commit/78882640fe0225b0bbc221877d7e2b163e5932b0))
* **background:** past the event cap, drop only deltas ([#44](https://github.com/vaam-apps/adam-gateway/issues/44)) ([635f287](https://github.com/vaam-apps/adam-gateway/commit/635f287bf58f29be48266cdd443e686dbf1326cb))
* **responses:** give translated answers a resp_ id and the create's settings ([#43](https://github.com/vaam-apps/adam-gateway/issues/43)) ([3ec0640](https://github.com/vaam-apps/adam-gateway/commit/3ec06408873fde72e2173b067232061a50cb521b))

## [4.5.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.4.0...adam-gateway-v4.5.0) (2026-12-04)


### Features

* **chart:** ship the Grafana dashboard in the chart ([#41](https://github.com/vaam-apps/adam-gateway/issues/41)) ([e9e6bae](https://github.com/vaam-apps/adam-gateway/commit/e9e6bae2ceb81c9a5bc7a3164bcd52dabd49a62c))

## [4.4.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.3.0...adam-gateway-v4.4.0) (2026-12-04)


### Features

* **config:** name the billing section budget.treasury ([#38](https://github.com/vaam-apps/adam-gateway/issues/38)) ([aae1fdf](https://github.com/vaam-apps/adam-gateway/commit/aae1fdf645810357214a3d2c6bb8290d16eefb9a))

## [4.3.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.2.0...adam-gateway-v4.3.0) (2026-12-04)


### Features

* **chat-completions:** a legacy Chat Completions front door ([#14](https://github.com/vaam-apps/adam-gateway/issues/14)) ([4228e5a](https://github.com/vaam-apps/adam-gateway/commit/4228e5ad9d7178025ed30600993912a322638f31))

## [4.2.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.1.0...adam-gateway-v4.2.0) (2026-12-04)


### Features

* **responses:** background responses and cancel, the adapter matrix, and an SDK conformance suite ([#10](https://github.com/vaam-apps/adam-gateway/issues/10)) ([5da7183](https://github.com/vaam-apps/adam-gateway/commit/5da7183da19ba9b57b183f159e4f8db25a18c0c4))
* **responses:** input token count, the response store, and the WebSocket mode ([#9](https://github.com/vaam-apps/adam-gateway/issues/9)) ([6d70537](https://github.com/vaam-apps/adam-gateway/commit/6d7053747a2f6c698ae1bcaece69459ff8dc7d3b))
* **responses:** POST /responses/compact, passed through or emulated ([#2](https://github.com/vaam-apps/adam-gateway/issues/2)) ([efaae9b](https://github.com/vaam-apps/adam-gateway/commit/efaae9bfad1014426847cc434f15b1bb1f956d24))


### Bug Fixes

* **config:** load budget.mode off only with identity.mode open ([#12](https://github.com/vaam-apps/adam-gateway/issues/12)) ([0e08abb](https://github.com/vaam-apps/adam-gateway/commit/0e08abbbf0766fad47a25832e50b4a11d6a49dc5))

## [4.1.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.0.1...adam-gateway-v4.1.0) (2026-12-03)


### Features

* **gateway:** port the model list fields and the openbilling debit ([#5](https://github.com/vaam-apps/adam-gateway/issues/5)) ([881cac5](https://github.com/vaam-apps/adam-gateway/commit/881cac58f57ff450414f51560e630b7edf53658d))
* import the model gateway ([#1](https://github.com/vaam-apps/adam-gateway/issues/1)) ([2568271](https://github.com/vaam-apps/adam-gateway/commit/25682719e7d8a3eee415bf05dc2e9c897b80437b))

## Changelog

* The crate was imported at version 4.0.1.
