//! The one place a model pick is applied. Both the between-runs dispatch and
//! the mid-run request handler route through here, so a switch submitted
//! while a turn is in flight takes the same path as one submitted at rest:
//! resolve the Default sentinel, swap model/effort/speed together, persist,
//! and report what the session will actually send.

use houyicoder_config::served_models::cached_ids;
use houyicoder_config::{DEFAULT_BASE_URL, ModelSection, load_model_section_with_source};
use houyicoder_core::agent::{InferenceConfig, Runner};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::model::{
    AppliedModel, EffectiveFrom, ModelApplyResult, ModelCatalog, ModelCatalogEntry, ModelChoice,
    PersistenceOutcome, ResolvedModel, SpeedMode,
};
use houyicoder_protocol::llm::EffortLevel;

use super::Server;
use crate::composition::persist_model_pick;
use houyicoder_core::agent::resolve_applied_effort;
use tokio::task::spawn_blocking;

/// A model pick the host is about to apply, in the terms the wire carries it.
pub(super) struct ModelSelection {
    /// None = the Default sentinel, resolved by the host.
    pub model: Option<String>,
    /// None = the user left effort on auto (follow the resolution chain).
    pub effort: Option<EffortLevel>,
    /// Whether the user touched effort in the picker this time, which the
    /// persistence rule needs (a level equal to the model default is not
    /// written).
    pub effort_toggled: bool,
    /// None = the pick did not express a speed preference, so the session's
    /// current tier stands unless the target model cannot serve it.
    pub speed: Option<SpeedMode>,
    /// Whether a run is in flight when this pick lands.
    pub effective_from: EffectiveFrom,
}

impl ModelSelection {
    /// The same pick carrying the effective level the model will run: what
    /// is persisted must be what runs, never the pre-clamp request.
    fn for_effort(&self, effort: Option<EffortLevel>) -> ModelSelection {
        ModelSelection {
            model: self.model.clone(),
            effort,
            effort_toggled: self.effort_toggled,
            speed: self.speed,
            effective_from: self.effective_from,
        }
    }
}

impl Server {
    /// Apply a model pick: model, effort and speed move together, and the
    /// reply describes what the next request will carry.
    ///
    /// The Default sentinel resolves to the built-in constant rather than
    /// the settings id, because that id is the selection this pick replaces.
    pub(super) async fn apply_model_selection(
        &self,
        selection: ModelSelection,
    ) -> ModelApplyResult {
        let selected = match selection.model.as_deref() {
            Some(id) => ModelChoice::Explicit { id: id.to_string() },
            None => ModelChoice::Default,
        };
        let resolved = match &selected {
            ModelChoice::Default => houyicoder_config::resolve_default_model(),
            ModelChoice::Explicit { id } => id.clone(),
        };
        let capabilities = self.runner.display_capabilities(&resolved);
        let requested = selection
            .speed
            .unwrap_or_else(|| self.runner.active_speed());
        // A session in Fast mode that moves to a model with no fast tier drops
        // to Standard. The pick applies all three dimensions at once, and a
        // tier the model cannot serve is not one of them.
        let speed = if requested == SpeedMode::Fast && !capabilities.fast.is_available() {
            SpeedMode::Standard
        } else {
            requested
        };
        // The level the model will actually run: a pick above the levels the
        // model accepts clamps to the set's top, so the session state, the
        // reply, and the persisted value all carry the same effective level —
        // what is saved is what runs, never a level the model would clamp.
        let effective_effort =
            resolve_applied_effort(&resolved, selection.effort, self.runner.catalog_resolver());
        // Apply choice, model, effort and speed together under one write. The
        // selection intent is stored, not derived from id equality later, so
        // an explicit pick that resolves to the default id stays Explicit.
        // An auto pick (effort None) stays None in storage — the pane keeps
        // showing "auto", and each request resolves the default at call time
        // so a later default change still leads the session. A concrete pick
        // stores the resolved (ladder-narrowed) level so saved == what runs.
        self.runner.apply_inference(InferenceConfig {
            choice: selected.clone(),
            model: resolved.clone(),
            effort: selection.effort.and(effective_effort),
            speed,
        });

        let persistence = self
            .persist_pick(&selection.for_effort(effective_effort), &resolved, speed)
            .await;
        // A recap that resolves its model from the session follows this pick,
        // so the next summary runs on the model the session now sends.
        let recap_warnings = self.refresh_recap().await;
        for warning in &recap_warnings {
            self.notify_user(format!("{}: {}", warning.field, warning.reason));
        }
        ModelApplyResult {
            selected,
            applied: AppliedModel {
                id: self.runner.active_model(),
                effort: self.runner.resolve_applied_effort(),
                speed: self.runner.active_speed(),
            },
            effective_from: selection.effective_from,
            persistence,
        }
    }

    /// Persist the pick to settings.json and the session descriptor, reporting
    /// the outcome per destination. The session has already switched when
    /// this runs, so a write failure is a partial result, not a failed pick.
    /// Both writes run on the blocking pool so they do not block a Tokio
    /// worker; the serve loop awaits them, pausing this connection's other
    /// polls for the duration. The pause is bounded by the settings.json
    /// fsync (milliseconds on local disk); the run future is independent so
    /// no deadlock, and under I/O contention the pause grows but the run
    /// resumes once the write resolves.
    async fn persist_pick(
        &self,
        selection: &ModelSelection,
        resolved: &str,
        speed: SpeedMode,
    ) -> PersistenceOutcome {
        let settings_path = self.settings_path.clone();
        let model_input = selection.model.clone();
        let effort = selection.effort;
        let toggled = selection.effort_toggled;
        let store = self.descriptor_store.clone();
        // A server with no persistence backend at all runs a purely in-memory
        // session. Without a settings path or a descriptor store the pick is
        // applied with nothing to write, so the blocking task is not spawned.
        if settings_path.is_none() && store.is_none() {
            return PersistenceOutcome::Saved;
        }
        let session = self.session;
        let resolved = resolved.to_string();
        let writes = spawn_blocking(move || {
            let settings = match settings_path {
                Some(path) => {
                    persist_model_pick(&path, model_input.as_deref(), effort, toggled, speed)
                        .map_err(|e| e.to_string())
                }
                None => Ok(()),
            };
            let descriptor = Server::write_descriptor_model(store, session, &resolved);
            (settings, descriptor)
        })
        .await;
        // A panic in the write task leaves the outcomes unknown: report the
        // loss rather than guessing either way.
        let (settings, descriptor) = match writes {
            Ok(pair) => pair,
            Err(e) => {
                return PersistenceOutcome::Partial {
                    settings: Some(format!("persistence task failed: {e}")),
                    session_record: Some(format!("persistence task failed: {e}")),
                };
            }
        };
        if settings.is_ok() && descriptor.is_ok() {
            return PersistenceOutcome::Saved;
        }
        // Each destination names its own loss: a settings failure costs new
        // sessions the default, a descriptor failure costs this session its
        // resume.
        PersistenceOutcome::Partial {
            settings: settings.err(),
            session_record: descriptor.err(),
        }
    }

    /// Build the /model pane snapshot from the model section plus the live
    /// session. The settings read is file I/O, so it runs on the blocking
    /// pool so it does not block a Tokio worker. A panic in the mapping
    /// fails the reply as an internal error rather than crashing the serve
    /// loop or rendering an empty pane that would read as no models.
    pub(super) async fn model_catalog_snapshot(&self) -> Result<ModelCatalog, ProtocolError> {
        // A server with no settings backend builds the catalog from the
        // default section in memory. A server that owns a settings file reads
        // it on the blocking pool so the read never stalls a worker.
        let endpoint_custom = self
            .provider_facts
            .as_ref()
            .is_some_and(|facts| facts.base_url != DEFAULT_BASE_URL);
        let catalog = match self.settings_path.clone() {
            Some(settings_path) => {
                let runner = self.runner.clone();
                spawn_blocking(move || {
                    let (section, configured, _warnings) =
                        load_model_section_with_source(&settings_path);
                    Self::catalog_from_section(
                        &runner,
                        section,
                        configured,
                        endpoint_custom,
                        &cached_ids(),
                    )
                })
                .await
            }
            None => Ok(Self::catalog_from_section(
                &self.runner,
                ModelSection::default(),
                false,
                endpoint_custom,
                &cached_ids(),
            )),
        };
        catalog.map_err(|e| {
            ProtocolError::new(
                ErrorCategory::Internal,
                format!("model catalog build failed: {e}"),
                false,
            )
        })
    }

    /// The catalog rows and the Default resolution come from settings; the
    /// selection, the applied model and the Fast tier come from the runner.
    /// Settings never supply the selection: expressing what the session runs
    /// against the Default sentinel keeps the pane honest after a resume,
    /// when the descriptor model and the settings id can differ.
    fn catalog_from_section(
        runner: &Runner,
        section: ModelSection,
        catalog_configured: bool,
        endpoint_custom: bool,
        served: &[String],
    ) -> ModelCatalog {
        let applied_id = runner.active_model();
        let default_id = houyicoder_config::resolve_default_model();
        // The selection intent is stored state, not derived from id equality:
        // an explicit pick that resolved to the default id stays Explicit.
        let selected = runner.active_choice();
        let mut entries: Vec<ModelCatalogEntry> = section
            .catalog
            .into_iter()
            .map(|entry| ModelCatalogEntry {
                capabilities: runner.display_capabilities(&entry.id),
                id: entry.id,
                display_name: entry.display_name,
                description: entry.description,
                effort: entry.effort,
            })
            .collect();
        // The shipped catalog names one provider's models. On a different
        // endpoint with no configured catalog, the list the provider itself
        // reported is the honest set of choices; an empty cache leaves the
        // pane's configure-a-catalog state rather than guessing.
        if uses_served_catalog(catalog_configured, endpoint_custom, served) {
            entries = served
                .iter()
                .map(|id| ModelCatalogEntry {
                    capabilities: runner.display_capabilities(id),
                    id: id.clone(),
                    display_name: None,
                    description: None,
                    effort: None,
                })
                .collect();
        }
        // A session model that is not a catalog row - a --model flag, or a
        // resumed descriptor - still needs a row to sit on, or the pane has no
        // place to show the check and the cursor. Appending keeps the written
        // order untouched. The resolved default already occupies the Default
        // sentinel row, so an applied model equal to it needs no append: the
        // sentinel covers it, and a second bare row would duplicate it.
        if applied_id != default_id && !entries.iter().any(|entry| entry.id == applied_id) {
            entries.push(ModelCatalogEntry {
                capabilities: runner.display_capabilities(&applied_id),
                id: applied_id.clone(),
                display_name: None,
                description: None,
                effort: None,
            });
        }
        ModelCatalog {
            selected,
            applied: AppliedModel {
                id: applied_id,
                effort: runner.resolve_applied_effort(),
                speed: runner.active_speed(),
            },
            resolved_default: ResolvedModel {
                capabilities: runner.display_capabilities(&default_id),
                id: default_id,
            },
            effort_level: section.effort_level,
            entries,
        }
    }
}

/// Whether the pane should list the provider's served models instead of the
/// shipped catalog: when the endpoint is not the default one and the user
/// configured no catalog. An empty served list replaces the shipped catalog
/// with nothing, so the pane shows its configure-a-catalog state rather than
/// guessing models the endpoint does not serve.
fn uses_served_catalog(
    catalog_configured: bool,
    endpoint_custom: bool,
    _served: &[String],
) -> bool {
    !catalog_configured && endpoint_custom
}

#[cfg(test)]
mod tests;
