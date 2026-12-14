//! The configuration file (ADR-0053): the example loads, every rule refuses what it should, every
//! error names a key and never a value, and a provider key is read from its file and printed nowhere.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};

const EXAMPLE: &str = include_str!("../config.example.yaml");
const KEY: &str = "sk-live-must-never-be-printed-42";

/// The example, with its `/secrets/...` paths pointing into a temporary directory that holds the files.
fn example(dir: &std::path::Path) -> String {
    std::fs::create_dir_all(dir.join("provider-deepinfra")).unwrap();
    std::fs::create_dir_all(dir.join("provider-llama")).unwrap();
    std::fs::create_dir_all(dir.join("provider-speech")).unwrap();
    std::fs::write(dir.join("provider-speech/apiKey"), "speech-key\n").unwrap();
    std::fs::create_dir_all(dir.join("provider-tts")).unwrap();
    std::fs::write(dir.join("provider-tts/apiKey"), "tts-key\n").unwrap();
    std::fs::create_dir_all(dir.join("otel")).unwrap();
    std::fs::write(dir.join("provider-deepinfra/apiKey"), format!("{KEY}\n")).unwrap();
    std::fs::create_dir_all(dir.join("provider-fireworks")).unwrap();
    std::fs::write(dir.join("provider-fireworks/apiKey"), "fw-key\n").unwrap();
    std::fs::create_dir_all(dir.join("provider-mistral")).unwrap();
    std::fs::write(dir.join("provider-mistral/apiKey"), "mi-key\n").unwrap();
    std::fs::create_dir_all(dir.join("provider-gemini")).unwrap();
    std::fs::write(dir.join("provider-gemini/apiKey"), "ge-key\n").unwrap();
    std::fs::create_dir_all(dir.join("provider-anthropic")).unwrap();
    std::fs::write(dir.join("provider-anthropic/apiKey"), "an-key\n").unwrap();
    std::fs::write(dir.join("provider-llama/apiKey"), "another-key\n").unwrap();
    std::fs::create_dir_all(dir.join("files-s3")).unwrap();
    std::fs::write(dir.join("files-s3/accessKeyId"), "AKIDFILES\n").unwrap();
    std::fs::write(dir.join("files-s3/secretAccessKey"), "files-secret\n").unwrap();
    std::fs::write(dir.join("otel/authorization"), "Bearer otel-token\n").unwrap();
    EXAMPLE.replace("/secrets/", &format!("{}/", dir.display()))
}

fn load(text: &str) -> Result<Config, Vec<FileError>> {
    load_str::<FileConfig>("test.yaml", text, &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
}

fn errors_of(text: &str) -> String {
    load(text)
        .expect_err("refused")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_example_loads_and_the_keys_are_read_from_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let config = load(&example(dir.path())).expect("the example is valid");
    assert_eq!(config.models.len(), 7);
    // The shared model: one catalogue entry, its first upstream's provider, and the three upstreams with their weights.
    let shared = &config.upstreams["example-shared-model"];
    assert_eq!(
        shared
            .iter()
            .map(|u| (u.provider.as_str(), u.weight))
            .collect::<Vec<_>>(),
        [("anthropic", 50), ("gemini", 30), ("deepinfra", 20)]
    );
    assert_eq!(config.models[3].provider, "anthropic");
    assert_eq!(
        config.upstreams.len(),
        1,
        "a model with one provider has no upstreams"
    );
    assert_eq!(config.providers[0].key.as_ref().unwrap().expose(), KEY);
    assert!(config.providers[0].supports.is_empty());
    // The named Chat Completions providers of the example, each on its own wire (ADR-AG-0005).
    let fireworks = &config.providers[1];
    assert_eq!(fireworks.id, "fireworks");
    assert_eq!(
        fireworks.upstream_wire,
        adam_gateway::provider::UpstreamWire::Fireworks
    );
    let mistral = &config.providers[2];
    assert_eq!(mistral.id, "mistral");
    assert_eq!(
        mistral.upstream_wire,
        adam_gateway::provider::UpstreamWire::Mistral
    );
    // The self-hosted Chat Completions server: the generic wire, and its `chat` block is read.
    let vllm = &config.providers[6];
    assert_eq!(vllm.id, "vllm");
    assert_eq!(
        vllm.upstream_wire,
        adam_gateway::provider::UpstreamWire::ChatCompletions
    );
    assert!(vllm.chat.include_usage);
    assert!(vllm.key.is_none());
    let anthropic = &config.providers[3];
    assert_eq!(
        anthropic.upstream_wire,
        adam_gateway::provider::UpstreamWire::AnthropicMessages
    );
    assert_eq!(anthropic.anthropic.version, "2026-10-21");
    assert_eq!(anthropic.anthropic.default_max_tokens, 8192);
    let gemini = &config.providers[4];
    assert_eq!(
        gemini.upstream_wire,
        adam_gateway::provider::UpstreamWire::GeminiGenerateContent
    );
    assert_eq!(gemini.genai_name, "gcp.gemini");
    assert_eq!(
        config.telemetry.otlp_headers[0].1.expose(),
        "Bearer otel-token"
    );
    // Nothing a person logs with `{:?}` carries a key or a header value.
    let printed = format!("{config:?}");
    for secret in [
        KEY,
        "another-key",
        "otel-token",
        "an-key",
        "fw-key",
        "mi-key",
        "speech-key",
    ] {
        assert!(!printed.contains(secret), "Debug printed {secret}");
    }
}

#[test]
fn a_missing_key_file_names_the_path_and_the_key_never_a_value() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path()).replace("provider-deepinfra/apiKey", "nowhere/apiKey");
    let errors = errors_of(&text);
    assert!(errors.contains("providers[0].apiKey"), "{errors}");
    assert!(errors.contains("nowhere/apiKey"), "{errors}");
}

#[test]
fn a_secret_is_a_file_never_an_environment_variable_or_a_value() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let env = base.replace(
        &format!(
            "{{ file: {}/provider-deepinfra/apiKey }}",
            dir.path().display()
        ),
        "{ env: DEEPINFRA_KEY }",
    );
    assert!(errors_of(&env).contains("providers[0].apiKey"));
    // A literal key is not even the right shape.
    let literal = base.replace(
        &format!(
            "{{ file: {}/provider-deepinfra/apiKey }}",
            dir.path().display()
        ),
        "sk-literal-value",
    );
    let errors = errors_of(&literal);
    assert!(!errors.contains("sk-literal-value"), "{errors}");
}

#[test]
fn there_is_no_authentication_setting_to_set() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    for extra in [
        "auth: { jwksUrl: https://idp/jwks }",
        "apiKeys: [abc]",
        "identity2: {}",
    ] {
        let errors = errors_of(&format!("{base}\n{extra}\n"));
        assert!(!errors.contains("https://idp"), "{errors}");
    }
    let in_identity = base.replace(
        "identity:\n  mode: edge",
        "identity:\n  jwksUrl: https://idp/jwks\n  mode: edge",
    );
    assert!(
        load(&in_identity).is_err(),
        "an unknown key under identity is refused"
    );
}

#[test]
fn budget_enforce_and_the_references_are_checked_together() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let text = base.replace(
        "provider: deepinfra\n    providerModel: example-org",
        "provider: ghost\n    providerModel: example-org",
    );
    let errors = errors_of(&text);
    assert!(errors.contains("models[0].provider"), "{errors}");
}

#[test]
fn the_budget_enforces_by_default_and_shadow_is_refused() {
    use adam_gateway::budget::BudgetMode;
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    assert!(base.contains("mode: enforce"), "the example sets enforce");
    assert_eq!(load(&base).unwrap().budget_mode, BudgetMode::Enforce);
    let without = base.replace("budget:\n  mode: enforce\n", "budget:\n");
    assert_eq!(load(&without).unwrap().budget_mode, BudgetMode::Enforce);
    // `off` reads the edge's identity in a deployment, so it is refused there: no mode lets a caller skip payment.
    let off = without_treasury(&base).replace("mode: enforce", "mode: off");
    let errors = errors_of(&off);
    assert!(
        errors.contains("budget.mode") && errors.contains("identity.mode: open"),
        "{errors}"
    );
    // A developer's machine says so twice: `identity.mode: open` and `budget.mode: off`.
    let local = off.replace("identity:\n  mode: edge", "identity:\n  mode: open");
    assert_ne!(local, off, "the example sets identity.mode: edge");
    assert_eq!(load(&local).unwrap().budget_mode, BudgetMode::Off);
    let shadow = base.replace("mode: enforce", "mode: shadow");
    let errors = errors_of(&shadow);
    assert!(
        errors.contains("shadow") && errors.contains("removed"),
        "{errors}"
    );
    let other = base.replace("mode: enforce", "mode: nothing");
    assert!(load(&other).is_err());
}

#[test]
fn identity_open_is_allowed_only_by_saying_so() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    assert_eq!(
        load(&base).unwrap().identity_mode,
        adam_gateway::config::IdentityMode::Edge
    );
    let open = base.replace("mode: edge", "mode: open");
    assert_eq!(
        load(&open).unwrap().identity_mode,
        adam_gateway::config::IdentityMode::Open
    );
    assert!(load(&base.replace("mode: edge", "mode: nobody")).is_err());
}

#[test]
fn the_otel_sink_needs_an_endpoint_and_the_file_sink_needs_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let no_endpoint = base.replace(
        "otlpEndpoint: http://otel-collector.observability.svc.cluster.local:4318",
        "",
    );
    assert!(errors_of(&no_endpoint).contains("telemetry.otlp"));
    assert!(errors_of(&base.replace("sink: otel", "sink: file")).contains("usage.file"));
}

#[test]
fn the_gateway_has_no_price_or_margin_setting_only_a_display_price() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    // The gateway does not price calls: a margin or a price table is not a setting here.
    for extra in [
        "pricing: { marginBps: 3000 }",
        "priceTable: {}",
        "currency: USD",
    ] {
        assert!(load(&format!("{base}\n{extra}\n")).is_err(), "{extra}");
    }
    // A display price is bounded to what the collector's integer arithmetic is designed for.
    let too_dear = base.replace(
        "outputNanoPerMillion: 2000000000",
        "outputNanoPerMillion: 100000000001",
    );
    assert!(errors_of(&too_dear).contains("displayPricing.outputNanoPerMillion"));
}

#[test]
fn the_chat_block_and_a_websocket_need_the_right_wire() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    // `chat` on a Responses provider, and a WebSocket on a Chat Completions provider, are refused.
    let text = base.replacen(
        "    apiKey:",
        "    chat: { includeUsage: false }\n    apiKey:",
        1,
    );
    assert!(
        errors_of(&text).contains("providers[0].chat"),
        "{}",
        errors_of(&text)
    );
    // A named Chat Completions wire takes no `chat` block, and no WebSocket either.
    let text = base.replace(
        "    upstreamWire: fireworks",
        "    upstreamWire: fireworks\n    chat: { includeUsage: false }\n    transport: websocket",
    );
    let errors = errors_of(&text);
    assert!(errors.contains("providers[1].chat"), "{errors}");
    assert!(errors.contains("providers[1].transport"), "{errors}");
    let text = base.replace(
        "    upstreamWire: chat_completions",
        "    upstreamWire: chat_completions\n    transport: websocket",
    );
    assert!(
        errors_of(&text).contains("providers[6].transport"),
        "{}",
        errors_of(&text)
    );
}

/// The example without its `budget.treasury` section.
fn without_treasury(text: &str) -> String {
    let start = text
        .find("  treasury:\n")
        .expect("the example names budget.treasury");
    let end = start
        + text[start..]
            .find("\n\n")
            .expect("the section ends with a blank line");
    format!("{}{}", &text[..start], &text[end + 1..])
}

#[test]
fn the_example_reads_the_balance_from_treasury_with_no_credential_and_no_currency() {
    let dir = tempfile::tempdir().unwrap();
    let config = load(&example(dir.path())).unwrap();
    let billing = config.treasury.as_ref().expect("budget.treasury");
    assert_eq!(
        billing.url,
        "http://adam-treasury.billing.svc.cluster.local:8080"
    );
    assert_eq!(billing.timeout, std::time::Duration::from_millis(2000));
}

#[test]
fn treasury_has_defaults_and_is_optional() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let lean = base.replace("    timeoutMs: 2000\n", "");
    assert_ne!(lean, base);
    let billing = load(&lean).unwrap().treasury.unwrap();
    assert_eq!(billing.timeout, std::time::Duration::from_millis(2000));
    // Without the section, enforce still loads, with no source: every call is a 503 (fail closed).
    let none = load(&without_treasury(&base)).unwrap();
    assert!(none.treasury.is_none());
    assert_eq!(none.budget_mode, adam_gateway::budget::BudgetMode::Enforce);
}

#[test]
fn the_former_key_openbilling_still_loads_as_treasury() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let former = base.replace("\n  treasury:\n", "\n  openbilling:\n");
    assert_ne!(former, base, "the example names budget.treasury");
    let old = load(&former).unwrap().treasury.unwrap();
    let new = load(&base).unwrap().treasury.unwrap();
    assert_eq!(old.url, new.url);
    assert_eq!(old.timeout, new.timeout);
    // Both names at once: refused, naming the former one.
    let section = &base[base.find("  treasury:\n").unwrap()..];
    let section = &section[..section.find("\n\n").unwrap() + 1];
    let both = base.replacen(
        section,
        &format!(
            "{section}{}",
            section.replacen("  treasury:", "  openbilling:", 1)
        ),
        1,
    );
    assert!(
        errors_of(&both).contains("budget.openbilling"),
        "{}",
        errors_of(&both)
    );
}

#[test]
fn treasury_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    for (from, to, key) in [
        (
            "url: http://adam-treasury.billing",
            "url: ftp://adam-treasury.billing",
            "budget.treasury.url",
        ),
        (
            "timeoutMs: 2000",
            "timeoutMs: 60000",
            "budget.treasury.timeoutMs",
        ),
        (
            "timeoutMs: 2000",
            "timeoutMs: 10",
            "budget.treasury.timeoutMs",
        ),
        ("mode: enforce", "mode: off", "budget.treasury"),
    ] {
        let text = base.replace(from, to);
        assert_ne!(text, base, "{from}");
        let errors = errors_of(&text);
        assert!(errors.contains(key), "{to}: {errors}");
    }
}

#[test]
fn the_debit_is_on_with_its_section_has_defaults_and_a_switch() {
    use adam_gateway::debit::DebitSettings;
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let debit = load(&base).unwrap().treasury.unwrap().debit;
    assert_eq!(debit, Some(DebitSettings::default()));
    // A bare section is on, with the defaults.
    let bare = load(
        &base
            .replace("      enabled: true", "")
            .replace("queueCapacity: 10000", "queueCapacity: 5"),
    )
    .unwrap();
    assert_eq!(bare.treasury.unwrap().debit.unwrap().queue_capacity, 5);
    // The switch turns it off with the section kept, and no section is off.
    let off = load(&base.replace("enabled: true", "enabled: false")).unwrap();
    assert!(off.treasury.unwrap().debit.is_none());
    let start = base.find("    debit:\n").unwrap();
    let end = start + base[start..].find("\n\n").unwrap();
    let without = format!("{}{}", &base[..start], &base[end + 1..]);
    assert!(load(&without).unwrap().treasury.unwrap().debit.is_none());
}

#[test]
fn the_cache_write_meter_is_off_by_default_and_a_switch() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    assert!(
        base.contains("cacheWriteMeter: false"),
        "the example names the switch"
    );
    let off = load(&base).unwrap().treasury.unwrap().debit.unwrap();
    assert!(!off.cache_write_meter);
    let absent = load(&base.replace("      cacheWriteMeter: false\n", "")).unwrap();
    assert!(!absent.treasury.unwrap().debit.unwrap().cache_write_meter);
    let on = load(&base.replace("cacheWriteMeter: false", "cacheWriteMeter: true")).unwrap();
    assert!(on.treasury.unwrap().debit.unwrap().cache_write_meter);
}

#[test]
fn the_debit_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    for (from, to, key) in [
        (
            "queueCapacity: 10000",
            "queueCapacity: 0",
            "debit.queueCapacity",
        ),
        ("concurrency: 4", "concurrency: 65", "debit.concurrency"),
        (
            "initialBackoffMs: 500",
            "initialBackoffMs: 1",
            "debit.initialBackoffMs",
        ),
        (
            "maxBackoffMs: 60000",
            "maxBackoffMs: 100",
            "debit.maxBackoffMs",
        ),
        ("flushSecs: 20", "flushSecs: 500", "debit.flushSecs"),
        ("enabled: true", "retries: 3", "budget.treasury"),
    ] {
        let text = base.replace(from, to);
        assert_ne!(text, base, "{from}");
        let errors = errors_of(&text);
        assert!(errors.contains(key), "{to}: {errors}");
    }
}

#[test]
fn treasury_takes_no_currency_and_no_credential() {
    // adam-treasury chooses the currency and runs in its headers mode: the keys of either are refused, not ignored.
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    for extra in [
        "    currency: EXA\n",
        "    audience: adam-treasury\n",
        "    idp:\n      baseUrl: http://idp.auth.svc.cluster.local:8100\n",
    ] {
        let text = base.replace(
            "    timeoutMs: 2000\n",
            &format!("    timeoutMs: 2000\n{extra}"),
        );
        assert_ne!(text, base);
        assert!(load(&text).is_err(), "{extra}");
    }
}

#[test]
fn each_surface_defaults_to_its_own_prefix_and_never_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let config = load(&text).expect("the example is valid");
    assert_eq!(config.surfaces.openai.as_str(), "/openai/v1");
    assert!(config.base_path.is_root());

    let moved = format!("{text}\nsurfaces: {{ openai: {{ basePath: /oai/v1 }} }}\n");
    assert_eq!(load(&moved).unwrap().surfaces.openai.as_str(), "/oai/v1");

    for bad in ["/", "oai", "/oai/"] {
        let refused = format!("{text}\nsurfaces: {{ openai: {{ basePath: '{bad}' }} }}\n");
        assert!(
            errors_of(&refused).contains("surfaces.openai.basePath"),
            "{bad}"
        );
    }
    assert_eq!(config.surfaces.anthropic.as_str(), "/anthropic/v1");
    let claude = format!("{text}\nsurfaces: {{ anthropic: {{ basePath: /claude/v1 }} }}\n");
    assert_eq!(
        load(&claude).unwrap().surfaces.anthropic.as_str(),
        "/claude/v1"
    );
    let same = format!("{text}\nsurfaces: {{ anthropic: {{ basePath: /openai/v1 }} }}\n");
    assert!(
        errors_of(&same).contains("surfaces.anthropic.basePath"),
        "two surfaces never share a prefix"
    );
    let unknown = format!("{text}\nsurfaces: {{ gemini: {{ basePath: /gemini/v1 }} }}\n");
    assert!(
        errors_of(&unknown).contains("gemini"),
        "a surface the gateway does not serve is refused"
    );
}

/// The example with `identity.signedAgents` turned on, its secret files in `dir`.
fn with_signed_agents(dir: &std::path::Path, section: &str) -> String {
    std::fs::write(dir.join("edge-redis-url"), "redis://127.0.0.1:6379/\n").unwrap();
    let section = section.replace("REDIS", &dir.join("edge-redis-url").display().to_string());
    example(dir).replace(
        "  clientHeader: x-edge-kind\n",
        &format!("  clientHeader: x-edge-kind\n{section}"),
    )
}

const SIGNED_AGENTS: &str = "  signedAgents:
    audience: gateway
    seal: { publicKeysHex: [\"c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0\"] }
    redis: { url: { file: REDIS } }
    prompt: { audience: \"https://api.example.invalid\" }
";

#[test]
fn signed_agents_are_off_by_default_and_read_with_the_edges_defaults() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&example(dir.path())).unwrap().signed_agents.is_none());
    let config = load(&with_signed_agents(dir.path(), SIGNED_AGENTS)).unwrap();
    let signed = config
        .signed_agents
        .as_ref()
        .expect("identity.signedAgents");
    assert_eq!(signed.audience, "gateway");
    assert_eq!(signed.redis_prefix, "edge:");
    assert_eq!(signed.seal.len(), 1);
    assert_eq!(signed.prompt_audience, "https://api.example.invalid");
    assert_eq!(signed.prompt_max_age_secs, 86_400, "24 hours by default");
    let printed = format!("{config:?}");
    assert!(!printed.contains("redis://127.0.0.1"), "{printed}");
}

/// `seal.refusePublicKeysHex` lists keys no record may carry, and a record's key can be a 65-byte P-256 key (the edge
/// reads the list as "any hex"): such a key loads, and an entry that is not hex is refused with its place named. The
/// sealing keys stay 32-byte Ed25519 keys.
#[test]
fn the_refuse_list_takes_any_hex_key_and_names_a_bad_entry() {
    let dir = tempfile::tempdir().unwrap();
    let p256 = format!("04{}", "ab".repeat(64));
    assert_eq!(p256.len(), 130);
    let with = |entries: &str| {
        SIGNED_AGENTS.replace(
            "] }\n    redis",
            &format!("], refusePublicKeysHex: [{entries}] }}\n    redis"),
        )
    };
    let section = with(&format!("\"{p256}\", \"{}\"", "cd".repeat(32)));
    assert_ne!(section, SIGNED_AGENTS);
    let config = load(&with_signed_agents(dir.path(), &section)).expect("a P-256 key loads");
    let signed = config
        .signed_agents
        .as_ref()
        .expect("identity.signedAgents");
    assert_eq!(signed.refused_keys.len(), 2);
    assert_eq!(signed.refused_keys[0].len(), 65);

    let errors = errors_of(&with_signed_agents(
        dir.path(),
        &with(&format!("\"{p256}\", \"not-hex\"")),
    ));
    assert!(
        errors.contains("identity.signedAgents.seal.refusePublicKeysHex[1]"),
        "{errors}"
    );
    assert!(errors.contains("expected hex"), "{errors}");
}

#[test]
fn signed_agents_are_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    for (from, to, key) in [
        (
            "audience: gateway",
            "audience: \"\"",
            "identity.signedAgents.audience",
        ),
        (
            "publicKeysHex: [\"c22b",
            "publicKeysHex: [\"zz",
            "identity.signedAgents.seal.publicKeysHex[0]",
        ),
        (
            "url: { file: REDIS }",
            "url: { env: EDGE_REDIS_URL }",
            "identity.signedAgents.redis.url",
        ),
        (
            "url: { file: REDIS }",
            "url: { file: REDIS }, keyPrefix: \"{bad}\"",
            "identity.signedAgents.redis.keyPrefix",
        ),
        (
            "audience: \"https://api.example.invalid\"",
            "audience: \"\"",
            "identity.signedAgents.prompt.audience",
        ),
        (
            "invalid\" }",
            "invalid\", maxAgeSecs: 0 }",
            "identity.signedAgents.prompt.maxAgeSecs",
        ),
        (
            "invalid\" }",
            "invalid\", maxAgeSecs: 604801 }",
            "identity.signedAgents.prompt.maxAgeSecs",
        ),
    ] {
        let section = SIGNED_AGENTS.replace(from, to);
        assert_ne!(section, SIGNED_AGENTS, "{from}");
        let errors = errors_of(&with_signed_agents(dir.path(), &section));
        assert!(errors.contains(key), "{key}: {errors}");
    }
}

#[test]
fn the_prompts_age_is_read_and_the_brokers_keys_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let section = SIGNED_AGENTS.replace("invalid\" }", "invalid\", maxAgeSecs: 3600 }");
    let config = load(&with_signed_agents(dir.path(), &section)).unwrap();
    assert_eq!(config.signed_agents.unwrap().prompt_max_age_secs, 3600);
    // The credential broker no longer says who pays: its key is refused, not ignored.
    let old = SIGNED_AGENTS.replace(
        "    prompt:",
        "    broker: { url: http://broker.internal:8081, token: { file: /x } }\n    prompt:",
    );
    let shown = errors_of(&with_signed_agents(dir.path(), &old));
    assert!(shown.starts_with("identity.signedAgents"), "{shown}");
    // And a file with the broker and no prompt is refused for the missing section.
    let only_old = SIGNED_AGENTS.replace(
        "    prompt: { audience: \"https://api.example.invalid\" }",
        "    broker: { url: http://broker.internal:8081, token: { file: /x } }",
    );
    assert_ne!(only_old, SIGNED_AGENTS);
    let shown = errors_of(&with_signed_agents(dir.path(), &only_old));
    assert!(shown.contains("signedAgents"), "{shown}");
}

/// The example with `limits` turned on, its Redis file in `dir`. The example's models include `example-model`.
fn with_limits(dir: &std::path::Path, section: &str) -> String {
    std::fs::write(dir.join("limits-redis-url"), "redis://127.0.0.1:6379/\n").unwrap();
    let section = section.replace("REDIS", &dir.join("limits-redis-url").display().to_string());
    format!("{}\n{section}", example(dir))
}

const LIMITS: &str = "limits:
  windowSecs: 30
  redis: { url: { file: REDIS } }
  default: { perAccount: 10 }
  models:
    example-model: { perAccount: 5, total: 50 }
    example-local-model: {}
";

#[test]
fn limits_are_off_when_absent_and_read_with_their_defaults() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&example(dir.path())).unwrap().limits.is_none());
    let config = load(&with_limits(dir.path(), LIMITS)).unwrap();
    let limits = config.limits.as_ref().expect("limits");
    assert_eq!(limits.window_secs, 30);
    assert_eq!(limits.redis_prefix, "llm:");
    assert_eq!(limits.default.unwrap().per_account, Some(10));
    assert_eq!(limits.models["example-model"].total, Some(50));
    assert_eq!(limits.models["example-local-model"].per_account, None);
    let bare = LIMITS.replace("  windowSecs: 30\n", "");
    let config = load(&with_limits(dir.path(), &bare)).unwrap();
    assert_eq!(config.limits.unwrap().window_secs, 60);
    let printed = format!(
        "{config:?}",
        config = load(&with_limits(dir.path(), LIMITS)).unwrap()
    );
    assert!(!printed.contains("redis://127.0.0.1"), "{printed}");
}

#[test]
fn limits_are_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    for (from, to, key) in [
        ("windowSecs: 30", "windowSecs: 0", "limits.windowSecs"),
        ("windowSecs: 30", "windowSecs: 86401", "limits.windowSecs"),
        (
            "default: { perAccount: 10 }",
            "default: { perAccount: 0 }",
            "limits.default.perAccount",
        ),
        (
            "default: { perAccount: 10 }",
            "default: { total: 0 }",
            "limits.default.total",
        ),
        (
            "default: { perAccount: 10 }",
            "default: {}",
            "limits.default",
        ),
        (
            "perAccount: 5, total: 50",
            "perAccount: 0, total: 50",
            "limits.models.example-model.perAccount",
        ),
        (
            "perAccount: 5, total: 50",
            "perAccount: 60, total: 50",
            "limits.models.example-model",
        ),
        (
            "example-local-model: {}",
            "no-such-model: { total: 1 }",
            "limits.models.no-such-model",
        ),
        (
            "url: { file: REDIS }",
            "url: { env: LIMITS_REDIS }",
            "limits.redis.url",
        ),
        (
            "url: { file: REDIS }",
            "url: { file: REDIS }, keyPrefix: \"{x}\"",
            "limits.redis.keyPrefix",
        ),
        (
            "url: { file: REDIS }",
            "url: { file: REDIS }, timeoutMs: 0",
            "limits.redis.timeoutMs",
        ),
    ] {
        let section = LIMITS.replace(from, to);
        assert_ne!(section, LIMITS, "{from}");
        let errors = errors_of(&with_limits(dir.path(), &section));
        assert!(errors.contains(key), "{key}: {errors}");
    }
    // A section with only `redis` is the in-flight cap alone while the budget enforces; it limits no model.
    let nothing = "limits:\n  redis: { url: { file: REDIS } }\n";
    let cap_only = load(&with_limits(dir.path(), nothing)).expect("the cap alone loads");
    assert_eq!(cap_only.max_in_flight, Some(4));
    // With the budget off it counts nothing and is refused, as is a limit nobody asked for.
    let off = with_limits(dir.path(), nothing).replace("mode: enforce", "mode: off");
    assert!(
        errors_of(&off).contains("limits nothing"),
        "{}",
        errors_of(&off)
    );
    let unknown = LIMITS.replace("windowSecs: 30", "windowSecs: 30\n  perMinute: 3");
    let shown = errors_of(&with_limits(dir.path(), &unknown));
    assert!(shown.starts_with("limits"), "{shown}");
    let missing = "limits:\n  default: { total: 1 }\n";
    assert!(errors_of(&with_limits(dir.path(), missing)).starts_with("limits"));
}

#[test]
fn a_provider_declares_the_optional_endpoints_it_implements_and_an_unknown_one_is_refused() {
    use adam_gateway::provider::ResponsesEndpoint;
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let declared = text.replacen(
        "    # supports: [compact]\n",
        "    supports: [compact, input_tokens]\n",
        1,
    );
    assert_ne!(declared, text);
    let config = load(&declared).expect("valid");
    assert_eq!(
        config.providers[0].supports,
        [ResponsesEndpoint::Compact, ResponsesEndpoint::InputTokens]
    );
    let unknown = text.replacen(
        "    # supports: [compact]\n",
        "    supports: [retrieve]\n",
        1,
    );
    assert!(load(&unknown).is_err());
}

/// `keepsResponses` is `true` unless the file says otherwise, and only a `responses` upstream may say it.
#[test]
fn a_responses_provider_may_say_it_keeps_no_response_and_only_it() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let config = load(&text).expect("the example is valid");
    assert!(config.providers.iter().all(|p| p.keeps_responses));
    let none = text.replacen(
        "    # keepsResponses: false\n",
        "    keepsResponses: false\n",
        1,
    );
    assert_ne!(none, text);
    let config = load(&none).expect("valid");
    assert!(!config.providers[0].keeps_responses);
    assert!(config.providers[1..].iter().all(|p| p.keeps_responses));
    let translated = text.replacen(
        "    upstreamWire: fireworks\n",
        "    upstreamWire: fireworks\n    keepsResponses: false\n",
        1,
    );
    assert_ne!(translated, text);
    let shown = errors_of(&translated);
    assert!(shown.contains("keepsResponses"), "{shown}");
}

#[test]
fn the_count_tokenizer_is_read_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let config = load(&text).expect("the example is valid");
    assert_eq!(
        config.models[0].extras.count_tokenizer,
        Some(adam_gateway::catalogue::CountTokenizer::O200kBase)
    );
    assert!(config.providers[0].supports.is_empty());
    // A tokenizer the gateway does not carry is refused.
    assert!(
        load(&text.replace("countTokenizer: o200k_base", "countTokenizer: p50k_base")).is_err()
    );
}

/// The example with `responses` turned on, its Redis file in `dir`.
fn with_responses(dir: &std::path::Path, section: &str) -> String {
    std::fs::write(dir.join("responses-redis-url"), "redis://127.0.0.1:6379/\n").unwrap();
    let section = section.replace(
        "REDIS",
        &dir.join("responses-redis-url").display().to_string(),
    );
    format!("{}\n{section}", example(dir))
}

#[test]
fn the_response_store_is_off_when_absent_and_read_with_its_defaults() {
    use adam_gateway::config::ResponseStoreSettings;
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&example(dir.path())).unwrap().responses.is_none());

    let redis = "responses:\n  store: { redis: { url: { file: REDIS } } }\n";
    let config = load(&with_responses(dir.path(), redis)).unwrap();
    let responses = config.responses.as_ref().expect("responses");
    assert_eq!(responses.retention.as_secs(), 30 * 86_400);
    match &responses.store {
        ResponseStoreSettings::Redis {
            prefix,
            cluster,
            timeout,
            ..
        } => {
            assert_eq!(prefix, "gw:responses:");
            assert!(!cluster);
            assert_eq!(timeout.as_millis(), 150);
        }
        other @ ResponseStoreSettings::Memory => panic!("{other:?}"),
    }
    let printed = format!("{config:?}");
    assert!(!printed.contains("redis://127.0.0.1"), "{printed}");

    let full = "responses:\n  retention: 12h\n  store:\n    redis: { url: { file: REDIS }, mode: cluster, keyPrefix: 'x:', timeoutMs: 300 }\n";
    let config = load(&with_responses(dir.path(), full)).unwrap();
    let responses = config.responses.unwrap();
    assert_eq!(responses.retention.as_secs(), 12 * 3_600);
    assert!(matches!(
        responses.store,
        ResponseStoreSettings::Redis { cluster: true, ref prefix, .. } if prefix == "x:"
    ));

    let memory = "responses:\n  store: { memory: {} }\n";
    let config = load(&with_responses(dir.path(), memory)).unwrap();
    assert!(matches!(
        config.responses.unwrap().store,
        ResponseStoreSettings::Memory
    ));
}

#[test]
fn the_response_store_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let redis = "responses:\n  retention: 30d\n  store: { redis: { url: { file: REDIS } } }\n";
    for (from, to, key) in [
        (
            "url: { file: REDIS }",
            "url: { env: RESPONSES_REDIS }",
            "responses.store.redis.url",
        ),
        (
            "url: { file: REDIS }",
            "url: { file: REDIS }, keyPrefix: '{x}'",
            "responses.store.redis.keyPrefix",
        ),
        (
            "url: { file: REDIS }",
            "url: { file: REDIS }, timeoutMs: 0",
            "responses.store.redis.timeoutMs",
        ),
        ("retention: 30d", "retention: 30", "responses"),
        ("retention: 30d", "retention: 30w", "responses.retention"),
        ("retention: 30d", "retention: 0d", "responses.retention"),
        (
            "retention: 30d",
            "retention: 30 days",
            "responses.retention",
        ),
        ("retention: 30d", "retention: 4000d", "responses.retention"),
        (
            "retention: 30d",
            "retention: 30d\n  unknown: 1",
            "responses",
        ),
        (
            "store: { redis: { url: { file: REDIS } } }",
            "store: { memory: {}, redis: { url: { file: REDIS } } }",
            "responses.store",
        ),
        (
            "store: { redis: { url: { file: REDIS } } }",
            "store: {}",
            "responses.store",
        ),
        (
            "store: { redis: { url: { file: REDIS } } }",
            "store: { memory: { size: 1 } }",
            "responses",
        ),
    ] {
        let text = with_responses(dir.path(), &redis.replace(from, to));
        assert_ne!(redis, redis.replace(from, to));
        assert!(errors_of(&text).contains(key), "{to}: {}", errors_of(&text));
    }
    // A retention with no store has nothing to apply to.
    let lonely = with_responses(dir.path(), "responses:\n  retention: 30d\n");
    assert!(errors_of(&lonely).contains("responses.retention"));
}

#[test]
fn the_websocket_limits_have_defaults_and_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let config = load(&text).expect("the example is valid");
    assert_eq!(
        config.websocket.idle_timeout,
        std::time::Duration::from_secs(300)
    );
    assert_eq!(config.websocket.max_message_bytes, 32 << 20);
    assert_eq!(
        config.websocket.max_lifetime,
        std::time::Duration::from_secs(3600)
    );

    let set = format!(
        "{text}\nresponses: {{ websocket: {{ idleTimeout: 90s, maxMessageBytes: 1048576 }} }}\n"
    );
    let config = load(&set).unwrap();
    assert_eq!(
        config.websocket.idle_timeout,
        std::time::Duration::from_secs(90)
    );
    assert_eq!(config.websocket.max_message_bytes, 1 << 20);
    let minutes = format!("{text}\nresponses: {{ websocket: {{ idleTimeout: 2m }} }}\n");
    assert_eq!(
        load(&minutes).unwrap().websocket.idle_timeout,
        std::time::Duration::from_secs(120)
    );

    for (bad, key) in [
        ("idleTimeout: 0s", "responses.websocket.idleTimeout"),
        ("idleTimeout: 2h", "responses.websocket.idleTimeout"),
        ("idleTimeout: 5", "responses.websocket.idleTimeout"),
        ("idleTimeout: soon", "responses.websocket.idleTimeout"),
        ("maxMessageBytes: 10", "responses.websocket.maxMessageBytes"),
        (
            "maxMessageBytes: 999999999999",
            "responses.websocket.maxMessageBytes",
        ),
    ] {
        let refused = format!("{text}\nresponses: {{ websocket: {{ {bad} }} }}\n");
        assert!(errors_of(&refused).contains(key), "{bad}");
    }
    // A key that does not exist is refused, not ignored.
    let unknown = format!("{text}\nresponses: {{ websocket: {{ maxLifetime: 5m }} }}\n");
    assert!(load(&unknown).is_err());
}

#[test]
fn the_background_settings_have_defaults_and_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let text = example(dir.path());
    let config = load(&text).expect("the example is valid");
    assert_eq!(config.background.max_running, 64);
    assert_eq!(
        config.background.stale_after,
        std::time::Duration::from_secs(30)
    );
    assert_eq!(config.background.max_events, 5000);
    assert_eq!(
        config.background.drain_on_stop,
        std::time::Duration::from_secs(5)
    );

    let set = format!(
        "{text}\nresponses: {{ background: {{ maxRunning: 3, staleAfter: 90s, maxEvents: 200, drainOnStop: 0s }} }}\n"
    );
    let config = load(&set).unwrap();
    assert_eq!(config.background.max_running, 3);
    assert_eq!(
        config.background.stale_after,
        std::time::Duration::from_secs(90)
    );
    assert_eq!(config.background.max_events, 200);
    assert_eq!(config.background.drain_on_stop, std::time::Duration::ZERO);

    for (bad, key) in [
        ("maxRunning: 0", "responses.background.maxRunning"),
        ("maxRunning: 100000", "responses.background.maxRunning"),
        ("staleAfter: 1s", "responses.background.staleAfter"),
        ("staleAfter: 2h", "responses.background.staleAfter"),
        ("staleAfter: 30", "responses.background.staleAfter"),
        ("maxEvents: 3", "responses.background.maxEvents"),
        ("maxEvents: 99999999", "responses.background.maxEvents"),
        ("drainOnStop: 11m", "responses.background.drainOnStop"),
        ("drainOnStop: 5", "responses.background.drainOnStop"),
    ] {
        let refused = format!("{text}\nresponses: {{ background: {{ {bad} }} }}\n");
        assert!(errors_of(&refused).contains(key), "{bad}");
    }
    let unknown = format!("{text}\nresponses: {{ background: {{ workers: 5 }} }}\n");
    assert!(load(&unknown).is_err());
}

#[test]
fn a_model_with_upstreams_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let shared = "      - { provider: anthropic, providerModel: example-model-a, weight: 50 }\n      - { provider: gemini, providerModel: example-model-b, weight: 30 }\n      - { provider: deepinfra, providerModel: example-org/example-model, weight: 20 }\n";
    assert!(base.contains(shared));
    let with = |upstreams: &str| base.replace(shared, upstreams);

    let sum = errors_of(&with(
        "      - { provider: anthropic, providerModel: a, weight: 50 }\n      - { provider: gemini, providerModel: b, weight: 40 }\n",
    ));
    assert!(
        sum.contains("models[3].upstreams") && sum.contains("sum to 90, not 100"),
        "{sum}"
    );

    let zero = errors_of(&with(
        "      - { provider: anthropic, providerModel: a, weight: 100 }\n      - { provider: gemini, providerModel: b, weight: 0 }\n",
    ));
    assert!(zero.contains("models[3].upstreams[1].weight"), "{zero}");

    // One provider serves two of its models: allowed, each its own share.
    let config = load(&with(
        "      - { provider: anthropic, providerModel: a, weight: 50 }\n      - { provider: anthropic, providerModel: b, weight: 30 }\n      - { provider: deepinfra, providerModel: a, weight: 20 }\n",
    ))
    .expect("one provider with two of its models loads");
    let shared = &config.upstreams["example-shared-model"];
    assert_eq!(
        shared
            .iter()
            .map(|u| (u.provider.as_str(), u.provider_model.as_str(), u.weight))
            .collect::<Vec<_>>(),
        [
            ("anthropic", "a", 50),
            ("anthropic", "b", 30),
            ("deepinfra", "a", 20)
        ]
    );

    // The same provider and model twice is a mistake: the weights belong together.
    let twice = errors_of(&with(
        "      - { provider: anthropic, providerModel: a, weight: 50 }\n      - { provider: anthropic, providerModel: a, weight: 50 }\n",
    ));
    assert!(
        twice.contains("models[3].upstreams[1].providerModel") && twice.contains("second time"),
        "{twice}"
    );

    let ghost = errors_of(&with(
        "      - { provider: ghost, providerModel: a, weight: 100 }\n",
    ));
    assert!(
        ghost.contains("models[3].upstreams[0].provider") && ghost.contains("no provider"),
        "{ghost}"
    );

    // Both forms at once, or neither, is refused.
    let both = errors_of(&base.replace(
        "    name: Example Shared Model\n",
        "    name: Example Shared Model\n    provider: deepinfra\n",
    ));
    assert!(
        both.contains("models[3]") && both.contains("not both"),
        "{both}"
    );
    let neither = errors_of(&base.replace(
        "    provider: llama\n    providerModel: example-local-vision-model\n",
        "",
    ));
    assert!(
        neither.contains("models[2]") && neither.contains("or `upstreams`"),
        "{neither}"
    );
}

/// The example with an Amazon Bedrock provider at `base_url`, `section` (YAML lines) below its `genaiName`, and its key
/// file in `dir`. The provider is `providers[5]`.
fn with_bedrock(dir: &std::path::Path, base_url: &str, section: &str) -> String {
    std::fs::create_dir_all(dir.join("provider-bedrock")).unwrap();
    std::fs::write(dir.join("provider-bedrock/apiKey"), "bedrock-api-key\n").unwrap();
    example(dir).replacen(
        "  # A llama.cpp server,",
        &format!(
            "  - id: bedrock\n    baseUrl: {base_url}\n    wires: [responses]\n    upstreamWire: anthropic_bedrock\n    apiKey: {{ file: {}/provider-bedrock/apiKey }}\n    genaiName: aws.bedrock\n{section}  # A llama.cpp server,",
            dir.display()
        ),
        1,
    )
}

const BEDROCK_URL: &str = "https://bedrock-runtime.eu-central-1.amazonaws.com";

#[test]
fn a_bedrock_provider_is_read_with_its_defaults_and_its_key_is_never_printed() {
    use adam_gateway::provider::UpstreamWire;
    let dir = tempfile::tempdir().unwrap();
    let config = load(&with_bedrock(
        dir.path(),
        BEDROCK_URL,
        "    bedrock: { region: eu-central-1 }\n",
    ))
    .expect("valid");
    let bedrock = &config.providers[5];
    assert_eq!(bedrock.id, "bedrock");
    assert_eq!(bedrock.upstream_wire, UpstreamWire::AnthropicBedrock);
    assert_eq!(bedrock.genai_name, "aws.bedrock");
    assert_eq!(bedrock.bedrock.region, "eu-central-1");
    assert_eq!(bedrock.bedrock.anthropic_version, "bedrock-2023-05-31");
    assert_eq!(bedrock.bedrock.default_max_tokens, 8192);
    assert_eq!(bedrock.key.as_ref().unwrap().expose(), "bedrock-api-key");
    assert!(!format!("{config:?}").contains("bedrock-api-key"));

    let set = load(&with_bedrock(
        dir.path(),
        BEDROCK_URL,
        "    bedrock:\n      region: eu-central-1\n      anthropicVersion: \"2026-10-21\"\n      defaultMaxTokens: 1024\n      thinking: adaptive\n",
    ))
    .expect("valid");
    let bedrock = &set.providers[5];
    assert_eq!(bedrock.bedrock.anthropic_version, "2026-10-21");
    assert_eq!(bedrock.bedrock.default_max_tokens, 1024);
    assert_eq!(
        bedrock.bedrock.thinking,
        adam_gateway::anthropic::Thinking::Adaptive
    );
    // A host that is not AWS's (a stub, a proxy) is the operator's choice.
    assert!(
        load(&with_bedrock(
            dir.path(),
            "https://bedrock.example.invalid",
            "    bedrock: { region: eu-central-1 }\n"
        ))
        .is_ok()
    );
}

#[test]
fn the_bedrock_section_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        // Missing on the Bedrock wire.
        ("", "providers[5].bedrock"),
        // Not a region, or not the region the host names.
        (
            "    bedrock: { region: Frankfurt }\n",
            "providers[5].bedrock.region",
        ),
        (
            "    bedrock: { region: us-east-1 }\n",
            "providers[5].baseUrl",
        ),
        (
            "    bedrock: { region: eu-central-1, defaultMaxTokens: 0 }\n",
            "providers[5].bedrock.defaultMaxTokens",
        ),
        (
            "    bedrock: { region: eu-central-1, anthropicVersion: \" \" }\n",
            "providers[5].bedrock.anthropicVersion",
        ),
        // A WebSocket is refused as on every translated wire.
        (
            "    bedrock: { region: eu-central-1 }\n    transport: websocket\n",
            "providers[5].transport",
        ),
    ];
    for (section, key) in cases {
        let errors = errors_of(&with_bedrock(dir.path(), BEDROCK_URL, section));
        assert!(errors.contains(key), "{key}: {errors}");
        assert!(!errors.contains("bedrock-api-key"), "{errors}");
    }
    // An unknown key in the section is refused: there is no access key pair to set.
    assert!(
        load(&with_bedrock(
            dir.path(),
            BEDROCK_URL,
            "    bedrock: { region: eu-central-1, accessKeyId: x }\n"
        ))
        .is_err()
    );
    // The section on another wire is refused.
    let text = example(dir.path()).replacen(
        "    gemini:\n      thinking: default\n",
        "    gemini:\n      thinking: default\n    bedrock: { region: us-east-1 }\n",
        1,
    );
    let errors = errors_of(&text);
    assert!(errors.contains("providers[4].bedrock"), "{errors}");
}

/// A Google service account key made up for the test: a fresh RSA key in the JSON file Google issues.
fn service_account_key() -> String {
    use aws_lc_rs::encoding::AsDer as _;
    use base64::Engine as _;
    let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
    let der: aws_lc_rs::encoding::Pkcs8V1Der<'static> = pair.as_der().unwrap();
    let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
    serde_json::json!({
        "type": "service_account",
        "project_id": "example-project",
        "private_key_id": "test-key-1",
        "private_key": format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n"),
        "client_email": "gateway@example-project.iam.gserviceaccount.com",
        "token_uri": "https://oauth2.googleapis.com/token",
    })
    .to_string()
}

/// The example with its commented Vertex AI provider turned on (`providers[5]`), and a key file where it reads one.
fn vertex_example(dir: &std::path::Path) -> String {
    let text = example(dir);
    std::fs::create_dir_all(dir.join("provider-vertex")).unwrap();
    std::fs::write(
        dir.join("provider-vertex/serviceAccount.json"),
        service_account_key(),
    )
    .unwrap();
    let start = text
        .find("  # - id: vertex-anthropic\n")
        .expect("the Vertex example");
    let end = start + text[start..].find("  # A llama.cpp server").unwrap();
    format!(
        "{}{}{}",
        &text[..start],
        text[start..end].replace("  # ", "  "),
        &text[end..]
    )
}

#[test]
fn the_commented_vertex_example_loads_with_a_service_account_key() {
    use adam_gateway::provider::UpstreamWire;
    let dir = tempfile::tempdir().unwrap();
    let config = load(&vertex_example(dir.path())).expect("the Vertex example is valid");
    let vertex = &config.providers[5];
    assert_eq!(vertex.id, "vertex-anthropic");
    assert_eq!(vertex.upstream_wire, UpstreamWire::AnthropicVertex);
    // No `baseUrl`: the host of the region.
    assert_eq!(vertex.base_url, "https://aiplatform.googleapis.com/v1");
    assert_eq!(vertex.genai_name, "gcp.vertex_ai");
    assert!(vertex.key.is_none());
    assert_eq!(vertex.anthropic.default_max_tokens, 8192);
    let resolved = vertex.vertex.as_ref().expect("the Vertex settings");
    assert_eq!(resolved.settings.project, "example-project");
    assert_eq!(resolved.settings.region, "global");
    assert_eq!(resolved.settings.anthropic_version, "vertex-2023-10-16");
    assert_eq!(
        resolved.account.client_email(),
        "gateway@example-project.iam.gserviceaccount.com"
    );
    // The other providers have none, and nothing printed carries the key.
    assert!(config.providers[3].vertex.is_none());
    let printed = format!("{config:?}");
    assert!(!printed.contains("PRIVATE KEY"), "{printed}");

    // A region's own host, and a `baseUrl` that overrides it.
    let regional =
        vertex_example(dir.path()).replace("      region: global\n", "      region: us-east5\n");
    assert_eq!(
        load(&regional).unwrap().providers[5].base_url,
        "https://us-east5-aiplatform.googleapis.com/v1"
    );
    let custom = vertex_example(dir.path()).replace(
        "    upstreamWire: anthropic_vertex\n",
        "    upstreamWire: anthropic_vertex\n    baseUrl: http://127.0.0.1:9/v1\n",
    );
    assert_eq!(
        load(&custom).unwrap().providers[5].base_url,
        "http://127.0.0.1:9/v1"
    );
}

#[test]
fn a_vertex_provider_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = vertex_example(dir.path());
    let refused = |from: &str, to: &str, key: &str| {
        let text = base.replacen(from, to, 1);
        assert_ne!(text, base, "{from}");
        let errors = errors_of(&text);
        assert!(errors.contains(key), "{key}: {errors}");
        errors
    };
    let errors = refused(
        "      project: example-project\n",
        "      project: Bad/Project-Name\n",
        "providers[5].vertex.project",
    );
    assert!(!errors.contains("Bad/Project-Name"), "{errors}");
    refused(
        "      region: global\n",
        "      region: us east5\n",
        "providers[5].vertex.region",
    );
    refused(
        "      anthropicVersion: vertex-2023-10-16\n",
        "      anthropicVersion: \"\"\n",
        "providers[5].vertex.anthropicVersion",
    );
    refused(
        "    upstreamWire: anthropic_vertex\n",
        "    upstreamWire: anthropic_vertex\n    apiKey: { file: /dev/null }\n",
        "providers[5].apiKey",
    );
    refused(
        "      defaultMaxTokens: 8192\n  # A llama",
        "      defaultMaxTokens: 8192\n      version: \"2026-10-21\"\n  # A llama",
        "providers[5].anthropic.version",
    );
    refused(
        "      defaultMaxTokens: 8192\n  # A llama",
        "      defaultMaxTokens: 8192\n      auth: bearer\n  # A llama",
        "providers[5].anthropic.auth",
    );
    refused(
        &format!(
            "      credentials: {{ file: {}/provider-vertex/serviceAccount.json }}\n",
            dir.path().display()
        ),
        "      credentials: { env: VERTEX_KEY }\n",
        "providers[5].vertex.credentials",
    );
    // A `vertex` section on another wire, and an `anthropic_vertex` provider without one.
    refused(
        "    gemini:\n      thinking: default\n",
        "    gemini:\n      thinking: default\n    vertex: { project: example-project, region: global, credentials: { file: /dev/null } }\n",
        "providers[4].vertex",
    );
    let start = base.find("    vertex:\n").unwrap();
    let end = start + base[start..].find("    anthropic:\n").unwrap();
    let errors = errors_of(&format!("{}{}", &base[..start], &base[end..]));
    assert!(
        errors.contains("providers[5].vertex") && errors.contains("needs a `vertex` section"),
        "{errors}"
    );
    // Every other wire still needs its `baseUrl`.
    refused(
        "    baseUrl: https://api.deepinfra.com/v1/openai\n",
        "",
        "providers[0].baseUrl",
    );
}

#[test]
fn a_credentials_file_that_is_not_a_service_account_key_is_refused_without_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let text = vertex_example(dir.path());
    let path = dir.path().join("provider-vertex/serviceAccount.json");
    std::fs::write(
        &path,
        r#"{"type": "service_account", "client_email": "a@b", "private_key": "sk-must-never-be-printed-7"}"#,
    )
    .unwrap();
    let errors = errors_of(&text);
    assert!(
        errors.contains("providers[5].vertex.credentials"),
        "{errors}"
    );
    assert!(errors.contains("serviceAccount.json"), "{errors}");
    assert!(errors.contains("PKCS#8"), "{errors}");
    assert!(!errors.contains("sk-must-never-be-printed-7"), "{errors}");
    std::fs::remove_file(&path).unwrap();
    let errors = errors_of(&text);
    assert!(
        errors.contains("providers[5].vertex.credentials")
            && errors.contains("serviceAccount.json"),
        "{errors}"
    );
}

/// The example with the debit's `outbox` section set to `outbox` (inserted under `flushSecs`), and `responses`.
fn with_outbox(dir: &std::path::Path, outbox: &str, responses: &str) -> String {
    let text = with_responses(dir, responses);
    let at = "      flushSecs: 20              # how long a stop waits for the queue to empty (0 to 120)\n";
    assert!(text.contains(at), "the example's debit section moved");
    text.replace(at, &format!("{at}      outbox: {outbox}\n"))
}

#[test]
fn the_debit_outbox_is_on_with_the_response_stores_redis_and_off_without_it() {
    use adam_gateway::debit_outbox::OutboxSettings;
    let dir = tempfile::tempdir().unwrap();
    let redis = "responses:\n  store: { redis: { url: { file: REDIS } } }\n";
    // No Redis store: no outbox, and the file still loads.
    let treasury = load(&example(dir.path())).unwrap().treasury.unwrap();
    assert!(treasury.debit.is_some() && treasury.outbox.is_none());
    let memory = "responses:\n  store: { memory: {} }\n";
    let treasury = load(&with_responses(dir.path(), memory))
        .unwrap()
        .treasury
        .unwrap();
    assert!(treasury.outbox.is_none());
    // The store's Redis: on, with the defaults (7 days, `gw:debits:`).
    let treasury = load(&with_responses(dir.path(), redis))
        .unwrap()
        .treasury
        .unwrap();
    assert_eq!(treasury.outbox, Some(OutboxSettings::default()));
    assert_eq!(OutboxSettings::default().park.as_secs(), 7 * 86_400);
    assert_eq!(OutboxSettings::default().prefix, "gw:debits:");
    // Its keys, and its switch.
    let set = with_outbox(
        dir.path(),
        "{ parkDays: 3, keyPrefix: 'llm:debits:' }",
        redis,
    );
    let outbox = load(&set).unwrap().treasury.unwrap().outbox.unwrap();
    assert_eq!(outbox.park.as_secs(), 3 * 86_400);
    assert_eq!(outbox.prefix, "llm:debits:");
    let off = with_outbox(dir.path(), "{ enabled: false }", redis);
    assert!(load(&off).unwrap().treasury.unwrap().outbox.is_none());
    // The debit off is no outbox either.
    let debit_off = with_responses(dir.path(), redis).replace("enabled: true", "enabled: false");
    assert!(load(&debit_off).unwrap().treasury.unwrap().outbox.is_none());
}

#[test]
fn the_debit_outbox_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let redis = "responses:\n  store: { redis: { url: { file: REDIS } } }\n";
    for (outbox, responses, key) in [
        ("{ parkDays: 0 }", redis, "debit.outbox.parkDays"),
        ("{ parkDays: 91 }", redis, "debit.outbox.parkDays"),
        (
            "{ keyPrefix: '{debits}:' }",
            redis,
            "debit.outbox.keyPrefix",
        ),
        ("{ keyPrefix: '' }", redis, "debit.outbox.keyPrefix"),
        // It may not reach the store's keys, nor the store its own.
        (
            "{ keyPrefix: 'gw:responses:debits:' }",
            redis,
            "debit.outbox.keyPrefix",
        ),
        ("{ keyPrefix: 'gw:' }", redis, "debit.outbox.keyPrefix"),
        ("{ retries: 3 }", redis, "budget.treasury"),
        // Asked for, with no Redis to live in.
        (
            "{ parkDays: 7 }",
            "responses:\n  store: { memory: {} }\n",
            "budget.treasury.debit.outbox",
        ),
    ] {
        let text = with_outbox(dir.path(), outbox, responses);
        let errors = errors_of(&text);
        assert!(errors.contains(key), "{outbox}: {errors}");
    }
    // Off, it needs no Redis.
    let off = with_outbox(
        dir.path(),
        "{ enabled: false }",
        "responses:\n  store: { memory: {} }\n",
    );
    assert!(load(&off).is_ok());
}

#[test]
fn the_in_flight_cap_is_four_with_limits_and_off_without_them() {
    let dir = tempfile::tempdir().unwrap();
    // Without `limits` there is no Redis to count in: the cap is off.
    assert_eq!(load(&example(dir.path())).unwrap().max_in_flight, None);
    // With `limits`, it is on at its default.
    let config = load(&with_limits(dir.path(), LIMITS)).unwrap();
    assert_eq!(config.max_in_flight, Some(4));
    // A value of the file's own.
    let set = with_limits(dir.path(), LIMITS).replace(
        "budget:\n  mode: enforce\n",
        "budget:\n  mode: enforce\n  maxInFlight: 8\n",
    );
    assert_ne!(set, with_limits(dir.path(), LIMITS));
    assert_eq!(load(&set).unwrap().max_in_flight, Some(8));
    // A developer's machine with the budget off counts nothing.
    let local = without_treasury(&with_limits(dir.path(), LIMITS))
        .replace("mode: enforce", "mode: off")
        .replace("identity:\n  mode: edge", "identity:\n  mode: open");
    assert_eq!(load(&local).unwrap().max_in_flight, None);
}

#[test]
fn the_in_flight_cap_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let with = |value: &str, text: &str| {
        text.replace(
            "budget:\n  mode: enforce\n",
            &format!("budget:\n  mode: enforce\n  maxInFlight: {value}\n"),
        )
    };
    let limited = with_limits(dir.path(), LIMITS);
    for value in ["0", "1001"] {
        let errors = errors_of(&with(value, &limited));
        assert!(
            errors.contains("budget.maxInFlight") && errors.contains("1 to 1000"),
            "{value}: {errors}"
        );
    }
    assert!(load(&with("1", &limited)).is_ok());
    assert!(load(&with("1000", &limited)).is_ok());
    // Set without `limits`: it would count nowhere, so the file does not load.
    let errors = errors_of(&with("4", &example(dir.path())));
    assert!(
        errors.contains("budget.maxInFlight") && errors.contains("limits"),
        "{errors}"
    );
    // Set with the budget off: it would count nothing.
    let off = without_treasury(&with("4", &limited))
        .replace("mode: enforce", "mode: off")
        .replace("identity:\n  mode: edge", "identity:\n  mode: open");
    let errors = errors_of(&off);
    assert!(
        errors.contains("budget.maxInFlight") && errors.contains("mode: off"),
        "{errors}"
    );
}

#[test]
fn a_providers_cap_is_checked_and_read_with_its_default_wait() {
    let dir = tempfile::tempdir().unwrap();
    let limited = with_limits(dir.path(), LIMITS);
    let with = |text: &str, lines: &str| {
        text.replace(
            "    # maxConcurrent: 3\n    # busyRetryAfterSecs: 5\n",
            lines,
        )
    };
    let llama = |config: &Config| {
        config
            .providers
            .iter()
            .find(|p| p.id == "llama")
            .unwrap()
            .clone()
    };
    // Absent: no cap, and the default wait is there for nobody.
    let none = llama(&load(&limited).unwrap());
    assert_eq!(none.max_concurrent, None);
    // Set: read, with the default wait of 5 seconds, or the file's own.
    let set = with(&limited, "    maxConcurrent: 3\n");
    assert_ne!(set, limited);
    let set = llama(&load(&set).unwrap());
    assert_eq!(
        (set.max_concurrent, set.busy_retry_after_secs),
        (Some(3), 5)
    );
    let set = llama(
        &load(&with(
            &limited,
            "    maxConcurrent: 3\n    busyRetryAfterSecs: 9\n",
        ))
        .unwrap(),
    );
    assert_eq!(set.busy_retry_after_secs, 9);
    // Refused: out of range, a wait of nothing, a wait with no cap, and a cap with no Redis to count in.
    for value in ["0", "10001"] {
        let errors = errors_of(&with(&limited, &format!("    maxConcurrent: {value}\n")));
        assert!(
            errors.contains("maxConcurrent") && errors.contains("1 to 10000"),
            "{value}: {errors}"
        );
    }
    let errors = errors_of(&with(
        &limited,
        "    maxConcurrent: 3\n    busyRetryAfterSecs: 0\n",
    ));
    assert!(errors.contains("busyRetryAfterSecs"), "{errors}");
    let errors = errors_of(&with(&limited, "    busyRetryAfterSecs: 5\n"));
    assert!(
        errors.contains("busyRetryAfterSecs") && errors.contains("maxConcurrent"),
        "{errors}"
    );
    let errors = errors_of(&with(&example(dir.path()), "    maxConcurrent: 3\n"));
    assert!(
        errors.contains("maxConcurrent") && errors.contains("limits"),
        "{errors}"
    );
}

/// `reconcile` (ADR-AG-0008): the serving process ignores it, the job resolves only its own secrets.
#[test]
fn the_reconcile_section_is_checked_and_the_job_reads_no_provider_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    // The serving file loads with the section in it.
    load(&base).unwrap();
    let run = |text: &str| {
        load_str::<FileConfig>("test.yaml", text, &ProcessResolver)
            .and_then(|loaded| Config::reconcile_from_file(&loaded))
            .map(|_| ())
            .map_err(|errors| {
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
    };
    // No provider key file exists in an empty directory, and the only errors are the S3 credential's (not in the test's
    // environment): the providers' keys are not asked for.
    let empty = EXAMPLE.to_owned();
    let errors = run(&empty).unwrap_err();
    assert!(errors.contains("reconcile.s3.accessKeyId"), "{errors}");
    assert!(!errors.contains("providers"), "{errors}");
    // The look-back must be below the intake window, which is a setting with its own default of 7.
    for lookback in ["7", "9"] {
        let text = base.replace("lookbackDays: 3 ", &format!("lookbackDays: {lookback} "));
        let errors = errors_of(&text);
        assert!(errors.contains("reconcile.lookbackDays"), "{errors}");
    }
    let text = base.replace("intakeWindowDays: 7 ", "intakeWindowDays: 3 ");
    assert!(errors_of(&text).contains("reconcile.lookbackDays"));
    let text = base.replace("settleMinutes: 120 ", "settleMinutes: 4320 ");
    assert!(errors_of(&text).contains("reconcile.settleMinutes"));
    // The job sends debits, so it needs the debit on.
    let text = base.replace(
        "enabled: true              # false turns it off",
        "enabled: false              # false turns it off",
    );
    let errors = run(&text).unwrap_err();
    assert!(errors.contains("budget.treasury.debit"), "{errors}");
    // The S3 settings are checked.
    let text = base.replace("partitionFormat: \"year", "partitionFormat: \"%Q/year");
    assert!(errors_of(&text).contains("reconcile.s3.partitionFormat"));
    let text = base.replace("partitionTimezone: UTC", "partitionTimezone: Europe/London");
    assert!(errors_of(&text).contains("reconcile.s3.partitionTimezone"));
}

#[test]
fn the_files_store_is_read_with_its_defaults_and_is_off_when_absent() {
    let dir = tempfile::tempdir().unwrap();
    let config = load(&example(dir.path())).unwrap();
    let files = config.files.expect("the example names a store");
    assert_eq!(files.s3.bucket, "person-files");
    assert_eq!(files.s3.region, "us-east-1");
    assert!(files.s3.path_style);
    assert_eq!(files.s3.timeout, std::time::Duration::from_secs(30));
    assert_eq!(files.s3.access_key_id.expose(), "AKIDFILES");
    assert_eq!(files.prefix, "files/");
    // Absent: the gateway reads no file by id.
    let start = EXAMPLE.find("files:\n  store:").unwrap();
    let end = EXAMPLE[start..].find("providers:").unwrap() + start;
    let without = format!("{}{}", &EXAMPLE[..start], &EXAMPLE[end..]);
    assert!(
        load(&example_text(dir.path(), &without))
            .unwrap()
            .files
            .is_none()
    );
}

fn example_text(dir: &std::path::Path, text: &str) -> String {
    text.replace("/secrets/", &format!("{}/", dir.display()))
}

#[test]
fn the_files_store_rules_name_the_key_and_never_a_value() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let errors = errors_of(&base.replace("bucket: person-files", "bucket: \"a b\""));
    assert!(errors.contains("files.store.s3.bucket"), "{errors}");
    let errors = errors_of(&base.replace("endpoint: https://s3.example.com   # S3-compatible; absent: https://s3.{region}.amazonaws.com\n      region: us-east-1\n      bucket: person-files", "endpoint: ftp://x\n      bucket: person-files"));
    assert!(errors.contains("files.store.s3.endpoint"), "{errors}");
    let errors = errors_of(&base.replace("# prefix: files/ ", "prefix: ../x/ "));
    assert!(errors.contains("files.store.s3.prefix"), "{errors}");
    let errors = errors_of(&base.replace("# timeoutSecs: 30", "timeoutSecs: 0"));
    assert!(errors.contains("files.store.s3.timeoutSecs"), "{errors}");
    // A credential file that is missing: the key is named, the path's content never.
    std::fs::remove_file(dir.path().join("files-s3/secretAccessKey")).unwrap();
    let errors = errors_of(&base);
    assert!(
        errors.contains("files.store.s3.secretAccessKey"),
        "{errors}"
    );
    assert!(!errors.contains("files-secret"));
}

fn with_provider_files(base: &str, lines: &str) -> String {
    base.replacen(
        "    wires: [responses]\n",
        &format!("    wires: [responses]\n{lines}"),
        1,
    )
}

#[test]
fn a_providers_files_setting_is_read_and_lists_file_in_its_models() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let plain = load(&base).unwrap();
    assert!(plain.providers[0].files.is_none());
    assert!(
        !plain.models[0].input_modalities.iter().any(|m| m == "file"),
        "off unless configured"
    );
    let on = load(&with_provider_files(&base, "    files: extract\n")).unwrap();
    let files = on.providers[0].files.expect("files is set");
    assert_eq!(files.mode, adam_gateway::input_files::FilesMode::Extract);
    // The upstream wire is `responses`, which is not known to take fewer formats.
    assert_eq!(files.images, adam_gateway::image_convert::ImageFormats::ALL);
    let served: Vec<_> = on
        .models
        .iter()
        .filter(|m| m.provider == on.providers[0].id)
        .collect();
    assert!(!served.is_empty());
    assert!(
        served
            .iter()
            .all(|m| m.input_modalities.iter().any(|x| x == "file"))
    );
    // `refuse` reads no file: the model does not list `file`.
    let refused = load(&with_provider_files(&base, "    files: refuse\n")).unwrap();
    assert!(
        refused
            .models
            .iter()
            .all(|m| !m.input_modalities.iter().any(|x| x == "file"))
    );
    // The formats the provider takes replace the wire's.
    let narrowed = load(&with_provider_files(
        &base,
        "    files: native\n    imageFormats: [png, jpeg, webp]\n",
    ))
    .unwrap();
    let images = narrowed.providers[0].files.unwrap().images;
    assert!(!images.takes(adam_gateway::image_convert::ImageKind::Gif));
    assert!(images.takes(adam_gateway::image_convert::ImageKind::Png));
}

#[test]
fn the_files_setting_is_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let errors = errors_of(&with_provider_files(&base, "    imageFormats: [png]\n"));
    assert!(errors.contains("providers[0].imageFormats"), "{errors}");
    let errors = errors_of(&with_provider_files(
        &base,
        "    files: extract\n    imageFormats: []\n",
    ));
    assert!(errors.contains("providers[0].imageFormats"), "{errors}");
    let errors = errors_of(&with_provider_files(&base, "    files: sometimes\n"));
    assert!(errors.contains("files"), "{errors}");
    // `native` is for a wire that carries an `input_file`: the Responses one.
    let fireworks = base.replacen(
        "upstreamWire: fireworks",
        "upstreamWire: fireworks\n    files: native",
        1,
    );
    assert!(fireworks != base, "the example's Fireworks provider moved");
    let errors = errors_of(&fireworks);
    assert!(errors.contains("providers[1].files"), "{errors}");
    assert!(
        errors.contains("only with `upstreamWire: responses`"),
        "{errors}"
    );
    // `extract` works on any wire, and a named wire's formats are the provider's own.
    let extract = base.replacen(
        "upstreamWire: fireworks",
        "upstreamWire: fireworks\n    files: extract",
        1,
    );
    assert!(load(&extract).is_ok());
    let deepinfra = base.replacen(
        "upstreamWire: fireworks",
        "upstreamWire: deepinfra\n    files: extract",
        1,
    );
    let loaded = load(&deepinfra).unwrap();
    assert!(
        !loaded.providers[1]
            .files
            .unwrap()
            .images
            .takes(adam_gateway::image_convert::ImageKind::Gif)
    );
}

/// The example, which holds the speech providers and models these tests change one thing of.
fn speech_example(dir: &std::path::Path) -> String {
    example(dir)
}

#[test]
fn the_example_declares_two_speech_providers_and_two_transcription_models() {
    use adam_gateway::catalogue::ModelKind;
    use adam_gateway::provider::UpstreamWire;
    use adam_gateway::wire::Wire;
    let dir = tempfile::tempdir().unwrap();
    let config = load(&speech_example(dir.path())).expect("the example is valid");
    let hosted = config
        .providers
        .iter()
        .find(|p| p.id == "speech-hosted")
        .unwrap();
    assert_eq!(hosted.upstream_wire, UpstreamWire::OpenaiTranscriptions);
    assert_eq!(hosted.wires, [Wire::Transcriptions]);
    assert_eq!(hosted.key.as_ref().unwrap().expose(), "speech-key");
    let local = config
        .providers
        .iter()
        .find(|p| p.id == "speech-local")
        .unwrap();
    assert_eq!(local.upstream_wire, UpstreamWire::WhisperCpp);
    assert!(local.key.is_none());
    let model = config
        .models
        .iter()
        .find(|m| m.id == "example-transcription-model")
        .unwrap();
    assert_eq!(model.extras.kind, ModelKind::Transcription);
    assert_eq!(model.input_modalities, ["audio"]);
    assert_eq!(model.output_modalities, ["text"]);
    // A text model's kind is `text`, and its other keys are as they were.
    assert!(
        config
            .models
            .iter()
            .filter(|m| !m.id.contains("transcription") && m.id != "example-speech-model")
            .all(|m| m.extras.kind == ModelKind::Text && m.context_length > 0)
    );
}

#[test]
fn the_speech_limits_have_defaults_and_are_checked_key_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let config = load(&base).unwrap();
    assert_eq!(config.speech.max_seconds, 120);
    assert_eq!(config.speech.max_body_bytes, 26_214_400);
    let from = base.find("speech:\n  transcription:").unwrap();
    let to = base
        .find("    # defaultModel: example-transcription-model\n")
        .unwrap()
        + "    # defaultModel: example-transcription-model\n".len();
    let without = format!("{}{}", &base[..from], &base[to..]);
    assert!(!without.contains("maxSeconds: 120"));
    let config = load(&without).unwrap();
    assert_eq!(
        (config.speech.max_seconds, config.speech.max_body_bytes),
        (120, 25 << 20)
    );
    let set = base
        .replace("maxSeconds: 120", "maxSeconds: 30")
        .replace("maxBodyBytes: 26214400", "maxBodyBytes: 1048576");
    let config = load(&set).unwrap();
    assert_eq!(
        (config.speech.max_seconds, config.speech.max_body_bytes),
        (30, 1 << 20)
    );
    for (from, to, key) in [
        (
            "maxSeconds: 120",
            "maxSeconds: 0",
            "speech.transcription.maxSeconds",
        ),
        (
            "maxSeconds: 120",
            "maxSeconds: 7201",
            "speech.transcription.maxSeconds",
        ),
        (
            "maxBodyBytes: 26214400",
            "maxBodyBytes: 0",
            "speech.transcription.maxBodyBytes",
        ),
        (
            "maxBodyBytes: 26214400",
            "maxBodyBytes: 999999999999",
            "speech.transcription.maxBodyBytes",
        ),
        (
            "maxBodyBytes: 26214400",
            "maxBodyBytes: lots",
            "speech.transcription.maxBodyBytes",
        ),
        ("maxSeconds: 120", "maxSecs: 120", "speech.transcription"),
    ] {
        let errors = errors_of(&base.replace(from, to));
        assert!(errors.contains(key), "{to}: {errors}");
    }
}

#[test]
fn the_live_session_has_defaults_and_each_key_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let config = load(&base).unwrap();
    let defaults = adam_gateway::speech_stream::StreamSettings::default();
    assert_eq!(config.stream, defaults);
    assert_eq!(
        (
            defaults.max_session_secs,
            defaults.idle_secs,
            defaults.max_sessions,
            defaults.silence_ms,
            defaults.max_segment_ms,
            defaults.partial_interval_ms
        ),
        (120, 30, 2, 600, 15_000, 1000)
    );
    // The section may be left out, and a key set changes only itself.
    let start = base.find("  stream:\n").unwrap();
    let end = base[start..].find("# defaultModel").unwrap() + start;
    let without = format!("{}{}", &base[..start], &base[end..]);
    assert_eq!(load(&without).unwrap().stream, defaults);
    let set = base
        .replace("maxSessionSeconds: 120", "maxSessionSeconds: 60")
        .replace("idleSeconds: 30", "idleSeconds: 5")
        .replace("maxSessionsPerPerson: 2", "maxSessionsPerPerson: 1")
        .replace("silenceMs: 600", "silenceMs: 300")
        .replace(
            "# defaultModel: example-transcription-model",
            "defaultModel: example-transcription-model",
        );
    let config = load(&set).unwrap();
    assert_eq!(
        (
            config.stream.max_session_secs,
            config.stream.idle_secs,
            config.stream.max_sessions,
            config.stream.silence_ms,
            config.stream.default_model.as_deref()
        ),
        (60, 5, 1, 300, Some("example-transcription-model"))
    );
    for (from, to, key) in [
        (
            "maxSessionSeconds: 120",
            "maxSessionSeconds: 0",
            "speech.stream.maxSessionSeconds",
        ),
        (
            "maxSessionSeconds: 120",
            "maxSessionSeconds: 3601",
            "speech.stream.maxSessionSeconds",
        ),
        (
            "idleSeconds: 30",
            "idleSeconds: 0",
            "speech.stream.idleSeconds",
        ),
        (
            "maxSessionsPerPerson: 2",
            "maxSessionsPerPerson: 0",
            "speech.stream.maxSessionsPerPerson",
        ),
        ("silenceMs: 600", "silenceMs: 20", "speech.stream.silenceMs"),
        (
            "silenceMs: 600",
            "silenceMs: 20000",
            "speech.stream.silenceMs",
        ),
        (
            "maxSegmentMs: 15000",
            "maxSegmentMs: 500",
            "speech.stream.maxSegmentMs",
        ),
        (
            "partialIntervalMs: 1000",
            "partialIntervalMs: 50",
            "speech.stream.partialIntervalMs",
        ),
        (
            "silenceRms: 400",
            "silenceRms: 0",
            "speech.stream.silenceRms",
        ),
        (
            "maxFrameBytes: 65536",
            "maxFrameBytes: 10",
            "speech.stream.maxFrameBytes",
        ),
        // Quiet that closes a segment must be shorter than the segment.
        (
            "silenceMs: 600",
            "silenceMs: 16000",
            "speech.stream.silenceMs",
        ),
        (
            "# defaultModel: example-transcription-model",
            "defaultModel: nope",
            "speech.stream.defaultModel",
        ),
        (
            "# defaultModel: example-transcription-model",
            "defaultModel: example-model",
            "speech.stream.defaultModel",
        ),
        ("idleSeconds: 30", "idleSecs: 30", "speech.stream"),
    ] {
        let errors = errors_of(&base.replace(from, to));
        assert!(errors.contains(key), "{to}: {errors}");
    }
}

#[test]
fn the_speech_surface_has_a_prefix_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    assert_eq!(
        load(&base).unwrap().surfaces,
        adam_gateway::api::Surfaces::default()
    );
    let with = format!("{base}\nsurfaces:\n  speech:\n    basePath: /dictation/v2\n");
    let config = load(&with).unwrap();
    assert_eq!(config.surfaces.speech.as_str(), "/dictation/v2");
    for same in ["/openai/v1", "/anthropic/v1"] {
        let with = format!("{base}\nsurfaces:\n  speech:\n    basePath: {same}\n");
        assert!(errors_of(&with).contains("surfaces.speech.basePath"));
    }
}

#[test]
fn a_speech_provider_is_checked_against_its_wire_its_models_and_the_text_keys() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    // `transcriptions` goes with a speech upstream wire, and a speech wire with `transcriptions`.
    let wrong_wire = base.replace("upstreamWire: whisper_cpp", "upstreamWire: deepinfra");
    assert!(
        errors_of(&wrong_wire).contains("upstreamWire"),
        "{}",
        errors_of(&wrong_wire)
    );
    let no_wire = base.replace("    upstreamWire: openai_transcriptions\n", "");
    assert!(errors_of(&no_wire).contains("upstreamWire"));
    let text_with_speech_wire = base.replace(
        "    wires: [responses]\n    upstreamWire: fireworks",
        "    wires: [responses]\n    upstreamWire: whisper_cpp",
    );
    assert!(errors_of(&text_with_speech_wire).contains("wires"));
    // A speech provider speaks nothing else, and reads no person's file.
    let mixed = base.replace(
        "wires: [transcriptions]\n    upstreamWire: whisper_cpp",
        "wires: [transcriptions, responses]\n    upstreamWire: whisper_cpp",
    );
    assert!(errors_of(&mixed).contains("wires"));
    let files = base.replace(
        "    upstreamWire: whisper_cpp\n",
        "    upstreamWire: whisper_cpp\n    files: extract\n",
    );
    assert!(errors_of(&files).contains("files"));
    // A transcription model needs a speech provider, and a text model must not name one.
    let text_provider = base.replace("    provider: speech-local\n", "    provider: llama\n");
    assert!(
        errors_of(&text_provider).contains("models[5].provider"),
        "{}",
        errors_of(&text_provider)
    );
    let speech_for_text = base.replace(
        "    provider: llama\n    providerModel: example-local-model",
        "    provider: speech-local\n    providerModel: example-local-model",
    );
    assert!(
        errors_of(&speech_for_text).contains("provider"),
        "{}",
        errors_of(&speech_for_text)
    );
    // A transcription model takes one provider, never `upstreams`.
    let shared = base.replace(
        "    kind: transcription\n    provider: speech-hosted\n    providerModel: example-transcribe\n",
        "    kind: transcription\n    upstreams:\n      - { provider: speech-hosted, providerModel: a, weight: 60 }\n      - { provider: speech-local, providerModel: b, weight: 40 }\n",
    );
    assert!(
        errors_of(&shared).contains("upstreams"),
        "{}",
        errors_of(&shared)
    );
    // An unknown kind is refused by the schema, and a text model still needs its window and its price.
    let unknown = base.replace(
        "kind: transcription\n    provider: speech-hosted",
        "kind: translation\n    provider: speech-hosted",
    );
    assert!(
        errors_of(&unknown).contains("kind"),
        "{}",
        errors_of(&unknown)
    );
    let no_window = base.replace("    contextLength: 170000\n", "");
    assert!(errors_of(&no_window).contains("contextLength"));
    let no_price = base.replacen("    displayPricing: { inputNanoPerMillion: 1000000000, cachedInputNanoPerMillion: 100000000, outputNanoPerMillion: 2000000000 }\n  - id: example-local-vision-model", "  - id: example-local-vision-model", 1);
    assert!(
        errors_of(&no_price).contains("displayPricing"),
        "{}",
        errors_of(&no_price)
    );
}

#[test]
fn the_example_declares_a_text_to_speech_provider_and_model() {
    use adam_gateway::catalogue::ModelKind;
    use adam_gateway::provider::UpstreamWire;
    use adam_gateway::wire::Wire;
    let dir = tempfile::tempdir().unwrap();
    let config = load(&example(dir.path())).expect("the example is valid");
    let tts = config
        .providers
        .iter()
        .find(|p| p.id == "tts-hosted")
        .unwrap();
    assert_eq!(tts.upstream_wire, UpstreamWire::OpenaiSpeech);
    assert_eq!(tts.wires, [Wire::Speech]);
    assert_eq!(tts.key.as_ref().unwrap().expose(), "tts-key");
    let model = config
        .models
        .iter()
        .find(|m| m.id == "example-speech-model")
        .unwrap();
    assert_eq!(model.extras.kind, ModelKind::Speech);
    assert_eq!(model.input_modalities, ["text"]);
    assert_eq!(model.output_modalities, ["audio"]);
    assert_eq!(model.extras.voices, ["example-voice-a", "example-voice-b"]);
    assert_eq!(
        model.extras.default_voice.as_deref(),
        Some("example-voice-a")
    );
    // The transcription models are as they were.
    let asr = config
        .models
        .iter()
        .find(|m| m.id == "example-transcription-model")
        .unwrap();
    assert_eq!(
        (asr.input_modalities.clone(), asr.output_modalities.clone()),
        (vec!["audio".to_owned()], vec!["text".to_owned()])
    );
}

#[test]
fn the_synthesis_limits_have_defaults_and_are_checked_key_by_key() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let config = load(&base).unwrap();
    assert_eq!(
        config.synthesis,
        adam_gateway::synthesis::SynthesisSettings {
            max_input_chars: 4096,
            max_audio_bytes: 32 << 20,
            timeout: Duration::from_secs(120),
        }
    );
    // Left out, the section is the defaults, and a key set changes only itself.
    let without = base.replace(
        "  synthesis:\n    maxInputChars: 4096\n    maxAudioBytes: 33554432\n    timeoutSeconds: 120\n",
        "",
    );
    assert!(without != base);
    assert_eq!(load(&without).unwrap().synthesis, config.synthesis);
    let set = load(&base.replace("maxInputChars: 4096", "maxInputChars: 100")).unwrap();
    assert_eq!(set.synthesis.max_input_chars, 100);
    assert_eq!(set.synthesis.max_audio_bytes, 32 << 20);
    for (from, to, key) in [
        (
            "maxInputChars: 4096",
            "maxInputChars: 0",
            "speech.synthesis.maxInputChars",
        ),
        (
            "maxInputChars: 4096",
            "maxInputChars: 100001",
            "speech.synthesis.maxInputChars",
        ),
        (
            "maxAudioBytes: 33554432",
            "maxAudioBytes: 0",
            "speech.synthesis.maxAudioBytes",
        ),
        (
            "maxAudioBytes: 33554432",
            "maxAudioBytes: 999999999999",
            "speech.synthesis.maxAudioBytes",
        ),
        (
            "timeoutSeconds: 120\n  # The live",
            "timeoutSeconds: 901\n  # The live",
            "speech.synthesis.timeoutSeconds",
        ),
        (
            "timeoutSeconds: 120\n  # The live",
            "timeoutSeconds: 0\n  # The live",
            "speech.synthesis.timeoutSeconds",
        ),
        (
            "maxInputChars: 4096",
            "maxInputChars: lots",
            "speech.synthesis.maxInputChars",
        ),
        ("maxInputChars: 4096", "maxChars: 4096", "speech.synthesis"),
    ] {
        let errors = errors_of(&base.replace(from, to));
        assert!(errors.contains(key), "{to}: {errors}");
    }
}

#[test]
fn a_text_to_speech_provider_and_model_are_checked_against_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let base = example(dir.path());
    let bad = |text: String, key: &str| {
        let errors = errors_of(&text);
        assert!(errors.contains(key), "{key}: {errors}");
    };
    // `speech` goes with `openai_speech`, and `openai_speech` with `speech`.
    bad(
        base.replace(
            "    upstreamWire: openai_speech\n",
            "    upstreamWire: whisper_cpp\n",
        ),
        "providers[9].upstreamWire",
    );
    bad(
        base.replace("    upstreamWire: openai_speech\n", ""),
        "providers[9].upstreamWire",
    );
    bad(
        base.replace(
            "wires: [speech]\n    upstreamWire: openai_speech",
            "wires: [transcriptions]\n    upstreamWire: openai_speech",
        ),
        "wires",
    );
    bad(
        base.replace(
            "wires: [transcriptions]\n    upstreamWire: whisper_cpp",
            "wires: [speech]\n    upstreamWire: whisper_cpp",
        ),
        "upstreamWire",
    );
    // A speech provider speaks nothing else, and reads no person's file.
    bad(
        base.replace("wires: [speech]", "wires: [speech, responses]"),
        "providers[9].wires",
    );
    bad(
        base.replace(
            "    upstreamWire: openai_speech\n",
            "    upstreamWire: openai_speech\n    files: extract\n",
        ),
        "providers[9].files",
    );
    // Each kind needs a provider of its own wire, and a text model may name neither.
    bad(
        base.replace(
            "    provider: tts-hosted\n",
            "    provider: speech-hosted\n",
        ),
        "a `speech` model needs",
    );
    bad(
        base.replace(
            "    kind: transcription\n    provider: speech-hosted",
            "    kind: transcription\n    provider: tts-hosted",
        ),
        "a `transcription` model needs",
    );
    bad(
        base.replace(
            "    provider: llama\n    providerModel: example-local-model",
            "    provider: tts-hosted\n    providerModel: example-local-model",
        ),
        "serves only a model of",
    );
    // A speech model takes one provider, never `upstreams`.
    bad(
        base.replace(
            "    kind: speech\n    provider: tts-hosted\n    providerModel: example-tts\n",
            "    kind: speech\n    upstreams:\n      - { provider: tts-hosted, providerModel: a, weight: 100 }\n",
        ),
        "upstreams",
    );
    // Voices are identifiers, the default is one of them, and only a `speech` model has either.
    bad(
        base.replace(
            "voices: [example-voice-a, example-voice-b]",
            "voices: [example-voice-a, \"bad voice\"]",
        ),
        "models[6].voices[1]",
    );
    bad(
        base.replace(
            "defaultVoice: example-voice-a",
            "defaultVoice: example-voice-z",
        ),
        "must be one of `voices`",
    );
    bad(
        base.replace("defaultVoice: example-voice-a", "defaultVoice: \"no good\""),
        "models[6].defaultVoice",
    );
    bad(
        base.replace(
            "    kind: transcription\n    provider: speech-hosted\n    providerModel: example-transcribe\n",
            "    kind: transcription\n    provider: speech-hosted\n    providerModel: example-transcribe\n    voices: [a]\n",
        ),
        "only with `kind: speech`",
    );
    // Without a list, any identifier passes, and without a default none is sent.
    let open = base
        .replace("    voices: [example-voice-a, example-voice-b]\n", "")
        .replace("    defaultVoice: example-voice-a\n", "");
    let config = load(&open).unwrap();
    let model = config
        .models
        .iter()
        .find(|m| m.id == "example-speech-model")
        .unwrap();
    assert!(model.extras.voices.is_empty() && model.extras.default_voice.is_none());
}
