# Changelog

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
