//! Keyboard and terminal event handling for [`App`]

use super::*;

impl App {
    /// Send a key event to the app for testing
    ///
    /// This delegates to the private `handle_key` method, allowing integration
    /// tests to simulate keystrokes without needing access to private internals.
    /// Not gated behind `#[cfg(test)]` because integration tests compile the
    /// library as an external crate where `cfg(test)` is false.
    pub async fn send_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> AppResult<()> {
        self.handle_key(code, modifiers).await
    }

    /// Open the rebuild confirmation dialog for the selected container.
    /// Returns early if not connected or no containers.
    pub(super) fn start_rebuild_dialog(&mut self) {
        if self.containers.is_empty() || !self.is_connected() {
            if !self.is_connected() {
                self.status_message = Some("Not connected to provider".to_string());
            }
            return;
        }
        let container = &self.containers[self.selected];
        if container.status.is_available() {
            self.status_message = Some("Use 'b' to build or 'u' to build and start".to_string());
            return;
        }
        if let Some(new_provider) = self.active_provider {
            let old_provider = container.provider;
            let provider_change = if old_provider != new_provider {
                Some((old_provider, new_provider))
            } else {
                None
            };

            self.rebuild_no_cache = false;
            self.dialog_focus = DialogFocus::Cancel;
            self.confirm_action = Some(ConfirmAction::Rebuild {
                id: container.id.clone(),
                provider_change,
            });
            self.view = View::Confirm;
        }
    }

    /// Open the build confirmation dialog for an Available (unregistered) entry.
    pub(super) fn start_build_dialog(&mut self) {
        if self.containers.is_empty() || !self.is_connected() {
            if !self.is_connected() {
                self.status_message = Some("Not connected to provider".to_string());
            }
            return;
        }

        let container = &self.containers[self.selected];
        if !container.status.is_available() {
            self.status_message = Some("Already registered — use 'u' or 'R'".to_string());
            return;
        }

        let id = container.id.clone();
        let config_path = container.config_path.clone();
        self.rebuild_no_cache = false;
        self.dialog_focus = DialogFocus::Cancel;
        self.confirm_action = Some(ConfirmAction::Build { id, config_path });
        self.view = View::Confirm;
    }

    /// Handle an event
    pub(super) async fn handle_event(&mut self, event: Event) -> AppResult<()> {
        match event {
            Event::Key(key) => {
                self.handle_key(key.code, key.modifiers).await?;
            }
            Event::Tick => {
                // Advance spinner frame when installing or operating
                if self.port_state.socat_installing
                    || self.container_op.is_some()
                    || (self.view == View::BuildOutput && !self.build_complete)
                {
                    self.spinner_frame = (self.spinner_frame + 1) % 10;
                }
                // Refresh container list periodically (only on Containers tab main view)
                if self.tab == Tab::Containers && self.view == View::Main && !self.loading {
                    self.refresh_containers().await?;
                }
                // Auto port forwarding: ensure detectors are running and poll for updates
                self.ensure_auto_port_detection().await;
                self.poll_auto_port_detectors().await;
            }
            Event::Resize(_, _) => {
                // Terminal will redraw automatically
            }
            Event::Mouse(_) => {
                // Mouse events not handled yet
            }
        }
        Ok(())
    }

    /// Handle key press
    pub(super) async fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> AppResult<()> {
        // Dismiss container operation spinner modal (Esc only)
        if self.container_op.is_some() && code == KeyCode::Esc {
            self.container_op = None;
            self.status_message = Some("Operation continues in background...".to_string());
            return Ok(());
        }

        // Expand Up operation output into full-screen BuildOutput view
        if matches!(&self.container_op, Some(ContainerOperation::Up { .. }))
            && code == KeyCode::Char('l')
        {
            // build_output already has Docker build logs via BuildProgress events.
            // Append any lifecycle/initializeCommand output that arrived before
            // the user pressed 'l' so the full picture is visible.
            for line in &self.up_output {
                self.build_output.push(line.clone());
            }
            self.build_output_scroll = 0;
            self.build_auto_scroll = true;
            self.build_complete = false;
            self.current_build_stage = None;
            self.last_stage_marker = None;
            self.up_output_expanded = true;
            self.view = View::BuildOutput;
            return Ok(());
        }

        // Cancel install if in progress (before global Ctrl+C handler)
        if self.port_state.socat_installing
            && ((code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL))
                || code == KeyCode::Esc)
        {
            self.port_state.socat_installing = false;
            self.status_message = Some("Install cancelled".to_string());
            return Ok(());
        }

        // Ctrl+C shows quit confirmation dialog
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            self.confirm_action = Some(ConfirmAction::QuitApp);
            self.view = View::Confirm;
            return Ok(());
        }

        // Handle confirmation dialog first
        if self.view == View::Confirm {
            let has_checkbox = matches!(
                self.confirm_action,
                Some(ConfirmAction::Rebuild { .. } | ConfirmAction::Build { .. })
            );

            match code {
                // Tab moves to next focusable element
                KeyCode::Tab => {
                    self.dialog_focus = match self.dialog_focus {
                        DialogFocus::Checkbox => DialogFocus::Confirm,
                        DialogFocus::Confirm => DialogFocus::Cancel,
                        DialogFocus::Cancel => {
                            if has_checkbox {
                                DialogFocus::Checkbox
                            } else {
                                DialogFocus::Confirm
                            }
                        }
                    };
                }
                // Shift+Tab moves to previous focusable element
                KeyCode::BackTab => {
                    self.dialog_focus = match self.dialog_focus {
                        DialogFocus::Checkbox => DialogFocus::Cancel,
                        DialogFocus::Confirm => {
                            if has_checkbox {
                                DialogFocus::Checkbox
                            } else {
                                DialogFocus::Cancel
                            }
                        }
                        DialogFocus::Cancel => DialogFocus::Confirm,
                    };
                }
                // Arrow keys: Right = next element, Left = previous (stop at edges)
                KeyCode::Right => {
                    self.dialog_focus = match self.dialog_focus {
                        DialogFocus::Checkbox => DialogFocus::Confirm,
                        DialogFocus::Confirm => DialogFocus::Cancel,
                        DialogFocus::Cancel => DialogFocus::Cancel,
                    };
                }
                KeyCode::Left => {
                    self.dialog_focus = match self.dialog_focus {
                        DialogFocus::Checkbox => DialogFocus::Checkbox,
                        DialogFocus::Confirm => {
                            if has_checkbox {
                                DialogFocus::Checkbox
                            } else {
                                DialogFocus::Confirm
                            }
                        }
                        DialogFocus::Cancel => DialogFocus::Confirm,
                    };
                }
                // Enter activates the focused element
                KeyCode::Enter => {
                    match self.dialog_focus {
                        DialogFocus::Checkbox => {
                            // Toggle checkbox
                            self.rebuild_no_cache = !self.rebuild_no_cache;
                        }
                        DialogFocus::Confirm => {
                            // Execute the action
                            if let Some(action) = self.confirm_action.take() {
                                self.execute_confirm_action(action).await?;
                            }
                            // Only return to Main if the action didn't change the view
                            if self.view == View::Confirm {
                                self.view = View::Main;
                            }
                        }
                        DialogFocus::Cancel => {
                            // Cancel
                            self.confirm_action = None;
                            self.rebuild_no_cache = false;
                            self.dialog_focus = DialogFocus::default();
                            self.view = View::Main;
                        }
                    }
                }
                // Space toggles checkbox if focused, otherwise acts like Enter
                KeyCode::Char(' ') => {
                    if self.dialog_focus == DialogFocus::Checkbox {
                        self.rebuild_no_cache = !self.rebuild_no_cache;
                    } else {
                        // Treat space like Enter for buttons
                        match self.dialog_focus {
                            DialogFocus::Confirm => {
                                if let Some(action) = self.confirm_action.take() {
                                    self.execute_confirm_action(action).await?;
                                }
                                if self.view == View::Confirm {
                                    self.view = View::Main;
                                }
                            }
                            DialogFocus::Cancel => {
                                self.confirm_action = None;
                                self.rebuild_no_cache = false;
                                self.dialog_focus = DialogFocus::default();
                                self.view = View::Main;
                            }
                            _ => {}
                        }
                    }
                }
                // Shortcut keys still work
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if let Some(action) = self.confirm_action.take() {
                        self.execute_confirm_action(action).await?;
                    }
                    if self.view == View::Confirm {
                        self.view = View::Main;
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.confirm_action = None;
                    self.rebuild_no_cache = false;
                    self.dialog_focus = DialogFocus::default();
                    self.view = View::Main;
                }
                _ => {}
            }
            return Ok(());
        }

        // Handle Help view
        if self.view == View::Help {
            // Any key returns to main view
            self.view = View::Main;
            return Ok(());
        }

        // Check discover mode FIRST - Esc/q should exit discover mode, not quit app
        if self.view == View::Main
            && self.tab == Tab::Containers
            && self.discover_mode
            && (code == KeyCode::Esc || code == KeyCode::Char('q'))
        {
            self.discover_mode = false;
            self.status_message = Some("Showing managed containers".to_string());
            return Ok(());
        }

        // View-specific exit handling (runs BEFORE global q/Esc)
        match (&self.view, code) {
            (View::Ports, KeyCode::Char('q') | KeyCode::Esc) => {
                self.exit_ports_view();
                return Ok(());
            }
            (View::ProviderDetail, KeyCode::Esc) if self.provider_detail_state.editing => {
                self.provider_detail_state.cancel_edit();
                return Ok(());
            }
            (View::BuildOutput, KeyCode::Char('q') | KeyCode::Esc)
                if self.build_complete || self.up_output_expanded =>
            {
                self.build_output.clear();
                self.build_output_scroll = 0;
                self.build_complete = false;
                self.build_auto_scroll = true;
                self.current_build_stage = None;
                self.last_stage_marker = None;
                self.up_output_expanded = false;
                self.view = View::Main;
                return Ok(());
            }
            _ => {}
        }

        // Global keys (work in any view)
        match code {
            KeyCode::Char('q') => {
                // Don't close BuildOutput view during active build (unless expanded from Up)
                if self.view == View::BuildOutput
                    && !self.build_complete
                    && !self.up_output_expanded
                {
                    return Ok(());
                }
                if self.view != View::Main {
                    self.cleanup_view_state();
                    self.view = View::Main;
                } else {
                    self.should_quit = true;
                }
                return Ok(());
            }
            KeyCode::Esc => {
                // Don't close BuildOutput view during active build (unless expanded from Up)
                if self.view == View::BuildOutput
                    && !self.build_complete
                    && !self.up_output_expanded
                {
                    return Ok(());
                }
                if self.view != View::Main {
                    self.cleanup_view_state();
                    self.view = View::Main;
                }
                return Ok(());
            }
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.view = View::Help;
                return Ok(());
            }
            // Tab switching with number keys (available in Main view and popup views)
            KeyCode::Char('1') if self.view == View::Main || self.is_popup_view() => {
                self.close_current_view();
                self.tab = Tab::Containers;
                return Ok(());
            }
            KeyCode::Char('2') if self.view == View::Main || self.is_popup_view() => {
                self.close_current_view();
                self.tab = Tab::Providers;
                return Ok(());
            }
            KeyCode::Char('3') if self.view == View::Main || self.is_popup_view() => {
                self.close_current_view();
                self.tab = Tab::Settings;
                return Ok(());
            }
            // Tab key cycles through tabs (in Main view and popup views)
            KeyCode::Tab if self.view == View::Main || self.is_popup_view() => {
                self.close_current_view();
                self.tab = match self.tab {
                    Tab::Containers => Tab::Providers,
                    Tab::Providers => Tab::Settings,
                    Tab::Settings => Tab::Containers,
                };
                return Ok(());
            }
            KeyCode::BackTab if self.view == View::Main || self.is_popup_view() => {
                self.close_current_view();
                self.tab = match self.tab {
                    Tab::Containers => Tab::Settings,
                    Tab::Providers => Tab::Containers,
                    Tab::Settings => Tab::Providers,
                };
                return Ok(());
            }
            _ => {}
        }

        // View/Tab-specific keys
        match self.view {
            View::Main => match self.tab {
                Tab::Containers => self.handle_containers_key(code, modifiers).await?,
                Tab::Providers => self.handle_providers_key(code, modifiers).await?,
                Tab::Settings => self.handle_settings_key(code, modifiers).await?,
            },
            View::ContainerDetail => self.handle_detail_key(code, modifiers).await?,
            View::ProviderDetail => self.handle_provider_detail_key(code, modifiers).await?,
            View::BuildOutput => self.handle_build_key(code, modifiers).await?,
            View::Logs => self.handle_logs_key(code, modifiers).await?,
            View::Ports => self.handle_ports_key(code, modifiers).await?,
            View::DiscoverDetail => match code {
                KeyCode::Char('j') | KeyCode::Down => {
                    self.discover_detail_scroll = self.discover_detail_scroll.saturating_add(1)
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.discover_detail_scroll = self.discover_detail_scroll.saturating_sub(1)
                }
                KeyCode::Char('a') => {
                    if let Some(container) =
                        self.discovered_containers.get(self.selected_discovered)
                    {
                        if container.source != DevcontainerSource::Devc {
                            self.dialog_focus = DialogFocus::Cancel;
                            self.confirm_action = Some(ConfirmAction::Adopt {
                                container_id: container.id.0.clone(),
                                container_name: container.name.clone(),
                                workspace_path: container.workspace_path.clone(),
                                source: container.source.clone(),
                                provider: container.provider,
                            });
                            self.view = View::Confirm;
                        }
                    }
                }
                _ => {}
            },
            View::AgentDiagnostics => match code {
                KeyCode::Char('j') | KeyCode::Down if !self.agent_diagnostics_rows.is_empty() => {
                    self.agent_diagnostics_selected =
                        (self.agent_diagnostics_selected + 1) % self.agent_diagnostics_rows.len();
                    self.agent_diagnostics_table_state
                        .select(Some(self.agent_diagnostics_selected));
                }
                KeyCode::Char('k') | KeyCode::Up if !self.agent_diagnostics_rows.is_empty() => {
                    self.agent_diagnostics_selected = self
                        .agent_diagnostics_selected
                        .checked_sub(1)
                        .unwrap_or(self.agent_diagnostics_rows.len() - 1);
                    self.agent_diagnostics_table_state
                        .select(Some(self.agent_diagnostics_selected));
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    self.agent_diagnostics_selected = 0;
                    self.agent_diagnostics_table_state.select(Some(0));
                }
                KeyCode::Char('G') | KeyCode::End if !self.agent_diagnostics_rows.is_empty() => {
                    self.agent_diagnostics_selected = self.agent_diagnostics_rows.len() - 1;
                    self.agent_diagnostics_table_state
                        .select(Some(self.agent_diagnostics_selected));
                }
                KeyCode::Char('r') => {
                    if let Some(container_id) = self.agent_diagnostics_container_id.clone() {
                        self.status_message = Some(format!(
                            "Refreshing agent status for '{}'...",
                            self.agent_diagnostics_container_name
                        ));
                        self.spawn_agent_inspect(
                            container_id,
                            self.agent_diagnostics_container_name.clone(),
                        )
                        .await;
                    }
                }
                KeyCode::Char('s') => {
                    self.sync_selected_agent_from_popup().await;
                }
                KeyCode::Char('A') => {
                    self.sync_enabled_agents_from_popup().await;
                }
                _ => {}
            },
            View::Shell => {} // Shell mode is handled in run() before event loop
            View::Help | View::Confirm => {} // Handled above
        }

        Ok(())
    }

    /// Handle Containers tab keys
    pub(super) async fn handle_containers_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        // Toggle discover mode with 'D'
        if code == KeyCode::Char('D') {
            if self.discover_mode {
                // Exit discover mode
                self.discover_mode = false;
                self.status_message = Some("Showing managed containers".to_string());
            } else {
                // Enter discover mode
                self.discover_mode = true;
                self.status_message = Some("Discovering containers...".to_string());
                self.refresh_discovered().await?;
                self.status_message = Some("Discover mode: showing all devcontainers".to_string());
            }
            return Ok(());
        }

        if self.discover_mode {
            // Discover mode key handling
            match code {
                // Navigation
                KeyCode::Char('j') | KeyCode::Down if !self.discovered_containers.is_empty() => {
                    self.selected_discovered =
                        (self.selected_discovered + 1) % self.discovered_containers.len();
                    self.discovered_table_state
                        .select(Some(self.selected_discovered));
                }
                KeyCode::Char('k') | KeyCode::Up if !self.discovered_containers.is_empty() => {
                    self.selected_discovered = self
                        .selected_discovered
                        .checked_sub(1)
                        .unwrap_or(self.discovered_containers.len() - 1);
                    self.discovered_table_state
                        .select(Some(self.selected_discovered));
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    self.selected_discovered = 0;
                    self.discovered_table_state.select(Some(0));
                }
                KeyCode::Char('G') | KeyCode::End if !self.discovered_containers.is_empty() => {
                    self.selected_discovered = self.discovered_containers.len() - 1;
                    self.discovered_table_state
                        .select(Some(self.selected_discovered));
                }
                // Adopt selected container
                KeyCode::Char('a') if !self.discovered_containers.is_empty() => {
                    let container = &self.discovered_containers[self.selected_discovered];
                    if container.source != DevcontainerSource::Devc {
                        self.dialog_focus = DialogFocus::Cancel;
                        self.confirm_action = Some(ConfirmAction::Adopt {
                            container_id: container.id.0.clone(),
                            container_name: container.name.clone(),
                            workspace_path: container.workspace_path.clone(),
                            source: container.source.clone(),
                            provider: container.provider,
                        });
                        self.view = View::Confirm;
                    } else {
                        self.status_message =
                            Some("Container is already managed by devc".to_string());
                    }
                }
                // Inspect selected container
                KeyCode::Enter if !self.discovered_containers.is_empty() => {
                    let container = &self.discovered_containers[self.selected_discovered];
                    let provider_type = container.provider;
                    let container_id = container.id.clone();
                    match create_provider(provider_type, self.manager.read().await.global_config())
                        .await
                    {
                        Ok(provider) => match provider.inspect(&container_id).await {
                            Ok(details) => {
                                self.discover_detail = Some(details);
                                self.discover_detail_scroll = 0;
                                self.view = View::DiscoverDetail;
                            }
                            Err(e) => {
                                self.status_message = Some(format!("Inspect failed: {}", e));
                            }
                        },
                        Err(e) => {
                            self.status_message = Some(format!("Provider error: {}", e));
                        }
                    }
                }
                // Refresh discovered containers
                KeyCode::Char('r') | KeyCode::F(5) => {
                    self.refresh_discovered().await?;
                    self.status_message = Some("Refreshed discovered containers".to_string());
                }
                _ => {}
            }
        } else {
            // Normal (managed) mode key handling
            match code {
                // Navigation
                KeyCode::Char('j') | KeyCode::Down if !self.containers.is_empty() => {
                    let prev = self.selected;
                    self.selected = (self.selected + 1) % self.containers.len();
                    self.containers_table_state.select(Some(self.selected));
                    if self.selected != prev {
                        self.on_container_switch();
                    }
                }
                KeyCode::Char('k') | KeyCode::Up if !self.containers.is_empty() => {
                    let prev = self.selected;
                    self.selected = self
                        .selected
                        .checked_sub(1)
                        .unwrap_or(self.containers.len() - 1);
                    self.containers_table_state.select(Some(self.selected));
                    if self.selected != prev {
                        self.on_container_switch();
                    }
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    let prev = self.selected;
                    self.selected = 0;
                    self.containers_table_state.select(Some(0));
                    if self.selected != prev {
                        self.on_container_switch();
                    }
                }
                KeyCode::Char('G') | KeyCode::End if !self.containers.is_empty() => {
                    let prev = self.selected;
                    self.selected = self.containers.len() - 1;
                    self.containers_table_state.select(Some(self.selected));
                    if self.selected != prev {
                        self.on_container_switch();
                    }
                }

                // Actions
                KeyCode::Enter if !self.containers.is_empty() => {
                    self.view = View::ContainerDetail;
                    self.container_detail = None;
                    self.container_detail_scroll = 0;
                    self.compose_state.selected_service = 0;
                    self.compose_state.services_table_state.select(Some(0));
                    self.fetch_compose_services().await;
                    self.fetch_container_detail().await;
                }
                KeyCode::Char('s') => {
                    self.toggle_selected().await?;
                }
                KeyCode::Char('u') => {
                    self.up_selected().await?;
                }
                KeyCode::Char('d') | KeyCode::Delete if !self.containers.is_empty() => {
                    let container = &self.containers[self.selected];
                    if container.status.is_available() {
                        self.status_message =
                            Some("Not registered — nothing to remove".to_string());
                    } else {
                        self.confirm_action = Some(ConfirmAction::Delete(container.id.clone()));
                        self.dialog_focus = DialogFocus::Cancel;
                        self.view = View::Confirm;
                    }
                }
                KeyCode::Char('f') if !self.containers.is_empty() => {
                    let container = &self.containers[self.selected];
                    if container.source != DevcontainerSource::Devc
                        && !container.status.is_available()
                    {
                        self.confirm_action = Some(ConfirmAction::Forget {
                            id: container.id.clone(),
                            name: container.name.clone(),
                        });
                        self.dialog_focus = DialogFocus::Cancel;
                        self.view = View::Confirm;
                    } else if container.source == DevcontainerSource::Devc {
                        self.status_message =
                            Some("Cannot forget devc-created containers".to_string());
                    }
                }
                KeyCode::Char('r') | KeyCode::F(5) => {
                    self.refresh_containers().await?;
                    self.status_message = Some("Refreshed".to_string());
                }
                KeyCode::Char('b') => {
                    self.start_build_dialog();
                }
                KeyCode::Char('R') => {
                    self.start_rebuild_dialog();
                }
                KeyCode::Char('p') if !self.containers.is_empty() => {
                    // Enter port forwarding view for selected container
                    let container = self.containers[self.selected].clone();
                    self.enter_ports_view(&container).await?;
                }
                KeyCode::Char('a') => {
                    self.open_agent_manager_for_selected_container().await;
                }
                #[cfg(unix)]
                KeyCode::Char('S') if !self.containers.is_empty() => {
                    let container = self.containers[self.selected].clone();
                    self.enter_shell_mode(&container).await?;
                }
                #[cfg(not(unix))]
                KeyCode::Char('S') => {
                    self.status_message = Some("Shell not supported on this platform".to_string());
                }

                _ => {}
            }
        }
        Ok(())
    }

    /// Handle Providers tab keys
    pub(super) async fn handle_providers_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        match code {
            // Navigation
            KeyCode::Char('j') | KeyCode::Down if !self.providers.is_empty() => {
                self.selected_provider = (self.selected_provider + 1) % self.providers.len();
                self.providers_table_state
                    .select(Some(self.selected_provider));
            }
            KeyCode::Char('k') | KeyCode::Up if !self.providers.is_empty() => {
                self.selected_provider = self
                    .selected_provider
                    .checked_sub(1)
                    .unwrap_or(self.providers.len() - 1);
                self.providers_table_state
                    .select(Some(self.selected_provider));
            }

            // Open provider detail/configuration
            KeyCode::Enter if !self.providers.is_empty() => {
                // Reset provider detail state and enter detail view
                self.provider_detail_state = ProviderDetailState::new();
                self.view = View::ProviderDetail;
            }

            // Set as active provider - show confirmation dialog
            KeyCode::Char(' ') | KeyCode::Char('a') if !self.providers.is_empty() => {
                let new_provider = self.providers[self.selected_provider].provider_type;
                // Only show confirmation if it's a different provider
                if self.active_provider != Some(new_provider) {
                    self.dialog_focus = DialogFocus::Cancel;
                    self.confirm_action = Some(ConfirmAction::SetDefaultProvider(new_provider));
                    self.view = View::Confirm;
                }
            }

            // Save changes (for socket path edits)
            KeyCode::Char('s') => {
                let docker_socket = self.config.providers.docker.socket.clone();
                let podman_socket = self.config.providers.podman.socket.clone();
                match GlobalConfig::update_atomically(|cfg| {
                    cfg.providers.docker.socket = docker_socket;
                    cfg.providers.podman.socket = podman_socket;
                }) {
                    Err(e) => {
                        self.status_message = Some(format!("Failed to save: {}", e));
                    }
                    Ok(updated) => {
                        self.config = updated;
                        self.sync_manager_config_from_app().await;
                        self.status_message = Some("Provider settings saved".to_string());
                    }
                }
            }

            // Retry connection
            KeyCode::Char('c') if !self.is_connected() => {
                self.retry_connection().await?;
            }

            _ => {}
        }
        Ok(())
    }

    /// Handle Provider Detail view keys
    pub(super) async fn handle_provider_detail_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        let provider = &self.providers[self.selected_provider];
        let provider_type = provider.provider_type;

        if self.provider_detail_state.editing {
            // In edit mode
            match code {
                KeyCode::Enter => {
                    if let Some(new_value) = self.provider_detail_state.confirm_edit() {
                        // Update the socket path in config
                        match provider_type {
                            ProviderType::Docker => {
                                self.config.providers.docker.socket = new_value.clone();
                                self.providers[self.selected_provider].socket = new_value;
                            }
                            ProviderType::Podman => {
                                self.config.providers.podman.socket = new_value.clone();
                                self.providers[self.selected_provider].socket = new_value;
                            }
                        }
                        self.status_message =
                            Some("Socket path updated. Press 's' to save.".to_string());
                    }
                }
                KeyCode::Esc => {
                    self.provider_detail_state.cancel_edit();
                }
                KeyCode::Backspace => {
                    self.provider_detail_state.delete_char();
                }
                KeyCode::Left => {
                    self.provider_detail_state.move_cursor_left();
                }
                KeyCode::Right => {
                    self.provider_detail_state.move_cursor_right();
                }
                KeyCode::Char(c) => {
                    self.provider_detail_state.insert_char(c);
                }
                _ => {}
            }
        } else {
            // Navigation mode
            match code {
                // Edit socket path
                KeyCode::Char('e') | KeyCode::Enter => {
                    let current_socket = self.providers[self.selected_provider].socket.clone();
                    self.provider_detail_state.start_edit(&current_socket);
                }

                // Test connection by checking if the socket exists
                KeyCode::Char('t') => {
                    self.status_message = Some("Testing connection...".to_string());
                    self.provider_detail_state.clear_connection_status();

                    let socket_path = &self.providers[self.selected_provider].socket;
                    let socket_exists = std::path::Path::new(socket_path).exists();

                    if socket_exists {
                        // Try to list containers as a connectivity test
                        match self.manager.read().await.list().await {
                            Ok(_) => {
                                self.provider_detail_state.set_connection_result(true, None);
                                self.providers[self.selected_provider].connected = true;
                                self.status_message = Some("Connection successful!".to_string());
                            }
                            Err(e) => {
                                self.provider_detail_state
                                    .set_connection_result(false, Some(e.to_string()));
                                self.providers[self.selected_provider].connected = false;
                                self.status_message = Some(format!("Connection failed: {}", e));
                            }
                        }
                    } else {
                        let msg = format!("Socket not found: {}", socket_path);
                        self.provider_detail_state
                            .set_connection_result(false, Some(msg.clone()));
                        self.providers[self.selected_provider].connected = false;
                        self.status_message = Some(msg);
                    }
                }

                // Set as active provider - show confirmation dialog
                KeyCode::Char('a') | KeyCode::Char(' ') => {
                    let new_provider = self.providers[self.selected_provider].provider_type;
                    // Only show confirmation if it's a different provider
                    if self.active_provider != Some(new_provider) {
                        self.dialog_focus = DialogFocus::Cancel;
                        self.confirm_action = Some(ConfirmAction::SetDefaultProvider(new_provider));
                        self.view = View::Confirm;
                    }
                }

                // Save changes
                KeyCode::Char('s') => {
                    let docker_socket = self.config.providers.docker.socket.clone();
                    let podman_socket = self.config.providers.podman.socket.clone();
                    match GlobalConfig::update_atomically(|cfg| {
                        cfg.providers.docker.socket = docker_socket;
                        cfg.providers.podman.socket = podman_socket;
                    }) {
                        Err(e) => {
                            self.status_message = Some(format!("Failed to save: {}", e));
                        }
                        Ok(updated) => {
                            self.config = updated;
                            self.sync_manager_config_from_app().await;
                            self.provider_detail_state.dirty = false;
                            self.status_message = Some("Provider settings saved".to_string());
                        }
                    }
                }

                _ => {}
            }
        }
        Ok(())
    }

    /// Handle Settings tab keys
    pub(super) async fn handle_settings_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        if self.settings_state.editing {
            // In edit mode
            match code {
                KeyCode::Enter => {
                    self.settings_state.confirm_edit();
                }
                KeyCode::Esc => {
                    self.settings_state.cancel_edit();
                }
                KeyCode::Backspace => {
                    self.settings_state.delete_char();
                }
                KeyCode::Left => {
                    self.settings_state.move_cursor_left();
                }
                KeyCode::Right => {
                    self.settings_state.move_cursor_right();
                }
                KeyCode::Char(c) => {
                    self.settings_state.insert_char(c);
                }
                _ => {}
            }
        } else {
            // Navigation mode
            match code {
                KeyCode::Char('j') | KeyCode::Down => {
                    self.settings_state.move_down();
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.settings_state.move_up();
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    if let Some(msg) = self.settings_state.start_edit() {
                        self.status_message = Some(msg);
                    }
                }
                KeyCode::Char('s') => {
                    // Save settings
                    let draft = self.settings_state.draft.clone();
                    let availability = self.settings_state.agent_availability.clone();
                    match GlobalConfig::update_atomically(|cfg| {
                        let mut state = SettingsState::new(cfg);
                        state.draft = draft.clone();
                        state.agent_availability = availability.clone();
                        state.apply_to_config(cfg);
                    }) {
                        Err(e) => {
                            self.status_message = Some(format!("Failed to save: {}", e));
                        }
                        Ok(updated) => {
                            self.config = updated;
                            self.sync_manager_config_from_app().await;
                            self.status_message = Some("Settings saved".to_string());
                            self.settings_state.saved = self.settings_state.draft.clone();
                        }
                    }
                }
                KeyCode::Char('r') => {
                    // Reset to saved values
                    self.settings_state.reset_from_config(&self.config);
                    let availability = devc_core::agents::host_agent_availability(&self.config);
                    self.settings_state
                        .apply_agent_host_availability(&availability, &self.config);
                    self.status_message = Some("Settings reset to saved values".to_string());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Move compose service selection by delta (positive = down, negative = up)
    pub(super) fn move_compose_service_selection(&mut self, delta: isize) {
        if let Some(container) = self.selected_container() {
            let container_id = container.id.clone();
            if let Some(services) = self.compose_state.services.get(&container_id) {
                if !services.is_empty() {
                    let len = services.len();
                    let current = self.compose_state.selected_service as isize;
                    self.compose_state.selected_service =
                        ((current + delta).rem_euclid(len as isize)) as usize;
                    self.compose_state
                        .services_table_state
                        .select(Some(self.compose_state.selected_service));
                }
            }
        }
    }

    /// Handle container detail view keys
    pub(super) async fn handle_detail_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        let has_services = self
            .selected_container()
            .and_then(|c| self.compose_state.services.get(&c.id))
            .map(|s| !s.is_empty())
            .unwrap_or(false);

        match code {
            KeyCode::Char('j') | KeyCode::Down => {
                if has_services {
                    self.move_compose_service_selection(1);
                } else {
                    self.container_detail_scroll = self.container_detail_scroll.saturating_add(1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if has_services {
                    self.move_compose_service_selection(-1);
                } else {
                    self.container_detail_scroll = self.container_detail_scroll.saturating_sub(1);
                }
            }
            KeyCode::Char('r') | KeyCode::F(5) => {
                // Refresh: invalidate cached services and re-fetch
                if let Some(container) = self.selected_container() {
                    let id = container.id.clone();
                    self.compose_state.services.remove(&id);
                }
                self.fetch_compose_services().await;
            }
            KeyCode::Char('s') => {
                self.toggle_selected().await?;
            }
            KeyCode::Char('u') => {
                self.up_selected().await?;
            }
            KeyCode::Char('l') => {
                self.fetch_logs().await?;
            }
            KeyCode::Char('b') => {
                self.start_build_dialog();
            }
            KeyCode::Char('R') => {
                self.start_rebuild_dialog();
            }
            #[cfg(unix)]
            KeyCode::Char('S') if !self.containers.is_empty() => {
                let container = self.containers[self.selected].clone();
                self.enter_shell_mode(&container).await?;
            }
            #[cfg(not(unix))]
            KeyCode::Char('S') => {
                self.status_message = Some("Shell not supported on this platform".to_string());
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle build output view keys
    pub(super) async fn handle_build_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        match code {
            KeyCode::Char('j') | KeyCode::Down
                if self.build_output_scroll < self.build_output.len().saturating_sub(1) =>
            {
                self.build_output_scroll += 1;
                self.build_auto_scroll = false; // User took control
            }
            KeyCode::Char('k') | KeyCode::Up if self.build_output_scroll > 0 => {
                self.build_output_scroll -= 1;
                self.build_auto_scroll = false;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.build_output_scroll = self.build_output.len().saturating_sub(1);
                self.build_auto_scroll = true; // Re-enable auto-scroll
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.build_output_scroll = 0;
                self.build_auto_scroll = false;
            }
            KeyCode::Char('c') => {
                // Copy all log lines to clipboard
                let content = self.build_output.join("\n");
                if let Err(e) = copy_to_clipboard(&content) {
                    self.status_message = Some(format!("Failed to copy: {}", e));
                } else {
                    self.status_message = Some(format!(
                        "Copied {} lines to clipboard",
                        self.build_output.len()
                    ));
                }
            }
            KeyCode::Char('q') | KeyCode::Esc
                // Build complete case handled by view-specific exit above global keys.
                // Here we only handle the in-progress cancellation case.
                if !self.build_complete =>
            {
                self.confirm_action = Some(ConfirmAction::CancelBuild);
                self.view = View::Confirm;
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle logs view keys with vim-like navigation
    pub(super) async fn handle_logs_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> AppResult<()> {
        let page_size = 20;

        match code {
            KeyCode::Char('j') | KeyCode::Down
                if self.logs_scroll < self.logs.len().saturating_sub(1) =>
            {
                self.logs_scroll += 1;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.logs_scroll = self.logs_scroll.saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.logs_scroll = 0;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.logs_scroll = self.logs.len().saturating_sub(1);
            }
            KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.logs_scroll =
                    (self.logs_scroll + page_size / 2).min(self.logs.len().saturating_sub(1));
            }
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.logs_scroll = self.logs_scroll.saturating_sub(page_size / 2);
            }
            KeyCode::PageDown => {
                self.logs_scroll =
                    (self.logs_scroll + page_size).min(self.logs.len().saturating_sub(1));
            }
            KeyCode::PageUp => {
                self.logs_scroll = self.logs_scroll.saturating_sub(page_size);
            }
            KeyCode::Char('r') | KeyCode::F(5) => {
                self.fetch_logs().await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle Port Forwarding view keys
    pub(super) async fn handle_ports_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
    ) -> AppResult<()> {
        match code {
            // Navigation
            KeyCode::Char('j') | KeyCode::Down => {
                self.port_state.select_next();
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.port_state.select_prev();
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.port_state.select_first();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.port_state.select_last();
            }

            // Forward selected port
            KeyCode::Char('f') => {
                if self.port_state.socat_installed != Some(true) {
                    self.status_message = Some("socat required - press 'i' to install".to_string());
                } else if let Some(port) = self.port_state.selected_port_info() {
                    if !port.is_forwarded {
                        let p = port.port;
                        self.forward_port(p).await?;
                    }
                }
            }

            // Stop forwarding
            KeyCode::Char('s') => {
                if let Some(port) = self.port_state.selected_port_info() {
                    if port.is_forwarded {
                        let p = port.port;
                        self.stop_forward(p).await;
                    }
                }
            }

            // Open in browser
            KeyCode::Char('o') => {
                if self.port_state.socat_installed != Some(true) {
                    self.status_message = Some("socat required - press 'i' to install".to_string());
                } else if let Some(port) = self.port_state.selected_port_info() {
                    if port.is_forwarded {
                        // Look up protocol from auto_forward_configs for this port
                        let protocol =
                            self.port_state
                                .provider_container_id
                                .as_ref()
                                .and_then(|cid| {
                                    self.port_state.auto_forward_configs.get(cid).and_then(
                                        |configs| {
                                            configs
                                                .iter()
                                                .find(|c| c.port == port.port)
                                                .and_then(|c| c.protocol.as_deref())
                                        },
                                    )
                                });
                        if let Err(e) = open_in_browser(port.port, protocol) {
                            self.status_message = Some(format!("Failed to open browser: {}", e));
                        }
                    } else {
                        self.status_message = Some("Port must be forwarded first".to_string());
                    }
                }
            }

            // Forward all
            KeyCode::Char('a') => {
                if self.port_state.socat_installed != Some(true) {
                    self.status_message = Some("socat required - press 'i' to install".to_string());
                } else {
                    let ports_to_forward: Vec<u16> = self
                        .port_state
                        .detected_ports
                        .iter()
                        .filter(|p| !p.is_forwarded)
                        .map(|p| p.port)
                        .collect();
                    for port in ports_to_forward {
                        self.forward_port(port).await?;
                    }
                }
            }

            // Toggle auto-forward all for this container
            KeyCode::Char('A') => {
                if let Some(ref cid) = self.port_state.provider_container_id {
                    let global_on = self.config.defaults.auto_forward_ports != Some(false);
                    if global_on {
                        self.status_message =
                            Some("Auto-forward all is enabled globally in Settings".to_string());
                    } else if self.port_state.auto_forward_all_containers.contains(cid) {
                        self.port_state.auto_forward_all_containers.remove(cid);
                        self.status_message = Some("Auto-forward all: OFF".to_string());
                    } else {
                        self.port_state
                            .auto_forward_all_containers
                            .insert(cid.clone());
                        self.status_message = Some("Auto-forward all: ON".to_string());
                    }
                }
            }

            // Stop all (none)
            KeyCode::Char('n') => {
                self.stop_all_forwards_for_container().await;
            }

            // Install socat
            KeyCode::Char('i')
                if self.port_state.socat_installed == Some(false)
                    && !self.port_state.socat_installing =>
            {
                self.install_socat_in_container();
            }

            _ => {}
        }
        Ok(())
    }
}
