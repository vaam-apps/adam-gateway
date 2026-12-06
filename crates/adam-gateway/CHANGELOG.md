# Changelog

## [4.11.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.10.1...adam-gateway-v4.11.0) (2026-12-06)


### Features

* **usage:** tell the caller the id a call is debited under (billing_id) ([#95](https://github.com/vaam-apps/adam-gateway/issues/95)) ([872aba5](https://github.com/vaam-apps/adam-gateway/commit/872aba5dfac06a71b89cfccbd69ea300690ecdb9))

## [4.10.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.10.0...adam-gateway-v4.10.1) (2026-12-05)


### Bug Fixes

* **reconcile:** send the reconciler's own idempotency key, per run, so a stored answer never reads as a missed debit (backport to 4.x) ([#93](https://github.com/vaam-apps/adam-gateway/issues/93)) ([0f12c29](https://github.com/vaam-apps/adam-gateway/commit/0f12c29b59640cf579a9e6c1b9d2c4ca4c54a5c6))

## [4.10.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.9.1...adam-gateway-v4.10.0) (2026-12-05)


### Features

* **reconcile:** backport adam-gateway reconcile, the debit reconciler, to 4.x ([#89](https://github.com/vaam-apps/adam-gateway/issues/89)) ([642127e](https://github.com/vaam-apps/adam-gateway/commit/642127e1275c36d698b4cb8f7b4b53734f9e5781))

## [4.9.1](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.9.0...adam-gateway-v4.9.1) (2026-12-05)


### Bug Fixes

* **gateway:** install the rustls provider at start and answer a provider's refusal with a status, a short reason and a code ([#80](https://github.com/vaam-apps/adam-gateway/issues/80)) ([06db77f](https://github.com/vaam-apps/adam-gateway/commit/06db77f6c5c31ef372fa1b5e177584b32dfd3bc8))

## [4.9.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.8.0...adam-gateway-v4.9.0) (2026-12-05)


### Features

* backport conversation routing, per-provider adapters, cache-write usage and the context breakdown to 4.x ([#73](https://github.com/vaam-apps/adam-gateway/issues/73)) ([c391c9f](https://github.com/vaam-apps/adam-gateway/commit/c391c9fd9b18ec0e4b1fa7c89fc01d42297d23df))
* **debit:** backport the cache-write meter and the Apache-2.0 licence to 4.x ([#77](https://github.com/vaam-apps/adam-gateway/issues/77)) ([803b63c](https://github.com/vaam-apps/adam-gateway/commit/803b63cdfa33a6964932515699e752f94dd49003))

## [4.8.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.7.0...adam-gateway-v4.8.0) (2026-12-05)


### Features

* **budget:** backport the in-flight cap and the debit outbox to 4.x ([#66](https://github.com/vaam-apps/adam-gateway/issues/66)) ([5406463](https://github.com/vaam-apps/adam-gateway/commit/5406463d3adc90c620a32bf92c740cc1a7c05b32))

## [4.7.0](https://github.com/vaam-apps/adam-gateway/compare/adam-gateway-v4.6.0...adam-gateway-v4.7.0) (2026-12-05)


### Features

* **catalogue:** backport one provider serving several upstreams to 4.x ([#63](https://github.com/vaam-apps/adam-gateway/issues/63)) ([7f8a8e1](https://github.com/vaam-apps/adam-gateway/commit/7f8a8e19c4a6b77f2179c6d7bfc4018763a1be2e))
* **provider:** backport Anthropic on Bedrock and on Vertex AI to 4.x ([#58](https://github.com/vaam-apps/adam-gateway/issues/58)) ([2d88b3a](https://github.com/vaam-apps/adam-gateway/commit/2d88b3a85b67fe2912b84376948f23b185ae8472))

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
