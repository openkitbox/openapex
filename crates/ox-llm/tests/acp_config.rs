use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use ox_llm::config::{AcpInstructionMode, AcpPermissionMode, AcpProcessMode, LlmConfig, Protocol};
use ox_llm::model_catalog::{
    ModelCatalog, ModelDiscovery, ModelDiscoveryFuture, ModelEntry, ReasoningLevel,
};
use tokio::sync::Notify;

struct FakeDiscovery {
    result: Result<Vec<ModelEntry>, String>,
}

impl ModelDiscovery for FakeDiscovery {
    fn discover<'a>(&'a self, _provider: &'a str) -> ModelDiscoveryFuture<'a> {
        let res = self.result.clone();
        Box::pin(async move { res.map_err(|msg| anyhow::anyhow!("{msg}")) })
    }
}

struct BlockingDiscovery {
    started: Arc<Notify>,
    release: Arc<Notify>,
    result: Result<Vec<ModelEntry>, String>,
}

impl ModelDiscovery for BlockingDiscovery {
    fn discover<'a>(&'a self, _provider: &'a str) -> ModelDiscoveryFuture<'a> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let res = self.result.clone();
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            res.map_err(|msg| anyhow::anyhow!("{msg}"))
        })
    }
}

struct DiscoveryStep {
    delay: Duration,
    result: Result<Vec<ModelEntry>, String>,
}

struct SequenceDiscovery {
    calls: Arc<AtomicUsize>,
    responses: Mutex<VecDeque<DiscoveryStep>>,
}

impl SequenceDiscovery {
    fn new(calls: Arc<AtomicUsize>, responses: Vec<DiscoveryStep>) -> Self {
        Self {
            calls,
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl ModelDiscovery for SequenceDiscovery {
    fn discover<'a>(&'a self, _provider: &'a str) -> ModelDiscoveryFuture<'a> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let next = self
            .responses
            .lock()
            .expect("sequence discovery lock")
            .pop_front();
        Box::pin(async move {
            let Some(step) = next else {
                anyhow::bail!("unexpected ACP model discovery call #{call}");
            };
            if !step.delay.is_zero() {
                tokio::time::sleep(step.delay).await;
            }
            step.result.map_err(|msg| anyhow::anyhow!("{msg}"))
        })
    }
}

fn acp_entry(provider: &str, id: &str, name: Option<&str>) -> ModelEntry {
    ModelEntry {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: name.map(str::to_owned),
        model_type: Some("chat".to_owned()),
        context: None,
        input: None,
        output: None,
        input_modalities: vec!["text".to_owned(), "image".to_owned()],
        output_modalities: vec!["text".to_owned()],
        temperature: Some(false),
        reasoning: false,
        supported_reasoning_levels: Vec::new(),
    }
}

fn serve_http_responses(
    responses: Vec<(u16, String)>,
) -> Result<(SocketAddr, std::thread::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let handle = std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().expect("accept model list request");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).expect("read request");
                assert!(n > 0);
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write model list response");
        }
    });
    Ok((addr, handle))
}

#[test]
fn minimal_acp_provider_config_defaults_and_validates() -> Result<()> {
    let raw = r#"
default_model = "agy/default"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let provider = config.provider("agy").expect("agy provider present");
    assert_eq!(provider.protocol(), Protocol::Acp);
    let acp = config.acp_provider("agy").expect("agy acp config present");
    assert_eq!(acp.command, vec!["agy", "acp", "--stdio"]);
    assert_eq!(acp.permission_mode, AcpPermissionMode::AutoAllow);
    assert_eq!(acp.process_mode, AcpProcessMode::Shared);
    assert_eq!(acp.inject_instructions, AcpInstructionMode::OxWorkflow);
    assert!(acp.probe_models);
    assert!(acp.forward_mcp);
    Ok(())
}

#[test]
fn acp_provider_validation_rejects_base_url_and_empty_command() {
    let bad_url = r#"
[providers.agy]
protocol = "acp"
base_url = "https://example.invalid"
command = ["agy", "acp"]
"#;
    let cfg: LlmConfig = toml::from_str(bad_url).expect("parse");
    assert!(cfg.validate().is_err());

    let empty_cmd = r#"
[providers.agy]
protocol = "acp"
command = []
"#;
    let cfg: LlmConfig = toml::from_str(empty_cmd).expect("parse");
    assert!(cfg.validate().is_err());

    let zero_timeout = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp"]
[providers.agy.timeout]
startup = 0
"#;
    let cfg: LlmConfig = toml::from_str(zero_timeout).expect("parse");
    assert!(cfg.validate().is_err());
}

#[tokio::test]
async fn model_catalog_discovers_acp_models_and_falls_back_cleanly() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let discovered_entry = ModelEntry {
        provider: "agy".to_owned(),
        id: "gemini-2.5-pro".to_owned(),
        name: Some("Gemini 2.5 Pro".to_owned()),
        model_type: Some("chat".to_owned()),
        context: None,
        input: None,
        output: None,
        input_modalities: vec!["text".to_owned(), "image".to_owned()],
        output_modalities: vec!["text".to_owned()],
        temperature: Some(false),
        reasoning: true,
        supported_reasoning_levels: Vec::new(),
    };
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Ok(vec![discovered_entry]),
        })),
    );
    catalog.refresh().await?;
    let entries = catalog.cached();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].provider, "agy");
    assert_eq!(entries[0].id, "gemini-2.5-pro");

    // Failed discovery falls back to `<provider>/default` without failing refresh.
    let fallback_catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Err("probe unavailable".to_owned()),
        })),
    );
    fallback_catalog.refresh().await?;
    let entries = fallback_catalog.cached();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].provider, "agy");
    assert_eq!(entries[0].id, "default");
    Ok(())
}

#[test]
fn route_validation_rejects_mixed_or_multi_acp_candidates() -> Result<()> {
    let base_providers = r#"
[providers.http_a]
base_url = "https://http-a.invalid"

[providers.http_b]
base_url = "https://http-b.invalid"

[providers.acp_a]
protocol = "acp"
command = ["acp-a", "--stdio"]

[providers.acp_b]
protocol = "acp"
command = ["acp-b", "--stdio"]
"#;

    let valid = format!(
        r#"{base_providers}
[models.only_acp]
candidates = [{{ provider = "acp_a", model = "default" }}]

[models.multi_http]
candidates = [
  {{ provider = "http_a", model = "m1" }},
  {{ provider = "http_b", model = "m2" }},
]
"#
    );
    let cfg: LlmConfig = toml::from_str(&valid)?;
    cfg.validate()?;

    let http_then_acp = format!(
        r#"{base_providers}
[models.mixed_a]
candidates = [
  {{ provider = "http_a", model = "m1" }},
  {{ provider = "acp_a", model = "default" }},
]
"#
    );
    let cfg: LlmConfig = toml::from_str(&http_then_acp)?;
    let err = cfg
        .validate()
        .expect_err("[HTTP, ACP] route must be rejected");
    assert!(err.to_string().contains("cannot mix"));

    let acp_then_http = format!(
        r#"{base_providers}
[models.mixed_b]
candidates = [
  {{ provider = "acp_a", model = "default" }},
  {{ provider = "http_a", model = "m1" }},
]
"#
    );
    let cfg: LlmConfig = toml::from_str(&acp_then_http)?;
    let err = cfg
        .validate()
        .expect_err("[ACP, HTTP] route must be rejected");
    assert!(err.to_string().contains("cannot mix"));

    let multi_acp = format!(
        r#"{base_providers}
[models.two_acp]
candidates = [
  {{ provider = "acp_a", model = "default" }},
  {{ provider = "acp_b", model = "default" }},
]
"#
    );
    let cfg: LlmConfig = toml::from_str(&multi_acp)?;
    let err = cfg
        .validate()
        .expect_err("[ACP, ACP] route must be rejected");
    assert!(err.to_string().contains("multiple ACP candidates"));
    Ok(())
}

#[test]
fn update_provider_entries_preserves_static_models_and_keeps_http_stale() -> Result<()> {
    let raw = r#"
[providers.http]
base_url = "http://127.0.0.1:9"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]

[[providers.agy.models]]
id = "gemini-2.5-pro"
name = "Gemini Pro (Pinned)"
reasoning = ["low", "high"]

[[providers.agy.models]]
id = "static-extra"
name = "Static Extra"
reasoning = ["max"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let catalog = ModelCatalog::new(&config);
    catalog.update_provider_entries(
        "agy",
        vec![acp_entry("agy", "gemini-2.5-pro", Some("Raw Upstream"))],
    );

    let entries = catalog.cached();
    assert_eq!(entries.len(), 2);

    let pro = entries
        .iter()
        .find(|entry| entry.id == "gemini-2.5-pro")
        .expect("discovered model present");
    assert_eq!(pro.name.as_deref(), Some("Gemini Pro (Pinned)"));
    assert!(pro.reasoning);
    assert_eq!(
        pro.supported_reasoning_levels,
        vec![
            ReasoningLevel {
                effort: "low".to_owned(),
            },
            ReasoningLevel {
                effort: "high".to_owned(),
            },
        ]
    );

    let extra = entries
        .iter()
        .find(|entry| entry.id == "static-extra")
        .expect("static-only model preserved");
    assert_eq!(extra.name.as_deref(), Some("Static Extra"));
    assert!(extra.reasoning);
    assert_eq!(
        extra.supported_reasoning_levels,
        vec![ReasoningLevel {
            effort: "max".to_owned(),
        }]
    );

    // Live ACP updates must never set `fetched_at` or clear HTTP staleness.
    let limits = catalog.runtime_limits_for(Some("http"), "gpt-4")?;
    assert!(limits.stale);
    assert!(catalog.background_refresh().is_some());
    Ok(())
}

#[tokio::test]
async fn refresh_failure_and_disabled_probe_preserve_live_acp_entries() -> Result<()> {
    let probe_enabled = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
probe_models = true
"#;
    let config: LlmConfig = toml::from_str(probe_enabled)?;
    config.validate()?;
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Err("probe failed".to_owned()),
        })),
    );
    catalog.update_provider_entries(
        "agy",
        vec![acp_entry("agy", "live-model", Some("Live Model"))],
    );
    catalog.refresh().await?;
    let entries = catalog.cached();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, "live-model");

    let probe_disabled = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
probe_models = false
"#;
    let config: LlmConfig = toml::from_str(probe_disabled)?;
    config.validate()?;
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Ok(vec![acp_entry("agy", "should-not-run", None)]),
        })),
    );
    catalog.update_provider_entries(
        "agy",
        vec![acp_entry("agy", "live-no-probe", Some("Live No Probe"))],
    );
    catalog.refresh().await?;
    let entries = catalog.cached();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, "live-no-probe");
    Ok(())
}

#[tokio::test]
async fn concurrent_live_update_wins_over_in_flight_acp_probe() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(BlockingDiscovery {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            result: Ok(vec![acp_entry("agy", "stale-probe-model", Some("Stale"))]),
        })),
    );

    let refresh_catalog = Arc::clone(&catalog);
    let refresh_task = tokio::spawn(async move { refresh_catalog.refresh().await });

    started.notified().await;
    catalog.update_provider_entries(
        "agy",
        vec![acp_entry("agy", "fresh-live-model", Some("Fresh Live"))],
    );
    release.notify_one();

    refresh_task.await??;
    let entries = catalog.cached();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].provider, "agy");
    assert_eq!(entries[0].id, "fresh-live-model");
    assert_eq!(entries[0].name.as_deref(), Some("Fresh Live"));
    Ok(())
}

#[tokio::test]
async fn all_http_failure_with_acp_preserves_cached_http_entries_and_limits() -> Result<()> {
    let ok_body = r#"{"data":[{"id":"gpt-4","context_length":128000,"max_output_tokens":8192}]}"#;
    let (addr, server) = serve_http_responses(vec![
        (200, ok_body.to_owned()),
        (500, "upstream failure".to_owned()),
    ])?;

    let raw = format!(
        r#"
[providers.http]
base_url = "http://{addr}"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#
    );
    let config: LlmConfig = toml::from_str(&raw)?;
    config.validate()?;

    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Ok(vec![acp_entry("agy", "gemini-2.5-pro", Some("Gemini Pro"))]),
        })),
    );

    catalog.refresh().await?;
    let initial_entries = catalog.cached();
    assert!(
        initial_entries
            .iter()
            .any(|e| e.provider == "http" && e.id == "gpt-4")
    );
    assert!(
        initial_entries
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro")
    );
    let initial_limits = catalog.runtime_limits_for(Some("http"), "gpt-4")?;
    assert_eq!(initial_limits.shared_context.tokens(), Some(128_000));
    assert_eq!(initial_limits.output.tokens(), Some(8_192));

    // Second refresh hits HTTP 500 on the only HTTP endpoint: must error and
    // preserve cached HTTP entries and limits rather than wiping them.
    let err = catalog
        .refresh()
        .await
        .expect_err("all-HTTP failure must return an error even when ACP succeeds");
    assert!(
        err.to_string()
            .contains("all 1 model-list endpoints failed")
    );

    let after_entries = catalog.cached();
    assert!(
        after_entries
            .iter()
            .any(|e| e.provider == "http" && e.id == "gpt-4"),
        "cached HTTP model entry must be preserved"
    );
    assert!(
        after_entries
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro"),
        "ACP model entry remains present"
    );
    let after_limits = catalog.runtime_limits_for(Some("http"), "gpt-4")?;
    assert_eq!(after_limits.shared_context.tokens(), Some(128_000));
    assert_eq!(after_limits.output.tokens(), Some(8_192));

    server.join().expect("mock HTTP server thread finished");
    Ok(())
}

#[tokio::test]
async fn background_refresh_skips_acp_after_live_update() -> Result<()> {
    let ok_body = r#"{"data":[{"id":"gpt-4","context_length":128000,"max_output_tokens":8192}]}"#;
    let (addr, server) = serve_http_responses(vec![(200, ok_body.to_owned())])?;

    let raw = format!(
        r#"
[providers.http]
base_url = "http://{addr}"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#
    );
    let config: LlmConfig = toml::from_str(&raw)?;
    config.validate()?;

    let calls = Arc::new(AtomicUsize::new(0));
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(SequenceDiscovery::new(
            Arc::clone(&calls),
            Vec::new(),
        ))),
    );
    catalog.update_provider_entries(
        "agy",
        vec![acp_entry("agy", "live-model", Some("Live Model"))],
    );

    let refresh = catalog
        .background_refresh()
        .expect("catalog is stale after live ACP update");
    refresh.await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "background refresh must not probe an ACP provider populated by live updates"
    );
    let entries = catalog.cached();
    assert!(
        entries
            .iter()
            .any(|e| e.provider == "agy" && e.id == "live-model"),
        "live ACP entry must be preserved"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.provider == "http" && e.id == "gpt-4"),
        "HTTP endpoint must still refresh"
    );
    assert!(
        catalog.background_refresh().is_none(),
        "snapshot should be fresh after background refresh"
    );

    server.join().expect("mock HTTP server thread finished");
    Ok(())
}

#[tokio::test]
async fn background_refresh_skips_acp_after_initial_refresh_discovery() -> Result<()> {
    let ok_body = r#"{"data":[{"id":"gpt-4","context_length":128000,"max_output_tokens":8192}]}"#;
    let (addr, server) = serve_http_responses(vec![
        (500, "http down".to_owned()),
        (200, ok_body.to_owned()),
    ])?;

    let raw = format!(
        r#"
[providers.http]
base_url = "http://{addr}"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#
    );
    let config: LlmConfig = toml::from_str(&raw)?;
    config.validate()?;

    let calls = Arc::new(AtomicUsize::new(0));
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(SequenceDiscovery::new(
            Arc::clone(&calls),
            vec![DiscoveryStep {
                delay: Duration::ZERO,
                result: Ok(vec![acp_entry("agy", "gemini-2.5-pro", Some("Gemini Pro"))]),
            }],
        ))),
    );

    let err = catalog
        .refresh()
        .await
        .expect_err("all-HTTP outage must keep snapshot stale");
    assert!(
        err.to_string()
            .contains("all 1 model-list endpoints failed")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        catalog
            .cached()
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro")
    );

    let refresh = catalog
        .background_refresh()
        .expect("catalog remains stale after HTTP outage");
    refresh.await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "background refresh must skip ACP provider already discovered on initial refresh"
    );
    let entries = catalog.cached();
    assert!(
        entries
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro"),
        "discovered ACP entry must be preserved"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.provider == "http" && e.id == "gpt-4"),
        "HTTP entries must update normally"
    );
    assert!(
        catalog.background_refresh().is_none(),
        "snapshot should be fresh after background refresh"
    );

    server.join().expect("mock HTTP server thread finished");
    Ok(())
}

#[tokio::test]
async fn background_refresh_retries_failed_acp_probe_then_skips_subsequent_probe() -> Result<()> {
    let ok_body = r#"{"data":[{"id":"gpt-4","context_length":128000,"max_output_tokens":8192}]}"#;
    let (addr, server) = serve_http_responses(vec![
        (500, "http down".to_owned()),
        (500, "http still down".to_owned()),
        (200, ok_body.to_owned()),
    ])?;

    let raw = format!(
        r#"
[providers.http]
base_url = "http://{addr}"

[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#
    );
    let config: LlmConfig = toml::from_str(&raw)?;
    config.validate()?;

    let calls = Arc::new(AtomicUsize::new(0));
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(SequenceDiscovery::new(
            Arc::clone(&calls),
            vec![
                DiscoveryStep {
                    delay: Duration::ZERO,
                    result: Err("cold start failed".to_owned()),
                },
                DiscoveryStep {
                    // Longer than HTTP BACKGROUND_PROBE_TIMEOUT (2s), well under
                    // ACP_BACKGROUND_PROBE_TIMEOUT (10s).
                    delay: Duration::from_millis(2200),
                    result: Ok(vec![acp_entry("agy", "gemini-2.5-pro", Some("Gemini Pro"))]),
                },
            ],
        ))),
    );

    let err = catalog
        .refresh()
        .await
        .expect_err("all-HTTP outage must keep snapshot stale");
    assert!(
        err.to_string()
            .contains("all 1 model-list endpoints failed")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        catalog
            .cached()
            .iter()
            .any(|e| e.provider == "agy" && e.id == "default"),
        "failed initial ACP probe falls back to default entry"
    );

    // First stale background refresh retries the previously failed ACP probe.
    let first_bg = catalog
        .background_refresh()
        .expect("catalog is stale after failed refresh");
    first_bg.await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "background refresh must retry an ACP provider whose initial probe failed"
    );
    let after_retry = catalog.cached();
    assert!(
        after_retry
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro"),
        "retried background probe must populate discovered ACP models"
    );
    assert!(
        !after_retry
            .iter()
            .any(|e| e.provider == "agy" && e.id == "default"),
        "fallback default entry must be replaced by discovered models"
    );

    // Wait past the 5s background failure backoff (HTTP returned 500 above so
    // the snapshot stays stale) and verify a second background refresh does
    // not re-probe the now-discovered ACP provider.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(refresh) = catalog.background_refresh() {
                refresh.await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("second background refresh completed after failure backoff");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "discovered ACP provider must not be re-probed on subsequent background refresh"
    );
    let final_entries = catalog.cached();
    assert!(
        final_entries
            .iter()
            .any(|e| e.provider == "agy" && e.id == "gemini-2.5-pro"),
        "discovered ACP entry must remain cached"
    );
    assert!(
        final_entries
            .iter()
            .any(|e| e.provider == "http" && e.id == "gpt-4"),
        "HTTP endpoint must refresh on subsequent background probe"
    );
    assert!(
        catalog.background_refresh().is_none(),
        "snapshot should be fresh after successful background refresh"
    );

    server.join().expect("mock HTTP server thread finished");
    Ok(())
}

fn acp_entry_with_reasoning(
    provider: &str,
    id: &str,
    name: Option<&str>,
    levels: &[&str],
) -> ModelEntry {
    let mut entry = acp_entry(provider, id, name);
    entry.reasoning = !levels.is_empty();
    entry.supported_reasoning_levels = levels
        .iter()
        .map(|effort| ReasoningLevel {
            effort: (*effort).to_owned(),
        })
        .collect();
    entry
}

#[tokio::test]
async fn acp_static_model_context_deserializes_and_wins_over_runtime_context() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
probe_models = true

[[providers.agy.models]]
id = "gemini-4-neon"
name = "Gemini 4 Neon"
context = 1048576

[[providers.agy.models]]
id = "static-zero"
context = 0

[[providers.agy.models]]
id = "static-only"
context = 500000
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let acp = config.acp_provider("agy").expect("agy acp config");
    assert_eq!(acp.models.len(), 3);
    assert_eq!(acp.models[0].context, Some(1_048_576));
    assert_eq!(acp.models[1].context, Some(0));
    assert_eq!(acp.models[2].context, Some(500_000));

    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Ok(vec![
                acp_entry("agy", "gemini-4-neon", Some("Discovered Neon")),
                acp_entry("agy", "static-zero", None),
                acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
            ]),
        })),
    );
    catalog.refresh().await?;

    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );
    assert_eq!(catalog.window_of_for("agy", "static-zero"), None);
    assert_eq!(catalog.window_of_for("agy", "static-only"), Some(500_000));
    assert_eq!(catalog.window_of_for("agy", "claude-opus-5-5"), None);

    // Explicit positive static context takes precedence over runtime updates.
    assert!(!catalog.update_provider_model_context("agy", "gemini-4-neon", 2_000_000));
    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );

    // Non-positive static context does not block runtime learning.
    assert!(catalog.update_provider_model_context("agy", "static-zero", 256_000));
    assert_eq!(catalog.window_of_for("agy", "static-zero"), Some(256_000));
    Ok(())
}

#[tokio::test]
async fn update_provider_model_context_tracks_changes_and_rejects_non_positive() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(FakeDiscovery {
            result: Ok(vec![
                acp_entry("agy", "gemini-4-neon", Some("Gemini 4 Neon")),
                acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
            ]),
        })),
    );
    catalog.refresh().await?;

    assert_eq!(catalog.window_of_for("agy", "gemini-4-neon"), None);
    assert!(!catalog.update_provider_model_context("agy", "gemini-4-neon", 0));
    assert!(!catalog.update_provider_model_context("agy", "gemini-4-neon", -4096));
    assert_eq!(catalog.window_of_for("agy", "gemini-4-neon"), None);

    assert!(catalog.update_provider_model_context("agy", "gemini-4-neon", 1_048_576));
    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );
    assert_eq!(catalog.window_of_for("agy", "claude-opus-5-5"), None);

    // Duplicate value reports no change.
    assert!(!catalog.update_provider_model_context("agy", "gemini-4-neon", 1_048_576));

    // Updated value reports change and updates window_of_for.
    assert!(catalog.update_provider_model_context("agy", "gemini-4-neon", 1_000_000));
    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_000_000)
    );
    Ok(())
}

#[test]
fn merge_provider_options_partial_preserves_other_models_reasoning_and_context() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let catalog = ModelCatalog::new(&config);
    catalog.merge_provider_options(
        "agy",
        None,
        vec![
            acp_entry_with_reasoning(
                "agy",
                "gemini-4-neon",
                Some("Gemini 4 Neon"),
                &["low", "medium", "high", "xhigh"],
            ),
            acp_entry_with_reasoning(
                "agy",
                "claude-opus-5-5",
                Some("Claude Opus 5.5"),
                &["low", "medium", "high"],
            ),
            acp_entry_with_reasoning(
                "agy",
                "gemini-pro-orchestrator",
                Some("Gemini Pro Orchestrator"),
                &["low"],
            ),
        ],
        true,
    );
    assert!(catalog.update_provider_model_context("agy", "gemini-4-neon", 1_048_576));
    assert!(catalog.update_provider_model_context("agy", "claude-opus-5-5", 1_000_000));
    assert!(catalog.update_provider_model_context("agy", "gemini-pro-orchestrator", 1_048_576));

    let mut updated_neon = acp_entry("agy", "gemini-4-neon", Some("Gemini 4 Neon v2"));
    updated_neon.input_modalities = vec!["text".to_owned(), "image".to_owned(), "audio".to_owned()];

    catalog.merge_provider_options(
        "agy",
        Some("gemini-pro-orchestrator"),
        vec![
            updated_neon,
            acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
            acp_entry(
                "agy",
                "gemini-pro-orchestrator",
                Some("Gemini Pro Orchestrator"),
            ),
            acp_entry("agy", "gemini-4-flash", Some("Gemini 4 Flash")),
        ],
        false,
    );

    let entries = catalog.cached();
    assert_eq!(entries.len(), 4);

    let neon = entries
        .iter()
        .find(|entry| entry.id == "gemini-4-neon")
        .expect("gemini-4-neon present");
    assert_eq!(neon.name.as_deref(), Some("Gemini 4 Neon v2"));
    assert_eq!(neon.input_modalities, vec!["text", "image", "audio"]);
    assert!(neon.reasoning);
    let neon_levels: Vec<&str> = neon
        .supported_reasoning_levels
        .iter()
        .map(|level| level.effort.as_str())
        .collect();
    assert_eq!(neon_levels, vec!["low", "medium", "high", "xhigh"]);
    assert_eq!(neon.context, Some(1_048_576));

    let opus = entries
        .iter()
        .find(|entry| entry.id == "claude-opus-5-5")
        .expect("claude-opus-5-5 present");
    assert!(opus.reasoning);
    let opus_levels: Vec<&str> = opus
        .supported_reasoning_levels
        .iter()
        .map(|level| level.effort.as_str())
        .collect();
    assert_eq!(opus_levels, vec!["low", "medium", "high"]);
    assert_eq!(opus.context, Some(1_000_000));

    let orchestrator = entries
        .iter()
        .find(|entry| entry.id == "gemini-pro-orchestrator")
        .expect("gemini-pro-orchestrator present");
    assert!(!orchestrator.reasoning);
    assert!(orchestrator.supported_reasoning_levels.is_empty());
    assert_eq!(orchestrator.context, Some(1_048_576));

    assert!(entries.iter().any(|entry| entry.id == "gemini-4-flash"));
    Ok(())
}

#[tokio::test]
async fn blocking_refresh_preserves_learned_acp_context_windows() -> Result<()> {
    let raw = r#"
[providers.agy]
protocol = "acp"
command = ["agy", "acp", "--stdio"]
"#;
    let config: LlmConfig = toml::from_str(raw)?;
    config.validate()?;

    let calls = Arc::new(AtomicUsize::new(0));
    let catalog = ModelCatalog::new_with_discovery(
        &config,
        Some(Arc::new(SequenceDiscovery::new(
            Arc::clone(&calls),
            vec![
                DiscoveryStep {
                    delay: Duration::ZERO,
                    result: Ok(vec![
                        acp_entry("agy", "gemini-4-neon", Some("Gemini 4 Neon")),
                        acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
                    ]),
                },
                DiscoveryStep {
                    delay: Duration::ZERO,
                    result: Ok(vec![
                        acp_entry("agy", "gemini-4-neon", Some("Gemini 4 Neon")),
                        acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
                    ]),
                },
                DiscoveryStep {
                    delay: Duration::ZERO,
                    result: Ok(vec![
                        acp_entry("agy", "gemini-4-neon", Some("Gemini 4 Neon")),
                        acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
                    ]),
                },
            ],
        ))),
    );

    catalog.refresh().await?;
    assert!(catalog.update_provider_model_context("agy", "gemini-4-neon", 1_048_576));
    assert!(catalog.update_provider_model_context("agy", "claude-opus-5-5", 1_000_000));

    // Blocking refresh replaces acp_entries from probe output; learned contexts
    // must survive.
    catalog.refresh().await?;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );
    assert_eq!(
        catalog.window_of_for("agy", "claude-opus-5-5"),
        Some(1_000_000)
    );

    // Also verify survival when live_acp is populated before a blocking refresh.
    catalog.merge_provider_options(
        "agy",
        Some("gemini-4-neon"),
        vec![
            acp_entry_with_reasoning("agy", "gemini-4-neon", Some("Gemini 4 Neon"), &["high"]),
            acp_entry("agy", "claude-opus-5-5", Some("Claude Opus 5.5")),
        ],
        false,
    );
    catalog.refresh().await?;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        catalog.window_of_for("agy", "gemini-4-neon"),
        Some(1_048_576)
    );
    assert_eq!(
        catalog.window_of_for("agy", "claude-opus-5-5"),
        Some(1_000_000)
    );
    Ok(())
}
