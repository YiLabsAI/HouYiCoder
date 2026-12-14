//! Tests for the catalog rows the /model pane receives.

use super::Server;
use super::uses_served_catalog;
use houyicoder_config::{ModelEntry, ModelSection};
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use std::sync::Arc;

/// The shipped catalog names one provider's models. A configured catalog
/// always wins, and a custom endpoint with no catalog replaces the shipped
/// list regardless of whether the served cache is populated.
#[test]
fn test_served_catalog_gate() {
    let served = vec!["gpt-4.1".to_string()];
    assert!(uses_served_catalog(false, true, &served));
    assert!(!uses_served_catalog(true, true, &served));
    assert!(!uses_served_catalog(false, false, &served));
    assert!(
        uses_served_catalog(false, true, &[]),
        "an uncached custom endpoint must still drop the shipped catalog"
    );
}

fn stub_runner() -> Runner {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    Runner::new(
        store,
        Arc::new(FakeProvider::text("stub")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "stub-model".into(),
            ..RunnerConfig::default()
        },
    )
}

fn section(catalog: &[&str]) -> ModelSection {
    ModelSection {
        catalog: catalog
            .iter()
            .map(|id| ModelEntry {
                id: (*id).to_string(),
                ..Default::default()
            })
            .collect(),
        ..ModelSection::default()
    }
}

/// On a custom endpoint with no configured catalog, the pane lists what the
/// provider reported instead of the shipped provider's models.
#[test]
fn test_served_models_replace_catalog() {
    let runner = stub_runner();
    let served = vec!["gpt-4.1".to_string(), "gpt-4.1-mini".to_string()];
    let catalog = Server::catalog_from_section(
        &runner,
        section(&["shipped-a", "shipped-b"]),
        false,
        true,
        &served,
    );
    let ids: Vec<&str> = catalog.entries.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-4.1", "gpt-4.1-mini", "stub-model"]);
    assert!(
        !ids.contains(&"shipped-a"),
        "the shipped catalog must not survive the substitution"
    );
}

/// A configured catalog wins even on a custom endpoint.
#[test]
fn test_configured_catalog_wins() {
    let runner = stub_runner();
    let catalog = Server::catalog_from_section(
        &runner,
        section(&["mine"]),
        true,
        true,
        &["gpt-4.1".to_string()],
    );
    let ids: Vec<&str> = catalog.entries.iter().map(|row| row.id.as_str()).collect();
    assert!(ids.contains(&"mine"));
    assert!(!ids.contains(&"gpt-4.1"));
}
