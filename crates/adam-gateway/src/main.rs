//! adam-gateway: the model gateway (ADR-0058). One listener: `/v1/*` for callers and the
//! probes `/healthz` and `/readyz`. It reads one YAML file (`--config`, `--check`) and no environment
//! variable but the platform's `HOST` and `PORT`.

use std::collections::HashMap;
use std::sync::Arc;

use adam_gateway::api::{Gateway, MAX_BODY, router_under};
use adam_gateway::budget::{BudgetGate, BudgetMode, BudgetSource, Unwired};
use adam_gateway::budget_treasury::TreasuryBudget;
use adam_gateway::catalogue::ConfigCatalogue;
use adam_gateway::chat::ChatAdapter;
use adam_gateway::config::{
    Config, FileConfig, IdentityMode, LimitsSettings, ProviderSettings, ReconcileRun,
    ResponseStoreSettings, ResponsesSettings, SignedAgentsSettings, TreasurySettings,
    UsageDestination,
};
use adam_gateway::debit::{DebitQueue, DebitingSink};
use adam_gateway::debit_outbox::{Outbox, OutboxStore, RedisOutbox, Resender};
use adam_gateway::identity::{CallerIdentity, OpenForDevelopment};
use adam_gateway::in_flight::{InFlight, ProviderCap, RedisInFlight};
use adam_gateway::limits::ModelLimits;
use adam_gateway::project::budget::{ProjectBudget, ProjectLedger};
use adam_gateway::provider::{ModelProvider, OpenAiCompatible, TransportMode, UpstreamWire};
use adam_gateway::provider_anthropic::AnthropicMessages;
use adam_gateway::provider_bedrock::AnthropicBedrock;
use adam_gateway::provider_chat::{ChatCompletions, ChatUpstream};
use adam_gateway::provider_deepinfra::DeepInfra;
use adam_gateway::provider_fireworks::Fireworks;
use adam_gateway::provider_gemini::GeminiGenerateContent;
use adam_gateway::provider_mistral::Mistral;
use adam_gateway::provider_openai_audio::OpenAiAudio;
use adam_gateway::provider_openai_speech::OpenAiSpeech;
use adam_gateway::provider_openrouter::OpenRouter;
use adam_gateway::provider_together::Together;
use adam_gateway::provider_vertex::AnthropicVertex;
use adam_gateway::provider_whispercpp::WhisperCpp;
use adam_gateway::provider_ws::OpenAiWebSocket;
use adam_gateway::redis_store::RedisStore;
use adam_gateway::signed_agents::SignedAgents;
use adam_gateway::store::{MemoryResponseStore, RedisResponseStore, ResponseStore};
use adam_gateway::synthesize::Synthesizer;
use adam_gateway::telemetry::Telemetry;
use adam_gateway::transcribe::{Transcriber, Upstream};
use adam_gateway::usage::{JsonLinesSink, OtelLogSink, UsageSink};
use adam_request_verify::ports::SystemClock;
use adam_request_verify::verify::{Limits, Verifier};
use adam_service::config::startup::{Invocation, settings_or_exit};
use anyhow::{Context, Result, anyhow};

const SERVICE: &str = "another-llm-gateway";

/// A named Chat Completions provider, through its own adapter (ADR-AG-0005); `None` for any other wire.
fn named_chat(
    provider: &ProviderSettings,
    key: Option<String>,
) -> Option<Result<Arc<dyn ModelProvider>, reqwest::Error>> {
    fn build<A: ChatAdapter>(
        provider: &ProviderSettings,
        key: Option<String>,
        adapter: A,
    ) -> Result<Arc<dyn ModelProvider>, reqwest::Error> {
        Ok(Arc::new(ChatUpstream::with_adapter(
            provider.id.clone(),
            &provider.base_url,
            provider.wires.clone(),
            key,
            provider.genai_name.clone(),
            provider.read_timeout,
            adapter,
        )?))
    }
    Some(match provider.upstream_wire {
        UpstreamWire::DeepInfra => build(provider, key, DeepInfra),
        UpstreamWire::OpenRouter => build(provider, key, OpenRouter),
        UpstreamWire::Fireworks => build(provider, key, Fireworks),
        UpstreamWire::Together => build(provider, key, Together),
        UpstreamWire::Mistral => build(provider, key, Mistral),
        UpstreamWire::Responses
        | UpstreamWire::ChatCompletions
        | UpstreamWire::AnthropicMessages
        | UpstreamWire::GeminiGenerateContent
        | UpstreamWire::AnthropicBedrock
        | UpstreamWire::AnthropicVertex
        | UpstreamWire::OpenaiTranscriptions
        | UpstreamWire::WhisperCpp
        | UpstreamWire::OpenaiSpeech => return None,
    })
}

/// What a person's files become toward each provider (ADR-AG-0009): off, with no `files` on any provider. The store behind
/// `file_id` is `files.store`; without it, a file by id is refused and an inline file or image still works.
fn files(config: &Config) -> Result<Option<Arc<adam_gateway::input_files::Files>>> {
    let providers: HashMap<String, _> = config
        .providers
        .iter()
        .filter_map(|p| p.files.map(|files| (p.id.clone(), files)))
        .collect();
    if providers.is_empty() {
        if config.files.is_some() {
            tracing::warn!("files.store is set but no provider sets `files`, so no file is read");
        }
        return Ok(None);
    }
    let source: Option<Arc<dyn adam_gateway::file_source::FileSource>> = match &config.files {
        Some(settings) => {
            let client = adam_gateway::s3::S3Client::new(settings.s3.clone())
                .map_err(|_| anyhow!("the HTTP client of the files store could not be built"))?;
            Some(Arc::new(adam_gateway::file_cache::CachedFileSource::new(
                adam_gateway::file_source_s3::S3FileSource::new(client, &settings.prefix),
            )))
        }
        None => None,
    };
    let pdf = adam_gateway::document_pdf::PdfInChild::own_binary()
        .map_err(|_| anyhow!("the gateway's own binary could not be named for the PDF reader"))?;
    tracing::info!(
        "the files of a call are resolved toward the providers that set `files`; a file by id is {}",
        if source.is_some() {
            "read from files.store"
        } else {
            "refused: no files.store"
        }
    );
    Ok(Some(Arc::new(adam_gateway::input_files::Files::new(
        providers,
        source,
        Arc::new(adam_gateway::input_files::StandardReader::new(pdf)),
    ))))
}

async fn run(config: Config, telemetry: Telemetry) -> Result<()> {
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    let mut transcribers: HashMap<String, Arc<dyn Transcriber>> = HashMap::new();
    let mut synthesizers: HashMap<String, Arc<dyn Synthesizer>> = HashMap::new();
    for provider in &config.providers {
        let key = provider.key.as_ref().map(|key| key.expose().to_owned());
        // A speech provider is a `Transcriber` or a `Synthesizer`, served only by its speech door.
        if provider.upstream_wire.is_speech() {
            let upstream = Upstream::new(
                provider.id.clone(),
                &provider.base_url,
                key,
                provider.genai_name.clone(),
                provider.read_timeout,
            )
            .map_err(|_| {
                anyhow!(
                    "the HTTP client of provider {} could not be built",
                    provider.id
                )
            })?;
            if provider.upstream_wire.is_synthesis() {
                synthesizers.insert(
                    provider.id.clone(),
                    Arc::new(OpenAiSpeech::new(upstream)) as Arc<dyn Synthesizer>,
                );
                continue;
            }
            let built: Arc<dyn Transcriber> = match provider.upstream_wire {
                UpstreamWire::WhisperCpp => Arc::new(WhisperCpp::new(upstream)),
                _ => Arc::new(OpenAiAudio::new(upstream)),
            };
            transcribers.insert(provider.id.clone(), built);
            continue;
        }
        let sse = || {
            OpenAiCompatible::new(
                provider.id.clone(),
                &provider.base_url,
                provider.wires.clone(),
                key.clone(),
                provider.genai_name.clone(),
                provider.read_timeout,
            )
            .map(|built| {
                built
                    .with_supports(provider.supports.clone())
                    .with_keeps_responses(provider.keeps_responses)
            })
            .map_err(|_| {
                anyhow!(
                    "the HTTP client of provider {} could not be built",
                    provider.id
                )
            })
        };
        let built: Arc<dyn ModelProvider> =
            if provider.upstream_wire == UpstreamWire::GeminiGenerateContent {
                Arc::new(
                    GeminiGenerateContent::new(
                        provider.id.clone(),
                        &provider.base_url,
                        provider.wires.clone(),
                        key.clone(),
                        provider.genai_name.clone(),
                        provider.read_timeout,
                        provider.gemini,
                    )
                    .map_err(|_| {
                        anyhow!(
                            "the HTTP client of provider {} could not be built",
                            provider.id
                        )
                    })?,
                )
            } else if provider.upstream_wire == UpstreamWire::AnthropicVertex {
                let vertex = provider
                    .vertex
                    .clone()
                    .ok_or_else(|| anyhow!("provider {} has no `vertex` section", provider.id))?;
                Arc::new(
                    AnthropicVertex::new(
                        provider.id.clone(),
                        &provider.base_url,
                        provider.wires.clone(),
                        vertex.account,
                        provider.genai_name.clone(),
                        provider.read_timeout,
                        provider.anthropic.clone(),
                        vertex.settings,
                    )
                    .map_err(|_| {
                        anyhow!(
                            "the HTTP client of provider {} could not be built",
                            provider.id
                        )
                    })?,
                )
            } else if provider.upstream_wire == UpstreamWire::AnthropicMessages {
                Arc::new(
                    AnthropicMessages::new(
                        provider.id.clone(),
                        &provider.base_url,
                        provider.wires.clone(),
                        key.clone(),
                        provider.genai_name.clone(),
                        provider.read_timeout,
                        provider.anthropic.clone(),
                    )
                    .map_err(|_| {
                        anyhow!(
                            "the HTTP client of provider {} could not be built",
                            provider.id
                        )
                    })?,
                )
            } else if provider.upstream_wire == UpstreamWire::AnthropicBedrock {
                Arc::new(
                    AnthropicBedrock::new(
                        provider.id.clone(),
                        &provider.base_url,
                        provider.wires.clone(),
                        key.clone(),
                        provider.genai_name.clone(),
                        provider.read_timeout,
                        provider.bedrock.clone(),
                    )
                    .map_err(|_| {
                        anyhow!(
                            "the HTTP client of provider {} could not be built",
                            provider.id
                        )
                    })?,
                )
            } else if let Some(built) = named_chat(provider, key.clone()) {
                built.map_err(|_| {
                    anyhow!(
                        "the HTTP client of provider {} could not be built",
                        provider.id
                    )
                })?
            } else if provider.upstream_wire == UpstreamWire::ChatCompletions {
                Arc::new(
                    ChatCompletions::new(
                        provider.id.clone(),
                        &provider.base_url,
                        provider.wires.clone(),
                        key.clone(),
                        provider.genai_name.clone(),
                        provider.read_timeout,
                        provider.chat,
                    )
                    .map_err(|_| {
                        anyhow!(
                            "the HTTP client of provider {} could not be built",
                            provider.id
                        )
                    })?,
                )
            } else {
                match provider.transport {
                    TransportMode::Sse => Arc::new(sse()?),
                    TransportMode::Websocket | TransportMode::WebsocketThenSse => {
                        let fallback = if provider.transport == TransportMode::WebsocketThenSse {
                            Some(sse()?)
                        } else {
                            None
                        };
                        Arc::new(
                            OpenAiWebSocket::new(
                                provider.id.clone(),
                                &provider.base_url,
                                provider.wires.clone(),
                                key.clone(),
                                provider.genai_name.clone(),
                                provider.read_timeout,
                                fallback,
                            )
                            .map_err(|error| {
                                anyhow!("the WebSocket client of provider {}: {error}", provider.id)
                            })?
                            // `POST /responses/input_tokens` has no WebSocket form.
                            .with_counter(sse()?)
                            .with_keeps_responses(provider.keeps_responses),
                        )
                    }
                }
            };
        providers.insert(provider.id.clone(), built);
    }
    let sink: Arc<dyn UsageSink> = match &config.usage {
        UsageDestination::Otel => Arc::new(OtelLogSink::new(&telemetry)),
        UsageDestination::File(path) => Arc::new(
            JsonLinesSink::open(path)
                .await
                .with_context(|| "opening the usage file".to_owned())?,
        ),
    };
    // The response store's Redis, connected once: the store and the debit's outbox share it (ADR-AG-0001, ADR-AG-0003).
    let store_redis = match &config.responses {
        Some(settings) => store_redis(settings).await?,
        None => None,
    };
    // The debit sits beside the usage log: it needs the same adam-treasury the balance check asks, and a switch.
    let debit = match config
        .treasury
        .as_ref()
        .and_then(|o| o.debit.map(|d| (o, d)))
    {
        Some((settings, debit)) => {
            let billing: Arc<dyn adam_billing::Billing> = Arc::new(treasury_client(settings)?);
            let outbox = match (&settings.outbox, &store_redis) {
                (Some(outbox), Some(redis)) => {
                    tracing::info!(
                        "the debit outbox is on: a debit dropped, refused or caught by a stop waits in the response store's Redis and is sent again"
                    );
                    let outbox = Outbox::new(
                        Arc::new(RedisOutbox::new(redis.clone(), outbox.prefix.clone())),
                        outbox.clone(),
                    );
                    // Every replica resends; a claim keeps two from sending one entry at once.
                    Resender::new(outbox.clone(), billing.clone(), telemetry.clone(), debit)
                        .spawn();
                    Some(outbox)
                }
                _ => {
                    tracing::warn!(
                        "the debit has no outbox (it needs responses.store.redis): a dropped or refused debit is only counted and logged"
                    );
                    None
                }
            };
            Some(DebitQueue::spawn_with_outbox(
                billing,
                debit,
                telemetry.clone(),
                outbox,
            ))
        }
        None => {
            tracing::warn!(
                "budget.treasury.debit is not on: model calls are metered in the usage log but no balance goes down"
            );
            None
        }
    };
    let usage: Arc<dyn UsageSink> = match &debit {
        Some(queue) => Arc::new(DebitingSink::new(sink, queue.clone())),
        None => sink,
    };
    let identity: Arc<dyn CallerIdentity> = match config.identity_mode {
        IdentityMode::Edge => Arc::new(config.edge.clone()),
        IdentityMode::Open => {
            tracing::warn!(
                "identity.mode is open: every request without edge headers is the account local-dev"
            );
            Arc::new(OpenForDevelopment::new(config.edge.clone()))
        }
    };
    let signed_agents = match &config.signed_agents {
        Some(settings) => {
            let signed = signed_agents(settings).await?;
            Some(Arc::new(match &config.projects {
                Some(projects) => signed.with_projects(project_access(projects)?),
                None => signed,
            }))
        }
        None => None,
    };
    let budget: Arc<dyn BudgetSource> = match &config.treasury {
        Some(settings) => Arc::new(treasury(settings)?),
        None => {
            if config.budget_mode == BudgetMode::Enforce {
                tracing::warn!(
                    "budget.treasury is not set: with budget.mode enforce, every model call is a 503 budget_unavailable"
                );
            }
            Arc::new(Unwired)
        }
    };
    let project_ledger = match (&config.projects, &signed_agents, &config.treasury) {
        (Some(projects), Some(signed), Some(settings)) => Some(ProjectLedger::new(
            Arc::new(treasury_client(settings)?),
            signed.clone(),
            &projects.ledger_subject,
        )),
        _ => None,
    };
    let budget: Arc<dyn BudgetSource> = match (&project_ledger, &config.treasury) {
        (Some(ledger), Some(settings)) => {
            Arc::new(ProjectBudget::new(budget, ledger.clone(), settings.timeout))
        }
        _ => budget,
    };
    // The rate limits and the cap on calls in flight (ADR-AG-0004) count in the same Redis, over one connection.
    let (limits, in_flight, provider_caps) = match &config.limits {
        Some(settings) => {
            let redis = limits_redis(settings).await?;
            let in_flight = config
                .max_in_flight
                .map(|max| in_flight(settings, redis.clone(), max))
                .map(|cap| match &config.projects {
                    Some(projects) => cap.with_project_max(projects.max_in_flight),
                    None => cap,
                });
            let caps = provider_caps(&config.providers, settings, &redis);
            (
                Some(model_limits(settings, redis, telemetry.clone())),
                in_flight,
                caps,
            )
        }
        None => {
            if config.budget_mode == BudgetMode::Enforce {
                tracing::warn!(
                    "limits is not set, so budget.maxInFlight has no Redis to count in: a person's metered calls in flight are not capped"
                );
            }
            (None, None, HashMap::new())
        }
    };
    let responses = config
        .responses
        .as_ref()
        .map(|settings| response_store(settings, store_redis.clone()));
    let files = files(&config)?;
    let (own_keys, own_calls) = match &config.own_keys {
        Some(settings) => {
            let (keys, meter) = own_keys(settings).await?;
            let keys = Arc::new(keys);
            // Calls on own models are served on the signed path only; without it the keys are listed by nobody and called by nobody.
            let calls = signed_agents.is_some().then(|| {
                Arc::new(
                    adam_gateway::own_keys::call::OwnCalls::fixed(Arc::clone(&keys), meter)
                        .with_memory_limit(settings.max_memory_bytes),
                )
            });
            (Some(keys), calls)
        }
        None => (None, None),
    };
    let configured: Arc<dyn adam_gateway::catalogue::Catalogue> = Arc::new(
        ConfigCatalogue::new(config.models.clone()).with_upstreams(config.upstreams.clone()),
    );
    let catalogue: Arc<dyn adam_gateway::catalogue::Catalogue> = match &own_keys {
        Some(keys) => Arc::new(adam_gateway::own_keys::catalogue::OwnKeyCatalogue::new(
            configured,
            Arc::clone(keys),
        )),
        None => configured,
    };
    // The internal APIs, each on a listener of its own, which the edge never reaches: the own keys' and the projects'.
    let mut internal: Vec<(&'static str, std::net::SocketAddr, axum::Router)> = Vec::new();
    if let (Some(keys), Some(signed), Some(settings)) =
        (&own_keys, &signed_agents, &config.own_keys)
    {
        internal.push((
            "ownKeys",
            settings.internal,
            adam_gateway::own_keys::internal::router(Arc::clone(keys), signed.clone()),
        ));
    }
    if let (Some(ledger), Some(signed), Some(settings)) =
        (project_ledger, &signed_agents, &config.projects)
    {
        internal.push((
            "projects",
            settings.internal,
            adam_gateway::project::internal::router(ledger, signed.clone()),
        ));
    }
    let gateway = Arc::new(Gateway {
        catalogue,
        own_keys,
        own_calls,
        providers,
        transcribers,
        synthesizers,
        speech: config.speech,
        synthesis: config.synthesis,
        stream: adam_gateway::speech_stream::Stream::new(config.stream),
        identity,
        signed_agents,
        limits,
        in_flight,
        provider_caps,
        responses,
        budget: BudgetGate::new(config.budget_mode, budget, telemetry.clone()),
        usage,
        telemetry,
        websocket: config.websocket,
        background: adam_gateway::background::Background::new(config.background),
        files,
    });
    let stopping = Arc::clone(&gateway);
    let catalog = config.catalog.clone();
    let base_path = config.base_path.clone();
    let surfaces = config.surfaces.clone();
    let addr = adam_service::config::listen_addr(config.listen)
        .map_err(|error| anyhow!("HOST/PORT are not usable: {error}"))?;
    // The internal APIs' ports are bound here, before the start goes on: a port that cannot be bound stops the start, instead of a
    // gateway that lists own models and can never be told to forget a key.
    let mut listeners = Vec::new();
    for (section, addr, router) in internal {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("the internal API of {section} cannot listen on {addr}"))?;
        listeners.push((section, addr, listener, router));
    }
    let mut internal_tasks = Vec::new();
    for (section, addr, listener, router) in listeners {
        tracing::info!("{section} is on: its internal API listens on {addr}");
        let task = tokio::spawn(adam_service::serve::serve_listener(
            router,
            listener,
            adam_service::serve::shutdown_signal(),
        ));
        internal_tasks.push((section, task));
    }
    // The catalogue is public, like the probes and the model list: no caller identity (ADR-0070).
    let served = adam_service::serve::serve(
        router_under(&base_path, &surfaces, gateway).merge(catalog.router()),
        addr,
    )
    .await
    .context("serving");
    for (section, task) in internal_tasks {
        // A public port that could not be bound, or a server that failed, must not leave an internal API alone and the process
        // alive: it is stopped with the rest. After a shutdown signal every port drains on its own, so it is waited for.
        if served.is_err() {
            task.abort();
        }
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!("the internal API of {section} stopped: {error}"),
            Err(error) if error.is_cancelled() => {}
            Err(error) => tracing::error!("the internal API of {section} stopped: {error}"),
        }
    }
    // The server has stopped taking calls. Background responses still running end or are stopped first, so their debits
    // are queued; then the debits still queued get a bounded time to reach adam-treasury.
    stopping.background.stop().await;
    if let Some(queue) = debit {
        queue.flush().await;
    }
    served
}

/// Who is of a shared project (`projects.access`): the orchestrator's internal listener.
fn project_access(
    settings: &adam_gateway::project::config::ProjectsSettings,
) -> Result<Arc<dyn adam_gateway::project::access::ProjectAccess>> {
    tracing::info!(
        "projects is on: a call that carries a project's signed statement is paid by the project's owner"
    );
    Ok(Arc::new(
        adam_gateway::project::access::HttpProjectAccess::new(
            &settings.access_url,
            settings.access_token.clone(),
            settings.access_timeout,
        )
        .context("building the client of the projects' access")?,
    ))
}

/// The own keys (`ownKeys`): the directory in Redis, the read-only vault, the fixed hosts of the providers.
async fn own_keys(
    settings: &adam_gateway::own_keys::config::OwnKeysSettings,
) -> Result<(
    adam_gateway::own_keys::OwnKeys,
    Arc<dyn adam_gateway::own_keys::call::OwnMeter>,
)> {
    use adam_gateway::own_keys::call::DirectoryMeter;
    use adam_gateway::own_keys::checker::Checker;
    use adam_gateway::own_keys::directory::RedisDirectory;
    use adam_gateway::own_keys::vault::OpenBaoReader;
    let redis = RedisStore::connect(
        settings.redis_url.expose(),
        &settings.redis_prefix,
        settings.redis_timeout,
        settings.redis_ca.clone(),
        settings.redis_cluster,
    )
    .await
    .map_err(|_| anyhow!("the Redis of the own keys did not answer at start (ownKeys.redis)"))?;
    let vault = OpenBaoReader::new(settings.vault.clone())
        .map_err(|error| anyhow!("ownKeys.vault is not usable: {error}"))?;
    let checker = Checker::fixed()
        .map_err(|_| anyhow!("the HTTP client of the own keys could not be built"))?;
    tracing::info!(
        "ownKeys is on for {} provider(s): a person's own model keys are checked and listed here, and read from the vault only when a call needs one",
        settings.providers.len()
    );
    let directory = Arc::new(RedisDirectory::new(Arc::new(redis), &settings.redis_prefix));
    let meter: Arc<dyn adam_gateway::own_keys::call::OwnMeter> =
        Arc::new(DirectoryMeter::new(directory.clone()));
    let keys = adam_gateway::own_keys::OwnKeys::new(
        settings.providers.clone(),
        directory,
        Arc::new(vault),
        checker,
        settings.cache_ttl,
    );
    // The keys that ended leave memory even when nobody asks for them again.
    keys.spawn_sweeper();
    Ok((keys, meter))
}

/// The gateway's own Redis of `limits`: the rate limits' counters and the calls in flight.
async fn limits_redis(settings: &LimitsSettings) -> Result<RedisStore> {
    RedisStore::connect(
        settings.redis_url.expose(),
        &settings.redis_prefix,
        settings.redis_timeout,
        settings.redis_ca.clone(),
        settings.redis_cluster,
    )
    .await
    .map_err(|_| anyhow!("the limits' Redis did not answer at start (limits.redis)"))
}

/// The per-model rate limits (`limits`): the edge's fixed-window counters, in the gateway's own Redis.
fn model_limits(settings: &LimitsSettings, store: RedisStore, telemetry: Telemetry) -> ModelLimits {
    tracing::info!(
        window_secs = settings.window_secs,
        "limits is on: each model's calls are counted per account and in total, in Redis"
    );
    ModelLimits::new(
        settings.window_secs,
        settings.default,
        settings.models.clone(),
        Arc::new(store),
        Arc::new(SystemClock),
        telemetry,
    )
}

/// The cap on a person's metered calls in flight (`budget.maxInFlight`, ADR-AG-0004), in the same Redis as the limits.
fn in_flight(settings: &LimitsSettings, store: RedisStore, max: u64) -> InFlight {
    tracing::info!(
        "budget.maxInFlight is on: a person's metered calls in flight are capped at {max}, counted in the limits' Redis"
    );
    InFlight::new(
        max,
        Arc::new(RedisInFlight::new(store, settings.redis_prefix.clone())),
        Arc::new(SystemClock),
    )
}

/// The caps on providers' calls in flight (`providers[].maxConcurrent`, ADR-AG-NNNN, proposed), in the same Redis as the limits,
/// under keys of their own (`<keyPrefix>provider-inflight:{<provider>}`), so replicas share each count.
fn provider_caps(
    providers: &[ProviderSettings],
    settings: &LimitsSettings,
    store: &RedisStore,
) -> HashMap<String, ProviderCap> {
    let flights = Arc::new(RedisInFlight::new(
        store.clone(),
        format!("{}provider-", settings.redis_prefix),
    ));
    providers
        .iter()
        .filter_map(|p| {
            let max = p.max_concurrent?;
            tracing::info!(
                provider = %p.id,
                "providers[].maxConcurrent is on: at most {max} calls at once, counted in the limits' Redis"
            );
            Some((
                p.id.clone(),
                ProviderCap::new(
                    p.id.clone(),
                    max,
                    p.busy_retry_after_secs,
                    flights.clone(),
                    Arc::new(SystemClock),
                ),
            ))
        })
        .collect()
}

/// The store of the Responses API's state (`responses.store`, ADR-AG-0001): the gateway's own Redis (`redis`, connected by
/// [`store_redis`]), or this process's memory.
fn response_store(
    settings: &ResponsesSettings,
    redis: Option<RedisStore>,
) -> Arc<dyn ResponseStore> {
    match (&settings.store, redis) {
        (ResponseStoreSettings::Redis { prefix, .. }, Some(redis)) => {
            tracing::info!(
                "responses.store is on: responses are kept in Redis, under the account that made them, for responses.retention"
            );
            Arc::new(RedisResponseStore::new(
                redis,
                prefix.clone(),
                settings.retention,
            ))
        }
        _ => {
            tracing::warn!(
                "responses.store is memory: stored responses live in this process only, and a restart or another replica does not see them"
            );
            Arc::new(MemoryResponseStore::new(settings.retention))
        }
    }
}

/// The response store's Redis, or `None` for a memory store.
async fn store_redis(settings: &ResponsesSettings) -> Result<Option<RedisStore>> {
    let ResponseStoreSettings::Redis {
        url,
        cluster,
        ca,
        prefix,
        timeout,
    } = &settings.store
    else {
        return Ok(None);
    };
    RedisStore::connect(url.expose(), prefix, *timeout, ca.clone(), *cluster)
        .await
        .map(Some)
        .map_err(|_| {
            anyhow!("the response store's Redis did not answer at start (responses.store.redis)")
        })
}

/// `adam-gateway purge-account <account_id>`: delete every key of one account from the response store, and its debits
/// waiting in the outbox (ADR-AG-0003), and print how many went. For the account deletion job (ADR-AG-0001, decision 6).
async fn purge_account(config: &Config, account: &str) -> Result<u64> {
    let settings = config
        .responses
        .as_ref()
        .ok_or_else(|| anyhow!("the file has no responses.store: there is nothing to purge"))?;
    let Some(redis) = store_redis(settings).await? else {
        return Err(anyhow!(
            "responses.store is memory: its keys live in the serving process, and no other process can purge them"
        ));
    };
    let store = response_store(settings, Some(redis.clone()));
    let mut removed = store
        .purge_account(account)
        .await
        .map_err(|_| anyhow!("the response store did not answer"))?;
    if let Some(outbox) = config.treasury.as_ref().and_then(|t| t.outbox.as_ref()) {
        removed += RedisOutbox::new(redis, outbox.prefix.clone())
            .purge_account(account)
            .await
            .map_err(|_| anyhow!("the debit outbox did not answer"))?;
    }
    Ok(removed)
}

/// The signed-agent path (`identity.signedAgents`): the edge's verifier over the edge's Redis, for the gateway's audience,
/// and the person's prompt envelope.
async fn signed_agents(settings: &SignedAgentsSettings) -> Result<SignedAgents> {
    let store = Arc::new(
        RedisStore::connect(
            settings.redis_url.expose(),
            &settings.redis_prefix,
            settings.redis_timeout,
            settings.redis_ca.clone(),
            settings.redis_cluster,
        )
        .await
        .map_err(|_| {
            anyhow!("the edge's Redis did not answer at start (identity.signedAgents.redis)")
        })?,
    );
    let mut seal = settings.seal.clone().into_iter();
    let first = seal
        .next()
        .ok_or_else(|| anyhow!("identity.signedAgents.seal names no key"))?;
    let clock = Arc::new(SystemClock);
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store,
        clock,
        first,
        Limits::default(),
    )
    .with_extra_seal_keys(seal.collect())
    .with_refused_keys(settings.refused_keys.clone());
    tracing::info!(
        audience = %settings.audience,
        "identity.signedAgents is on: a cloud agent's signed calls are checked here and billed to the person who signed their prompt"
    );
    Ok(SignedAgents::new(
        verifier,
        adam_gateway::signed_agents::SignedAgentsSettings {
            audience: settings.audience.clone(),
            prompt_audience: settings.prompt_audience.clone(),
            max_age_secs: settings.prompt_max_age_secs,
            max_body: u64::try_from(MAX_BODY).unwrap_or(u64::MAX),
            verify_timeout: settings.verify_timeout,
            any_agent_workloads: settings.any_agent_workloads.clone(),
        },
    ))
}

/// The client of adam-treasury, for the balance check and the debit. adam-treasury runs in its headers mode: the gateway holds
/// no token for it and forwards the caller's edge identity on each call.
fn treasury_client(settings: &TreasurySettings) -> Result<adam_billing::Treasury> {
    adam_billing::Treasury::new(
        adam_billing::Settings::new(settings.url.clone()).timeout(settings.timeout),
    )
    .context("building the adam-treasury client")
}

/// The balance source over adam-treasury's `getAllowed` (ADR-0058, slice 3), as above.
fn treasury(settings: &TreasurySettings) -> Result<TreasuryBudget> {
    let billing = treasury_client(settings)?;
    tracing::info!(
        timeout_ms = u64::try_from(settings.timeout.as_millis()).unwrap_or(u64::MAX),
        "the balance is read from adam-treasury's getAllowed"
    );
    Ok(TreasuryBudget::new(Arc::new(billing), settings.timeout))
}

/// `adam-gateway reconcile` (ADR-AG-0008): resend the debit of each usage record in the window to adam-treasury and report
/// what it had not recorded. It reads the collector's archive in S3 and calls adam-treasury; it opens no Redis and needs no
/// provider key. Exit codes: 0 nothing failed (events it accepted are logged, not failures), 1 a batch was refused or not
/// answered or an S3 read failed, 78 the settings are refused (the same as a configuration error).
async fn reconcile(run: ReconcileRun) -> std::process::ExitCode {
    // The one telemetry pipeline, as the server's: the counters and the log line leave through it, and dropping the guard
    // flushes them before the process exits.
    let guard = run.telemetry.init(SERVICE);
    let telemetry = Telemetry::from_shared(&guard);
    let code = match reconcile_run(&run, &telemetry).await {
        Ok(summary) => summary.exit_code(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "reconcile did not run");
            match error.downcast_ref::<adam_gateway::reconcile::ReconcileError>() {
                Some(_) => adam_service::config::file::CONFIG_EXIT,
                None => 1,
            }
        }
    };
    drop(guard);
    std::process::ExitCode::from(code)
}

async fn reconcile_run(
    run: &ReconcileRun,
    telemetry: &Telemetry,
) -> Result<adam_gateway::reconcile::Summary> {
    let billing = treasury_client(&run.treasury)?;
    let source = adam_gateway::s3::S3Client::new(run.s3.clone())
        .map_err(|_| anyhow!("the HTTP client of the archive could not be built"))?;
    Ok(adam_gateway::reconcile::run(
        chrono::Utc::now(),
        run.lookback_days,
        run.settle_minutes,
        run.intake_window_days,
        &run.partition,
        &source,
        &billing,
        telemetry,
        &adam_gateway::reconcile::Options::new(run.cache_write_meter),
    )
    .await?)
}

/// A subcommand of the binary: `purge-account <account_id>`; `reconcile` is handled before the whole file is loaded.
async fn subcommand(config: &Config, command: &str, args: &[String]) -> std::process::ExitCode {
    match (command, args) {
        ("purge-account", [account]) if adam_gateway::identity::usable(account) => {
            match purge_account(config, account).await {
                Ok(count) => {
                    println!("{count}");
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{SERVICE}: {error:#}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        ("purge-account", _) => {
            eprintln!(
                "{SERVICE}: usage: purge-account <account_id> (an account id is at most 128 characters of letters, digits and `_ . : @ -`)"
            );
            std::process::ExitCode::from(2)
        }
        _ => {
            eprintln!(
                "{SERVICE}: unknown command `{command}`; the commands are purge-account and reconcile"
            );
            std::process::ExitCode::from(2)
        }
    }
}

/// `adam-gateway document-text [max text bytes]` is the PDF reader's child (ADR-AG-0009, `document_pdf`). It runs before
/// anything else: no configuration file, no telemetry and no runtime (a runtime's threads would count against the
/// address-space limit the child sets on itself), and it reads no environment.
fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(adam_gateway::document_pdf::CHILD_COMMAND) {
        return adam_gateway::document_pdf::child_main(&args[1..]);
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(serve_main()),
        Err(error) => {
            eprintln!("{SERVICE}: the runtime could not start: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn serve_main() -> std::process::ExitCode {
    // Before any connection: the Redis client's TLS config needs a process default (crypto.rs).
    adam_gateway::crypto::install_default_provider();
    let invocation = match Invocation::from_env() {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("{SERVICE}: {error}");
            return std::process::ExitCode::from(2);
        }
    };
    if invocation.rest.first().map(String::as_str) == Some("reconcile") {
        if invocation.rest.len() > 1 {
            eprintln!(
                "{SERVICE}: usage: reconcile (it takes no argument; its settings are the file's `reconcile`)"
            );
            return std::process::ExitCode::from(2);
        }
        let run = settings_or_exit::<FileConfig, ReconcileRun>(
            SERVICE,
            &invocation,
            Config::reconcile_from_file,
        );
        return reconcile(run).await;
    }
    let config = settings_or_exit::<FileConfig, Config>(SERVICE, &invocation, Config::from_file);
    if let Some(command) = invocation.rest.first() {
        return subcommand(&config, command, &invocation.rest[1..]).await;
    }
    // The repository's one telemetry pipeline (logs, spans, metrics, the request span). The GenAI signals
    // are added beside it on the same providers.
    let guard = config.telemetry.init(SERVICE);
    let telemetry = Telemetry::from_shared(&guard);
    match run(config, telemetry).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "another-llm-gateway stopped");
            std::process::ExitCode::FAILURE
        }
    }
}
