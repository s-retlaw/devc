//! Async event dispatch, container lifecycle operations, refresh, and logs

use super::*;

impl App {
    /// Create a CliProvider for the given provider type.
    /// Handles toolbox environment detection for Podman.
    pub(super) async fn create_cli_provider(
        provider_type: ProviderType,
    ) -> std::result::Result<devc_provider::CliProvider, devc_provider::ProviderError> {
        match provider_type {
            ProviderType::Docker => devc_provider::CliProvider::new_docker().await,
            ProviderType::Podman => {
                if devc_provider::is_in_toolbox() {
                    if let Ok(p) = devc_provider::CliProvider::new_toolbox().await {
                        return Ok(p);
                    } // Fall through to regular podman
                }
                devc_provider::CliProvider::new_podman().await
            }
        }
    }

    /// Handle a unified async event from background tasks
    pub async fn handle_async_event(&mut self, event: AsyncEvent) -> AppResult<()> {
        match event {
            AsyncEvent::BuildProgress(line) => {
                self.handle_build_progress(line).await?;
            }
            AsyncEvent::BuildStage(stage) => {
                self.handle_build_stage(stage);
            }
            AsyncEvent::BuildFinished { success } => {
                self.handle_build_finished(success).await?;
            }
            AsyncEvent::PortDetected(update) => {
                self.port_state.handle_port_update(update);
            }
            AsyncEvent::OperationComplete(result) => {
                self.handle_operation_result(result).await?;
            }
            AsyncEvent::OperationProgress(msg) => {
                if let Some(ContainerOperation::Up { progress, .. }) = self.container_op.as_mut() {
                    *progress = msg.clone();
                    if self.up_output_expanded {
                        self.build_output.push(msg);
                    }
                }
            }
            AsyncEvent::UpOutput(line) => {
                self.up_output.push(line.clone());
                if self.up_output_expanded {
                    self.build_output.push(line);
                }
            }
            AsyncEvent::InstallResult(result) => {
                self.handle_install_result(result);
            }
            AsyncEvent::AgentInspectComplete {
                container_id,
                container_name,
                result,
                persisted_sync,
            } => {
                self.handle_agent_inspect_complete(
                    container_id,
                    container_name,
                    result,
                    persisted_sync,
                );
            }
            AsyncEvent::ReconnectComplete(result) => {
                self.handle_reconnect_complete(result).await?;
            }
            AsyncEvent::AgentSyncComplete {
                container_id,
                container_name,
                selection,
                result,
            } => {
                self.handle_agent_sync_complete(container_id, container_name, selection, result)
                    .await;
            }
        }
        Ok(())
    }

    /// Fetch compose services for the currently selected container
    pub(super) async fn fetch_compose_services(&mut self) {
        let container = match self.selected_container() {
            Some(c) => c.clone(),
            None => return,
        };

        // Only fetch for compose containers
        if container.compose_project.is_none() {
            return;
        }

        // Already cached
        if self.compose_state.services.contains_key(&container.id) {
            return;
        }

        self.compose_state.services_loading = true;

        // Load compose file paths from the devcontainer config
        let compose_info = {
            let core_container = match Container::from_config(&container.config_path) {
                Ok(c) => c,
                Err(_) => {
                    self.compose_state.services_loading = false;
                    return;
                }
            };
            let files = match core_container.compose_files() {
                Some(f) => f,
                None => {
                    self.compose_state.services_loading = false;
                    return;
                }
            };
            let project_name = core_container.compose_project_name();
            let workspace_path = core_container.workspace_path.clone();
            (files, project_name, workspace_path)
        };

        let (files, project_name, workspace_path) = compose_info;

        // Create a provider for the compose_ps call (use the container's own provider)
        let provider = match Self::create_cli_provider(container.provider).await {
            Ok(p) => p,
            Err(_) => {
                self.compose_state.services_loading = false;
                return;
            }
        };

        let file_strs: Vec<String> = files
            .iter()
            .map(|f| f.to_string_lossy().to_string())
            .collect();
        let file_refs: Vec<&str> = file_strs.iter().map(|s| s.as_str()).collect();

        match provider
            .compose_ps(&file_refs, &project_name, &workspace_path)
            .await
        {
            Ok(services) => {
                self.compose_state
                    .services
                    .insert(container.id.clone(), services);
            }
            Err(_) => {
                // Store empty vec so we don't retry
                self.compose_state
                    .services
                    .insert(container.id.clone(), Vec::new());
            }
        }

        self.compose_state.services_loading = false;
    }

    /// Fetch inspect details for the currently selected managed container
    pub(super) async fn fetch_container_detail(&mut self) {
        let container = match self.selected_container() {
            Some(c) => c.clone(),
            None => return,
        };

        // Need a provider container ID to inspect
        let provider_id = match &container.container_id {
            Some(id) => devc_provider::ContainerId(id.clone()),
            None => return,
        };

        let provider_type = container.provider;
        let config = self.config.clone();
        let provider = match create_provider(provider_type, &config).await {
            Ok(p) => p,
            Err(_) => return,
        };

        match provider.inspect(&provider_id).await {
            Ok(details) => {
                self.container_detail = Some(details);
            }
            Err(_) => {
                // Non-fatal — detail view still shows ContainerState info
            }
        }
    }

    /// Handle a single build progress message
    pub(super) async fn handle_build_progress(&mut self, line: String) -> AppResult<()> {
        self.build_output.push(line);

        Ok(())
    }

    pub(super) async fn handle_build_finished(&mut self, success: bool) -> AppResult<()> {
        if success {
            if self.current_build_stage != Some(BuildStage::Completed) {
                self.handle_build_stage(BuildStage::Completed);
            }
        } else if self.current_build_stage != Some(BuildStage::Failed) {
            self.handle_build_stage(BuildStage::Failed);
        }

        self.loading = false;
        self.build_complete = true;
        self.refresh_containers().await?;
        Ok(())
    }

    pub(super) fn handle_build_stage(&mut self, stage: BuildStage) {
        if self.last_stage_marker != Some(stage) {
            self.build_output.push(format!(
                "========== Stage: {} ==========",
                Self::build_stage_label(stage)
            ));
            self.last_stage_marker = Some(stage);
        }
        self.current_build_stage = Some(stage);
    }

    pub fn build_stage_label(stage: BuildStage) -> &'static str {
        match stage {
            BuildStage::Starting => "Start",
            BuildStage::StoppingContainer => "Stop",
            BuildStage::ProviderMigration => "Migrate",
            BuildStage::InitializeCommandHost => "Init",
            BuildStage::BuildingImage => "Build",
            BuildStage::CreatingContainer => "Create",
            BuildStage::StartingContainer => "Launch",
            BuildStage::LifecycleFeatureOnCreate => "Feat onCreate",
            BuildStage::LifecycleOnCreate => "onCreate",
            BuildStage::LifecycleFeatureUpdateContent => "Feat update",
            BuildStage::LifecycleUpdateContent => "Update",
            BuildStage::LifecycleFeaturePostCreate => "Feat postCreate",
            BuildStage::LifecyclePostCreate => "postCreate",
            BuildStage::SetupSsh => "SSH",
            BuildStage::InstallDotfiles => "Dotfiles",
            BuildStage::AgentSetup => "Agents",
            BuildStage::Completed => "Done",
            BuildStage::Failed => "Failed",
        }
    }

    /// Handle provider reconnection result from background task
    pub(super) async fn handle_reconnect_complete(
        &mut self,
        result: Result<(ProviderType, Box<dyn ContainerProvider>), String>,
    ) -> AppResult<()> {
        self.loading = false;
        match result {
            Ok((provider_type, provider)) => {
                {
                    let mut manager = self.manager.write().await;
                    manager.connect(provider);
                }

                self.active_provider = Some(provider_type);
                self.connection_error = None;

                for p in &mut self.providers {
                    p.connected = p.provider_type == provider_type;
                    p.is_active = p.provider_type == provider_type;
                }

                self.refresh_containers().await?;
                self.status_message = Some(format!("Connected to {}", provider_type));
            }
            Err(e) => {
                self.connection_error = Some(e.clone());
                self.status_message = Some(format!("Connection failed: {}", e));
            }
        }
        Ok(())
    }

    /// Spawn a background container operation with spinner feedback.
    ///
    /// Sets up `container_op`/`loading`/`spinner_frame`, optionally creates
    /// progress+output channels (bridged to the unified AsyncEvent channel),
    /// and spawns the work closure on a tokio task.
    pub(super) fn spawn_container_op<F, Fut>(
        &mut self,
        op: ContainerOperation,
        with_channels: bool,
        work: F,
    ) where
        F: FnOnce(
                Arc<RwLock<ContainerManager>>,
                Option<mpsc::UnboundedSender<String>>,
                Option<mpsc::UnboundedSender<String>>,
            ) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>>
            + Send,
    {
        self.container_op = Some(op.clone());
        self.loading = true;
        self.spinner_frame = 0;

        let tx = self.async_event_tx.clone();
        let manager = Arc::clone(&self.manager);

        let (progress_tx, output_tx) = if with_channels {
            self.up_output = Vec::new();

            let (ptx, mut prx) = mpsc::unbounded_channel::<String>();
            let (otx, mut orx) = mpsc::unbounded_channel::<String>();

            let fwd1 = tx.clone();
            tokio::spawn(async move {
                while let Some(msg) = prx.recv().await {
                    if fwd1.send(AsyncEvent::OperationProgress(msg)).is_err() {
                        break;
                    }
                }
            });
            let fwd2 = tx.clone();
            tokio::spawn(async move {
                while let Some(line) = orx.recv().await {
                    if fwd2.send(AsyncEvent::UpOutput(line)).is_err() {
                        break;
                    }
                }
            });

            (Some(ptx), Some(otx))
        } else {
            (None, None)
        };

        tokio::spawn(async move {
            match work(manager, progress_tx, output_tx).await {
                Ok(()) => {
                    let _ = tx.send(AsyncEvent::OperationComplete(ContainerOpResult::Success(
                        op,
                    )));
                }
                Err(e) => {
                    let _ = tx.send(AsyncEvent::OperationComplete(ContainerOpResult::Failed(
                        op,
                        e.to_string(),
                    )));
                }
            }
        });
    }

    /// Handle container operation result from background task
    pub(super) async fn handle_operation_result(
        &mut self,
        result: ContainerOpResult,
    ) -> AppResult<()> {
        if self.up_output_expanded {
            let final_line = match &result {
                ContainerOpResult::Success(op) => match op {
                    ContainerOperation::Up { name, .. } => {
                        format!("Up completed for {}", name)
                    }
                    _ => "Operation completed".to_string(),
                },
                ContainerOpResult::Failed(op, err) => match op {
                    ContainerOperation::Up { name, .. } => {
                        format!("Up failed for {}: {}", name, err)
                    }
                    _ => format!("Operation failed: {}", err),
                },
            };
            self.build_output.push(final_line);
            self.build_complete = true;
            self.up_output_expanded = false;
        }

        self.container_op = None;
        self.up_output.clear();

        let affected_id = match &result {
            ContainerOpResult::Success(op) | ContainerOpResult::Failed(op, _) => match op {
                ContainerOperation::Starting { id, .. }
                | ContainerOperation::Stopping { id, .. }
                | ContainerOperation::Deleting { id, .. }
                | ContainerOperation::Up { id, .. }
                | ContainerOperation::Adopting { id, .. }
                | ContainerOperation::Forgetting { id, .. } => Some(id.clone()),
            },
        };

        match result {
            ContainerOpResult::Success(ref op) => {
                let msg = match op {
                    ContainerOperation::Starting { name, .. } => format!("Started {}", name),
                    ContainerOperation::Stopping { name, .. } => format!("Stopped {}", name),
                    ContainerOperation::Deleting { name, .. } => format!("Deleted {}", name),
                    ContainerOperation::Up { name, .. } => format!("Up completed for {}", name),
                    ContainerOperation::Adopting { name, .. } => format!("Adopted {}", name),
                    ContainerOperation::Forgetting { name, .. } => {
                        format!("Forgot '{}' (container still running)", name)
                    }
                };
                self.status_message = Some(msg);
                if matches!(op, ContainerOperation::Adopting { .. }) {
                    self.discover_mode = false;
                }
            }
            ContainerOpResult::Failed(op, err) => {
                let msg = match &op {
                    ContainerOperation::Starting { name, .. } => {
                        format!("Start failed for {}: {}", name, err)
                    }
                    ContainerOperation::Stopping { name, .. } => {
                        format!("Stop failed for {}: {}", name, err)
                    }
                    ContainerOperation::Deleting { name, .. } => {
                        format!("Delete failed for {}: {}", name, err)
                    }
                    ContainerOperation::Up { name, .. } => {
                        format!("Up failed for {}: {}", name, err)
                    }
                    ContainerOperation::Adopting { name, .. } => {
                        format!("Adopt failed for {}: {}", name, err)
                    }
                    ContainerOperation::Forgetting { name, .. } => {
                        format!("Forget failed for {}: {}", name, err)
                    }
                };
                self.status_message = Some(msg);
            }
        }

        self.loading = false;
        self.refresh_containers().await?;

        // Invalidate cached compose services so status gets refreshed
        if let Some(id) = affected_id {
            self.compose_state.services.remove(&id);
        }
        // Re-fetch if still in detail view
        if self.view == View::ContainerDetail {
            self.fetch_compose_services().await;
        }

        Ok(())
    }

    /// Refresh container list
    pub(super) async fn refresh_containers(&mut self) -> AppResult<()> {
        // Capture the selected container's ID BEFORE replacing the list,
        // since self.selected is an index into the current (sorted) list.
        let prev_selected_id = self.containers.get(self.selected).map(|c| c.id.clone());

        self.containers = self.manager.read().await.list().await?;

        // Sync status for all registered containers
        for container in &self.containers {
            let _ = self.manager.read().await.sync_status(&container.id).await;
        }

        // Re-fetch after sync
        self.containers = self.manager.read().await.list().await?;

        // Append ephemeral Available entries for unregistered configs
        if let Some(ref dir) = self.workspace_dir {
            let unregistered = self
                .manager
                .read()
                .await
                .find_unregistered_configs(dir)
                .await;
            for (name, config_path, ws_path) in unregistered {
                self.containers
                    .push(make_available_entry(name, config_path, ws_path));
            }
        }

        self.sort_and_preserve_selection(prev_selected_id);

        // Invalidate stale compose_services entries for containers that no longer exist
        let container_ids: HashSet<String> = self.containers.iter().map(|c| c.id.clone()).collect();
        self.compose_state
            .services
            .retain(|id, _| container_ids.contains(id));

        Ok(())
    }

    /// Sort container list by status/name and preserve the selected container by ID.
    ///
    /// Called after any operation that may change container order (refresh, reconnect, etc.)
    pub(super) fn sort_and_preserve_selection(&mut self, prev_selected_id: Option<String>) {
        let prev_selected_id =
            prev_selected_id.or_else(|| self.containers.get(self.selected).map(|c| c.id.clone()));

        self.containers.sort_by(|a, b| {
            let status_ord = |s: DevcContainerStatus| -> u8 {
                match s {
                    DevcContainerStatus::Running => 0,
                    DevcContainerStatus::Building => 1,
                    DevcContainerStatus::Built => 2,
                    DevcContainerStatus::Created => 3,
                    DevcContainerStatus::Stopped => 4,
                    DevcContainerStatus::Configured => 5,
                    DevcContainerStatus::Failed => 6,
                    DevcContainerStatus::Available => 7,
                }
            };
            status_ord(a.status)
                .cmp(&status_ord(b.status))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });

        if let Some(prev_id) = prev_selected_id {
            if let Some(pos) = self.containers.iter().position(|c| c.id == prev_id) {
                self.selected = pos;
            }
        }

        if !self.containers.is_empty() && self.selected >= self.containers.len() {
            self.selected = self.containers.len() - 1;
        }
        if !self.containers.is_empty() {
            self.containers_table_state.select(Some(self.selected));
        }
    }

    /// Refresh discovered containers list
    pub(super) async fn refresh_discovered(&mut self) -> AppResult<()> {
        self.discovered_containers = self.manager.read().await.discover_all().await;

        // Ensure selected index is valid
        if !self.discovered_containers.is_empty()
            && self.selected_discovered >= self.discovered_containers.len()
        {
            self.selected_discovered = self.discovered_containers.len() - 1;
        }
        // Sync table state
        if !self.discovered_containers.is_empty() {
            self.discovered_table_state
                .select(Some(self.selected_discovered));
        }

        Ok(())
    }

    /// Toggle start/stop for selected container.
    ///
    /// Start is immediate; stop shows a confirmation dialog first.
    pub(super) async fn toggle_selected(&mut self) -> AppResult<()> {
        if self.containers.is_empty() || self.container_op.is_some() {
            return Ok(());
        }

        let container = &self.containers[self.selected];
        if container.status.is_available() {
            self.status_message = Some("Use 'u' to build first".to_string());
            return Ok(());
        }
        let id = container.id.clone();
        let name = container.name.clone();

        match container.status {
            DevcContainerStatus::Running => {
                // Show confirmation dialog before stopping
                self.dialog_focus = DialogFocus::Cancel;
                self.confirm_action = Some(ConfirmAction::Stop(id));
                self.view = View::Confirm;
            }
            DevcContainerStatus::Stopped | DevcContainerStatus::Created => {
                let op = ContainerOperation::Starting {
                    id: id.clone(),
                    name,
                };
                self.spawn_container_op(op, false, |mgr, _, _| async move {
                    mgr.read().await.start(&id).await?;
                    Ok(())
                });
            }
            _ => {
                self.status_message = Some("Cannot start/stop in current state".to_string());
            }
        }

        Ok(())
    }

    /// Run full up (build, create, start) for selected container
    pub(super) async fn up_selected(&mut self) -> AppResult<()> {
        if self.containers.is_empty() || self.container_op.is_some() {
            return Ok(());
        }

        // If this is an Available (unregistered) entry, register it first
        let is_available = self.containers[self.selected].status.is_available();
        if is_available {
            let config_path = self.containers[self.selected].config_path.clone();
            let result = self
                .manager
                .read()
                .await
                .init_from_config(&config_path)
                .await;
            match result {
                Ok(Some(_cs)) => {
                    // Refresh so the new registered entry replaces the ephemeral one
                    self.refresh_containers().await?;
                    // Find the newly registered entry by its config_path
                    if let Some(pos) = self
                        .containers
                        .iter()
                        .position(|c| c.config_path == config_path && !c.status.is_available())
                    {
                        self.selected = pos;
                        self.containers_table_state.select(Some(pos));
                    }
                    // Fall through to the normal up logic below
                }
                Ok(None) => {
                    // Already registered (race condition), just refresh
                    self.refresh_containers().await?;
                    return Ok(());
                }
                Err(e) => {
                    self.status_message = Some(format!("Failed to register: {}", e));
                    return Ok(());
                }
            }
        }

        let container = &self.containers[self.selected];
        let id = container.id.clone();
        let name = container.name.clone();

        let op = ContainerOperation::Up {
            id: id.clone(),
            name: name.clone(),
            progress: format!("Starting up {}...", name),
        };

        // Create a separate channel for Docker build output (shown in BuildOutput
        // view when the user presses 'l', not in the spinner).
        let (build_output_tx, mut build_output_rx) = mpsc::unbounded_channel::<String>();
        let build_fwd = self.async_event_tx.clone();
        tokio::spawn(async move {
            while let Some(line) = build_output_rx.recv().await {
                if build_fwd.send(AsyncEvent::BuildProgress(line)).is_err() {
                    break;
                }
            }
        });
        self.build_output.clear();

        self.spawn_container_op(op, true, move |mgr, progress_tx, output_tx| async move {
            mgr.read()
                .await
                .up_with_progress(
                    &id,
                    progress_tx.as_ref(),
                    output_tx.as_ref(),
                    Some(&build_output_tx),
                )
                .await?;
            Ok(())
        });

        Ok(())
    }

    /// Fetch logs for the selected container or companion service
    pub(super) async fn fetch_logs(&mut self) -> AppResult<()> {
        if self.containers.is_empty() {
            return Ok(());
        }

        let container = &self.containers[self.selected];

        // Check if we should fetch logs for a companion service
        let companion = if self.view == View::ContainerDetail {
            let container_id = container.id.clone();
            self.compose_state
                .services
                .get(&container_id)
                .and_then(|services| {
                    services
                        .get(self.compose_state.selected_service)
                        .and_then(|svc| {
                            // If this is the primary service, use normal log path
                            let is_primary =
                                container.compose_service.as_deref() == Some(&svc.service_name);
                            if is_primary {
                                None
                            } else {
                                Some((svc.container_id.clone(), svc.service_name.clone()))
                            }
                        })
                })
        } else {
            None
        };

        if let Some((svc_container_id, svc_name)) = companion {
            // Fetch logs directly from the provider for the companion service
            self.status_message = Some(format!("Loading logs for {}...", svc_name));
            self.loading = true;

            match Self::create_cli_provider(container.provider).await {
                Ok(provider) => {
                    let log_config = devc_provider::LogConfig {
                        follow: false,
                        stdout: true,
                        stderr: true,
                        tail: Some(1000),
                        timestamps: false,
                        since: None,
                        until: None,
                    };
                    match provider.logs(&svc_container_id, &log_config).await {
                        Ok(log_stream) => {
                            use tokio::io::AsyncBufReadExt;
                            let reader = tokio::io::BufReader::new(log_stream.stream);
                            let mut lines_reader = reader.lines();
                            let mut lines = Vec::new();
                            while let Ok(Some(line)) = lines_reader.next_line().await {
                                lines.push(line);
                            }
                            self.logs = lines;
                            self.logs_scroll = self.logs.len().saturating_sub(1);
                            self.compose_state.logs_service_name = Some(svc_name);
                            self.view = View::Logs;
                            self.status_message = Some(format!("{} log lines", self.logs.len()));
                        }
                        Err(e) => {
                            self.status_message = Some(format!("Failed to fetch logs: {}", e));
                        }
                    }
                }
                Err(e) => {
                    self.status_message = Some(format!("Failed to create provider: {}", e));
                }
            }

            self.loading = false;
            return Ok(());
        }

        // Normal path: fetch logs for the primary container
        if container.container_id.is_none() {
            self.status_message = Some("Container has not been created yet".to_string());
            return Ok(());
        }

        self.status_message = Some(format!("Loading logs for {}...", container.name));
        self.loading = true;
        self.compose_state.logs_service_name = None;

        match self
            .manager
            .read()
            .await
            .logs(&container.id, Some(1000))
            .await
        {
            Ok(lines) => {
                self.logs = lines;
                self.logs_scroll = self.logs.len().saturating_sub(1);
                self.view = View::Logs;
                self.status_message = Some(format!("{} log lines", self.logs.len()));
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to fetch logs: {}", e));
            }
        }

        self.loading = false;
        Ok(())
    }

    /// Execute a confirmed action
    pub(super) async fn execute_confirm_action(&mut self, action: ConfirmAction) -> AppResult<()> {
        match action {
            ConfirmAction::Delete(id) => {
                if self.container_op.is_some() {
                    return Ok(());
                }
                // Clean up any shell session for this container
                self.shell_state.shell_sessions.remove(&id);

                let name = self
                    .containers
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| id.clone());

                let op = ContainerOperation::Deleting {
                    id: id.clone(),
                    name,
                };
                self.spawn_container_op(op, false, |mgr, _, _| async move {
                    mgr.read().await.remove(&id, true).await?;
                    Ok(())
                });
            }
            ConfirmAction::Stop(id) => {
                if self.container_op.is_some() {
                    return Ok(());
                }
                // Clean up any shell session for this container
                self.shell_state.shell_sessions.remove(&id);

                let name = self
                    .containers
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| id.clone());

                let op = ContainerOperation::Stopping {
                    id: id.clone(),
                    name,
                };
                self.spawn_container_op(op, false, |mgr, _, _| async move {
                    mgr.read().await.stop(&id).await?;
                    Ok(())
                });
            }
            ConfirmAction::Rebuild { id, .. } => {
                self.loading = true;
                self.view = View::BuildOutput;
                self.build_output.clear();
                self.build_output_scroll = 0;
                self.build_auto_scroll = true;
                self.build_complete = false;
                self.current_build_stage = None;
                self.last_stage_marker = None;

                let event_tx = self.async_event_tx.clone();
                let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
                let (stage_tx, mut stage_rx) = mpsc::unbounded_channel();
                // Forward build progress to unified event channel
                let fwd_tx = event_tx.clone();
                tokio::spawn(async move {
                    while let Some(line) = progress_rx.recv().await {
                        if fwd_tx.send(AsyncEvent::BuildProgress(line)).is_err() {
                            break;
                        }
                    }
                });
                let fwd_stage_tx = event_tx.clone();
                tokio::spawn(async move {
                    while let Some(stage) = stage_rx.recv().await {
                        if fwd_stage_tx.send(AsyncEvent::BuildStage(stage)).is_err() {
                            break;
                        }
                    }
                });

                // Clone values for the background task
                let manager = Arc::clone(&self.manager);
                let no_cache = self.rebuild_no_cache;
                self.rebuild_no_cache = false;
                let done_tx = event_tx.clone();

                // Spawn background task for rebuild
                tokio::spawn(async move {
                    let _ = progress_tx.send("Starting rebuild...".to_string());
                    match manager
                        .read()
                        .await
                        .rebuild_with_progress(&id, no_cache, progress_tx.clone(), Some(stage_tx))
                        .await
                    {
                        Ok(()) => {
                            let _ = done_tx.send(AsyncEvent::BuildFinished { success: true });
                        }
                        Err(e) => {
                            let _ = progress_tx.send(format!("Error: Rebuild failed: {}", e));
                            let _ = done_tx.send(AsyncEvent::BuildFinished { success: false });
                        }
                    }
                });
            }
            ConfirmAction::Build { config_path, .. } => {
                // Register the Available entry
                let result = self
                    .manager
                    .read()
                    .await
                    .init_from_config(&config_path)
                    .await;
                let id = match result {
                    Ok(Some(cs)) => cs.id,
                    Ok(None) => {
                        self.status_message = Some("Already registered".to_string());
                        self.refresh_containers().await?;
                        return Ok(());
                    }
                    Err(e) => {
                        self.status_message = Some(format!("Failed to register: {}", e));
                        return Ok(());
                    }
                };

                // Refresh so the registered entry replaces the ephemeral one
                self.refresh_containers().await?;
                if let Some(pos) = self.containers.iter().position(|c| c.id == id) {
                    self.selected = pos;
                    self.containers_table_state.select(Some(pos));
                }

                // Switch to build output view
                self.loading = true;
                self.view = View::BuildOutput;
                self.build_output.clear();
                self.build_output_scroll = 0;
                self.build_auto_scroll = true;
                self.build_complete = false;
                self.current_build_stage = None;
                self.last_stage_marker = None;

                let event_tx = self.async_event_tx.clone();
                let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
                let (stage_tx, mut stage_rx) = mpsc::unbounded_channel();
                let fwd_tx = event_tx.clone();
                tokio::spawn(async move {
                    while let Some(line) = progress_rx.recv().await {
                        if fwd_tx.send(AsyncEvent::BuildProgress(line)).is_err() {
                            break;
                        }
                    }
                });
                let fwd_stage_tx = event_tx.clone();
                tokio::spawn(async move {
                    while let Some(stage) = stage_rx.recv().await {
                        if fwd_stage_tx.send(AsyncEvent::BuildStage(stage)).is_err() {
                            break;
                        }
                    }
                });

                let manager = Arc::clone(&self.manager);
                let no_cache = self.rebuild_no_cache;
                self.rebuild_no_cache = false;
                let done_tx = event_tx.clone();
                tokio::spawn(async move {
                    match manager
                        .read()
                        .await
                        .rebuild_with_progress(&id, no_cache, progress_tx.clone(), Some(stage_tx))
                        .await
                    {
                        Ok(()) => {
                            let _ = done_tx.send(AsyncEvent::BuildFinished { success: true });
                        }
                        Err(e) => {
                            let _ = progress_tx.send(format!("Error: Build failed: {}", e));
                            let _ = done_tx.send(AsyncEvent::BuildFinished { success: false });
                        }
                    }
                });
            }
            ConfirmAction::SetDefaultProvider(new_provider) => {
                let provider_name = match new_provider {
                    ProviderType::Docker => "Docker",
                    ProviderType::Podman => "Podman",
                };

                // Update active status in providers list
                for p in &mut self.providers {
                    p.is_active = p.provider_type == new_provider;
                }
                self.active_provider = Some(new_provider);

                // Update config
                self.config.defaults.provider = match new_provider {
                    ProviderType::Docker => "docker".to_string(),
                    ProviderType::Podman => "podman".to_string(),
                };

                // Save immediately
                let provider = self.config.defaults.provider.clone();
                match GlobalConfig::update_atomically(|cfg| {
                    cfg.defaults.provider = provider;
                }) {
                    Err(e) => {
                        self.status_message = Some(format!("Failed to save: {}", e));
                    }
                    Ok(updated) => {
                        self.config = updated;
                        self.sync_manager_config_from_app().await;
                        self.status_message =
                            Some(format!("{} set as default. Reconnecting...", provider_name));
                        self.loading = true;

                        // Spawn reconnection in background
                        let tx = self.async_event_tx.clone();
                        let config = self.config.clone();
                        tokio::spawn(async move {
                            let result = match create_provider(new_provider, &config).await {
                                Ok(provider) => Ok((new_provider, provider)),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = tx.send(AsyncEvent::ReconnectComplete(result));
                        });
                    }
                }
            }
            ConfirmAction::Adopt {
                container_id,
                container_name,
                workspace_path,
                source,
                provider,
            } => {
                if self.container_op.is_some() {
                    return Ok(());
                }
                let op = ContainerOperation::Adopting {
                    id: container_id.clone(),
                    name: container_name.clone(),
                };
                self.spawn_container_op(op, false, move |mgr, _, _| async move {
                    mgr.read()
                        .await
                        .adopt(&container_id, workspace_path.as_deref(), source, provider)
                        .await?;
                    Ok(())
                });
            }
            ConfirmAction::Forget { id, name } => {
                if self.container_op.is_some() {
                    return Ok(());
                }
                let op = ContainerOperation::Forgetting {
                    id: id.clone(),
                    name: name.clone(),
                };
                self.spawn_container_op(op, false, |mgr, _, _| async move {
                    mgr.read().await.forget(&id).await?;
                    Ok(())
                });
            }
            ConfirmAction::CancelBuild => {
                // Cancel the in-progress build and return to main view
                self.loading = false;
                self.build_complete = false;
                self.build_output.clear();
                self.build_output_scroll = 0;
                self.build_auto_scroll = true;
                self.current_build_stage = None;
                self.last_stage_marker = None;
                self.view = View::Main;
                self.status_message = Some("Build cancelled".to_string());
                self.refresh_containers().await?;
            }
            ConfirmAction::QuitApp => {
                self.should_quit = true;
            }
        }
        Ok(())
    }
}
