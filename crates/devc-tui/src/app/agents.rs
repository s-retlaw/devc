//! Agent diagnostics and sync workflows for [`App`]

use super::*;

impl App {
    pub(super) fn handle_agent_inspect_complete(
        &mut self,
        container_id: String,
        container_name: String,
        result: Result<Vec<AgentContainerPresence>, String>,
        persisted_sync: Option<Vec<AgentSyncResult>>,
    ) {
        self.loading = false;
        let previous_selected = self.agent_diagnostics_selected;
        // Snapshot previous sync results BEFORE clearing rows
        let previous: HashMap<AgentKind, (Option<AgentSyncResult>, bool)> = self
            .agent_diagnostics_rows
            .iter()
            .map(|r| (r.presence.agent, (r.last_sync.clone(), r.last_sync_forced)))
            .collect();
        self.agent_diagnostics_container_id = Some(container_id);
        self.agent_diagnostics_container_name = container_name.clone();
        self.agent_diagnostics_title = format!("Agent Diagnostics - {}", container_name);
        self.agent_diagnostics_rows.clear();
        self.agent_diagnostics_selected = 0;
        self.agent_diagnostics_table_state.select(Some(0));
        match result {
            Ok(presence_rows) => {
                // Build a lookup from persisted sync results (from devc up)
                let persisted_map: HashMap<AgentKind, AgentSyncResult> = persisted_sync
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| (r.agent, r))
                    .collect();
                self.agent_diagnostics_rows = presence_rows
                    .into_iter()
                    .map(|presence| {
                        let (last_sync, last_sync_forced) =
                            previous.get(&presence.agent).cloned().unwrap_or_else(|| {
                                // Fall back to persisted sync results from initial injection
                                let sync = persisted_map.get(&presence.agent).cloned();
                                (sync, false)
                            });
                        AgentPanelRow {
                            presence,
                            last_sync,
                            last_sync_forced,
                        }
                    })
                    .collect();
                if !self.agent_diagnostics_rows.is_empty() {
                    self.agent_diagnostics_selected =
                        previous_selected.min(self.agent_diagnostics_rows.len() - 1);
                    self.agent_diagnostics_table_state
                        .select(Some(self.agent_diagnostics_selected));
                }
            }
            Err(err) => {
                self.status_message = Some(format!("Agent inspect failed: {}", err));
            }
        }
        self.view = View::AgentDiagnostics;
    }

    pub(super) async fn handle_agent_sync_complete(
        &mut self,
        container_id: String,
        container_name: String,
        selection: AgentSyncSelection,
        result: Result<Vec<AgentSyncResult>, String>,
    ) {
        self.loading = false;
        match result {
            Ok(results) => {
                let mut total_warnings = 0usize;
                for res in &results {
                    total_warnings += res.warnings.len();
                    if let Some(row) = self
                        .agent_diagnostics_rows
                        .iter_mut()
                        .find(|r| r.presence.agent == res.agent)
                    {
                        row.last_sync = Some(res.clone());
                        row.last_sync_forced =
                            matches!(selection, AgentSyncSelection::ForceOnly(_));
                    }
                }
                if results.is_empty() {
                    self.status_message = Some("No agents were synced".to_string());
                } else if total_warnings > 0 {
                    self.status_message = Some(format!(
                        "Agent sync completed with {} warning(s)",
                        total_warnings
                    ));
                } else {
                    self.status_message = Some("Agent sync complete".to_string());
                }
            }
            Err(err) => {
                self.status_message = Some(format!("Agent sync failed: {}", err));
            }
        }

        self.spawn_agent_inspect(container_id, container_name).await;
    }

    pub(super) async fn spawn_agent_inspect(
        &mut self,
        container_id: String,
        container_name: String,
    ) {
        self.loading = true;
        let manager = Arc::clone(&self.manager);
        let tx = self.async_event_tx.clone();
        tokio::spawn(async move {
            let mgr = manager.read().await;
            let result = mgr
                .inspect_agents_for_container(&container_id)
                .await
                .map_err(|e| e.to_string());
            // Load persisted sync results from container state metadata
            let persisted_sync = mgr
                .get(&container_id)
                .await
                .ok()
                .flatten()
                .and_then(|cs| cs.metadata.get("agent_sync_results").cloned())
                .and_then(|json| serde_json::from_str::<Vec<AgentSyncResult>>(&json).ok());
            drop(mgr);
            let _ = tx.send(AsyncEvent::AgentInspectComplete {
                container_id,
                container_name,
                result,
                persisted_sync,
            });
        });
    }

    pub(super) async fn open_agent_manager_for_selected_container(&mut self) {
        if self.loading || self.container_op.is_some() {
            self.status_message = Some("Another operation is already in progress".to_string());
            return;
        }

        let Some(container) = self.selected_container().cloned() else {
            self.status_message = Some("No container selected".to_string());
            return;
        };

        if container.status != DevcContainerStatus::Running {
            self.status_message = Some("Container must be running to manage agents".to_string());
            return;
        }

        self.status_message = Some(format!("Inspecting agents for '{}'...", container.name));
        self.spawn_agent_inspect(container.id.clone(), container.name.clone())
            .await;
    }

    pub(super) async fn sync_agents_for_selection(
        &mut self,
        container_id: String,
        container_name: String,
        selection: AgentSyncSelection,
    ) {
        if self.loading || self.container_op.is_some() {
            self.status_message = Some("Another operation is already in progress".to_string());
            return;
        }
        self.loading = true;
        self.status_message = Some(format!("Syncing agents for '{}'...", container_name));
        let manager = Arc::clone(&self.manager);
        let tx = self.async_event_tx.clone();
        let container_id_for_event = container_id.clone();
        let container_name_for_event = container_name.clone();
        let selection_for_event = selection.clone();
        tokio::spawn(async move {
            let result = manager
                .read()
                .await
                .setup_agents_for_container_filtered(&container_id, selection)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(AsyncEvent::AgentSyncComplete {
                container_id: container_id_for_event,
                container_name: container_name_for_event,
                selection: selection_for_event,
                result,
            });
        });
    }

    pub(super) async fn sync_selected_agent_from_popup(&mut self) {
        let Some(container_id) = self.agent_diagnostics_container_id.clone() else {
            self.status_message = Some("No active container for agent sync".to_string());
            return;
        };
        if self.agent_diagnostics_rows.is_empty() {
            self.status_message = Some("No agents available to sync".to_string());
            return;
        }
        let idx = self
            .agent_diagnostics_selected
            .min(self.agent_diagnostics_rows.len().saturating_sub(1));
        let row = self.agent_diagnostics_rows[idx].presence.clone();
        let selection = if row.enabled_explicit == Some(false) {
            AgentSyncSelection::ForceOnly(vec![row.agent])
        } else if row.enabled_effective {
            AgentSyncSelection::Only(vec![row.agent])
        } else {
            self.status_message = Some(format!(
                "{} is currently disabled (not explicitly enabled).",
                row.agent
            ));
            return;
        };
        self.sync_agents_for_selection(
            container_id,
            self.agent_diagnostics_container_name.clone(),
            selection,
        )
        .await;
    }

    pub(super) async fn sync_enabled_agents_from_popup(&mut self) {
        let Some(container_id) = self.agent_diagnostics_container_id.clone() else {
            self.status_message = Some("No active container for agent sync".to_string());
            return;
        };
        self.sync_agents_for_selection(
            container_id,
            self.agent_diagnostics_container_name.clone(),
            AgentSyncSelection::EnabledOnly,
        )
        .await;
    }
}
