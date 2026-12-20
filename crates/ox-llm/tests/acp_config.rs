use std::sync::Arc;

use anyhow::Result;
use ox_llm::config::{AcpInstructionMode, AcpPermissionMode, AcpProcessMode, LlmConfig, Protocol};
use ox_llm::model_catalog::{ModelCatalog, ModelDiscovery, ModelDiscoveryFuture, ModelEntry};

struct FakeDiscovery {
    result: Result<Vec<ModelEntry>, String>,
}

impl ModelDiscovery for FakeDiscovery {
    fn discover<'a>(&'a self, _provider: &'a str) -> ModelDiscoveryFuture<'a> {
        let res = self.result.clone();
        Box::pin(async move { res.map_err(|msg| anyhow::anyhow!("{msg}")) })
    }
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
