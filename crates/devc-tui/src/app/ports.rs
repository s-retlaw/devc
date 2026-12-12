//! Port detection, socat installation, and port-forwarding lifecycle for [`App`]

use super::*;

impl App {
    /// Ensure auto port detection is running for all running containers that declare ports.
    ///
    /// Called on each tick. For each running container with a provider container ID,
    /// if no detector exists yet, load its devcontainer config and if it declares ports
    /// via `auto_forward_config()`, spawn a port detector and cache the config.
    /// Remove detectors for containers that have stopped.
    pub(super) async fn ensure_auto_port_detection(&mut self) {
        let running_container_ids: HashMap<String, String> = self
            .containers
            .iter()
            .filter(|c| c.status == DevcContainerStatus::Running)
            .filter_map(|c| {
                c.container_id
                    .as_ref()
                    .map(|cid| (cid.clone(), c.id.clone()))
            })
            .collect();

        // Remove detectors for containers that stopped
        let to_remove: Vec<String> = self
            .port_state
            .auto_port_detectors
            .keys()
            .filter(|cid| !running_container_ids.contains_key(*cid))
            .cloned()
            .collect();
        for cid in &to_remove {
            self.port_state.auto_port_detectors.remove(cid);
            self.port_state.auto_forward_configs.remove(cid);
            self.port_state.auto_runtime_args.remove(cid);
            self.port_state
                .auto_forwarded_ports
                .retain(|(c, _)| c != cid);
            self.port_state.auto_opened_ports.retain(|(c, _)| c != cid);
        }

        // Collect containers that need a new detector
        let needs_detector: Vec<(String, String)> = running_container_ids
            .iter()
            .filter(|(cid, _)| !self.port_state.auto_port_detectors.contains_key(*cid))
            .map(|(cid, did)| (cid.clone(), did.clone()))
            .collect();

        if needs_detector.is_empty() {
            return;
        }

        // Load configs and runtime args while holding the manager lock, then release it
        #[allow(clippy::type_complexity)]
        let configs_to_start: Vec<(
            String,
            ProviderType,
            (String, Vec<String>),
            Vec<devc_config::PortForwardConfig>,
        )> = {
            let manager = self.manager.read().await;
            let mut result = Vec::new();
            for (provider_cid, devc_id) in &needs_detector {
                let state = match manager.get(devc_id).await {
                    Ok(Some(s)) => s,
                    _ => continue,
                };
                let config = match manager.get_devcontainer_config(&state) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let auto_fwd = config.auto_forward_config();
                let has_auto_all = self
                    .port_state
                    .auto_forward_all_containers
                    .contains(provider_cid);
                let global_auto_forward = self.config.defaults.auto_forward_ports != Some(false);
                if !auto_fwd.is_empty() || has_auto_all || global_auto_forward {
                    let rt_args = manager
                        .runtime_args_for(&state)
                        .unwrap_or_else(|_| (state.provider.to_string(), vec![]));
                    result.push((provider_cid.clone(), state.provider, rt_args, auto_fwd));
                }
            }
            result
        };

        // Now spawn detectors (no lock held)
        for (provider_cid, container_provider_type, rt_args, auto_fwd) in configs_to_start {
            // Create a new provider instance for the background detector task.
            // We use CliProvider directly (same pattern as existing port detection code).
            let provider_arc: Arc<dyn ContainerProvider + Send + Sync> = {
                match Self::create_cli_provider(container_provider_type).await {
                    Ok(p) => Arc::new(p),
                    Err(_) => continue,
                }
            };

            let container_id = devc_provider::ContainerId::new(&provider_cid);
            let forwarded: HashSet<u16> = self
                .port_state
                .active_forwarders
                .keys()
                .filter(|(cid, _)| cid == &provider_cid)
                .map(|(_, port)| *port)
                .collect();

            let rx = spawn_port_detector(
                provider_arc,
                container_id,
                container_provider_type,
                forwarded,
            );
            self.port_state
                .auto_port_detectors
                .insert(provider_cid.clone(), rx);
            self.port_state
                .auto_forward_configs
                .insert(provider_cid.clone(), auto_fwd);
            self.port_state
                .auto_runtime_args
                .insert(provider_cid, rt_args);
        }
    }

    /// Poll auto port detectors and auto-forward matching ports.
    ///
    /// Called on each tick. Drains updates from all detectors. When a detected port
    /// matches an auto-forward config entry (and action != Ignore, and not already
    /// forwarded), spawns a forwarder.
    pub(super) async fn poll_auto_port_detectors(&mut self) {
        let global_auto_forward = self.config.defaults.auto_forward_ports != Some(false);
        let global_auto_open = self.config.defaults.auto_open_browser != Some(false);
        let cids: Vec<String> = self
            .port_state
            .auto_port_detectors
            .keys()
            .cloned()
            .collect();
        for cid in cids {
            let rx = match self.port_state.auto_port_detectors.get_mut(&cid) {
                Some(rx) => rx,
                None => continue,
            };

            while let Ok(update) = rx.try_recv() {
                let is_auto_all = self.port_state.auto_forward_all_containers.contains(&cid);
                let config = self
                    .port_state
                    .auto_forward_configs
                    .get(&cid)
                    .cloned()
                    .unwrap_or_default();

                for detected in &update.ports {
                    let matching_config = config.iter().find(|pfc| pfc.port == detected.port);

                    let should_forward = if let Some(pfc) = matching_config {
                        pfc.action != devc_config::AutoForwardAction::Ignore
                    } else {
                        is_auto_all || global_auto_forward
                    };

                    if !should_forward {
                        continue;
                    }

                    let key = (cid.clone(), detected.port);
                    if self.port_state.auto_forwarded_ports.contains(&key) {
                        continue;
                    }
                    if self.port_state.active_forwarders.contains_key(&key) {
                        self.port_state.auto_forwarded_ports.insert(key);
                        continue;
                    }

                    // Auto-forward this port
                    let (rt_prog, rt_prefix) = self
                        .port_state
                        .auto_runtime_args
                        .get(&cid)
                        .cloned()
                        .unwrap_or_else(|| ("docker".to_string(), vec![]));
                    match spawn_forwarder(
                        rt_prog,
                        rt_prefix,
                        cid.clone(),
                        detected.port,
                        detected.port,
                    )
                    .await
                    {
                        Ok(forwarder) => {
                            self.port_state
                                .active_forwarders
                                .insert(key.clone(), forwarder);
                            self.port_state.auto_forwarded_ports.insert(key.clone());
                            // Notify is the default for ports with no explicit action — the
                            // user sees a status line and gets the port forwarded, no browser.
                            // `auto_open_browser` is a kill-switch on explicit OpenBrowser /
                            // OpenBrowserOnce configs, not a "open every port" promoter.
                            let configured_action = matching_config.map(|pfc| &pfc.action);
                            let show_notify = matches!(
                                configured_action,
                                None | Some(devc_config::AutoForwardAction::Notify)
                            );
                            if show_notify {
                                let label = matching_config.and_then(|pfc| pfc.label.as_ref());
                                let msg = if let Some(label) = label {
                                    format!(
                                        "Auto-forwarded port {} ({}) (localhost:{})",
                                        detected.port, label, detected.port
                                    )
                                } else {
                                    format!(
                                        "Auto-forwarded port {} (localhost:{})",
                                        detected.port, detected.port
                                    )
                                };
                                self.status_message = Some(msg);
                            }
                            let decision = crate::port_state::browser_open_decision(
                                configured_action,
                                global_auto_open,
                                self.port_state.auto_opened_ports.contains(&key),
                            );
                            let protocol = matching_config.and_then(|pfc| pfc.protocol.as_deref());
                            match decision {
                                crate::port_state::BrowserOpenDecision::Skip => {}
                                crate::port_state::BrowserOpenDecision::OpenEach => {
                                    let _ = open_in_browser(detected.port, protocol);
                                }
                                crate::port_state::BrowserOpenDecision::OpenOnce => {
                                    self.port_state.auto_opened_ports.insert(key);
                                    let _ = open_in_browser(detected.port, protocol);
                                }
                            }
                        }
                        Err(e) => {
                            tracing::debug!("Failed to auto-forward port {}: {}", detected.port, e);
                        }
                    }
                }
            }
        }
    }

    /// Enter port forwarding view for a container
    pub(super) async fn enter_ports_view(&mut self, container: &ContainerState) -> AppResult<()> {
        // Check container is running
        if container.status != DevcContainerStatus::Running {
            self.status_message = Some("Container must be running to forward ports".to_string());
            return Ok(());
        }

        // Get provider container ID
        let provider_container_id = match &container.container_id {
            Some(id) => id.clone(),
            None => {
                self.status_message = Some("Container has not been created yet".to_string());
                return Ok(());
            }
        };

        // Resolve runtime args for this container's provider
        let (rt_program, rt_prefix) = {
            let manager = self.manager.read().await;
            manager
                .runtime_args_for(container)
                .unwrap_or_else(|_| (container.provider.to_string(), vec![]))
        };

        self.view = View::Ports;
        self.port_state.enter_view(
            container.id.clone(),
            provider_container_id.clone(),
            rt_program.clone(),
            rt_prefix.clone(),
        );

        // Check if socat is installed
        let socat_check =
            check_socat_installed(&rt_program, &rt_prefix, &provider_container_id).await;
        self.port_state.socat_installed = Some(socat_check);
        if !socat_check {
            self.status_message = Some("socat not installed - press 'i' to install".to_string());
        }

        // Get forwarded ports for this container
        let forwarded_ports: HashSet<u16> = self
            .port_state
            .active_forwarders
            .keys()
            .filter(|(cid, _)| cid == &provider_container_id)
            .map(|(_, port)| *port)
            .collect();

        // Start port detection polling - create a new provider instance for the background task
        let provider_result = Self::create_cli_provider(container.provider).await;

        match provider_result {
            Ok(provider) => {
                let provider_arc: Arc<dyn ContainerProvider + Send + Sync> = Arc::new(provider);
                let container_id = devc_provider::ContainerId::new(&provider_container_id);
                let mut rx = spawn_port_detector(
                    provider_arc,
                    container_id,
                    container.provider,
                    forwarded_ports,
                );
                let tx = self.async_event_tx.clone();
                let handle = tokio::spawn(async move {
                    while let Some(update) = rx.recv().await {
                        if tx.send(AsyncEvent::PortDetected(update)).is_err() {
                            break;
                        }
                    }
                });
                self.port_state.port_detect_handle = Some(handle);
                self.status_message = Some("Detecting ports...".to_string());
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to start port detection: {}", e));
            }
        }

        Ok(())
    }

    /// Exit port forwarding view
    pub(super) fn exit_ports_view(&mut self) {
        self.view = View::Main;
        self.port_state.clear_view_state();
        // Note: tunnels are NOT killed here - they persist
    }

    /// Forward a port from the current container
    pub(super) async fn forward_port(&mut self, port: u16) -> AppResult<()> {
        let container_id = match &self.port_state.provider_container_id {
            Some(id) => id.clone(),
            None => return Ok(()),
        };

        let program = self
            .port_state
            .runtime_program
            .clone()
            .unwrap_or_else(|| "docker".to_string());
        let prefix = self.port_state.runtime_prefix.clone();

        // Spawn forwarder (uses socat via exec, no SSH needed)
        match spawn_forwarder(program, prefix, container_id.clone(), port, port).await {
            Ok(forwarder) => {
                self.port_state
                    .active_forwarders
                    .insert((container_id.clone(), port), forwarder);
                // Update detected_ports to reflect forwarded state
                if let Some(p) = self
                    .port_state
                    .detected_ports
                    .iter_mut()
                    .find(|p| p.port == port)
                {
                    p.is_forwarded = true;
                }
                self.status_message =
                    Some(format!("Forwarding port {} -> localhost:{}", port, port));
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to forward port {}: {}", port, e));
            }
        }
        Ok(())
    }

    /// Stop forwarding a port
    pub(super) async fn stop_forward(&mut self, port: u16) {
        let container_id = match &self.port_state.provider_container_id {
            Some(id) => id.clone(),
            None => return,
        };

        let key = (container_id, port);
        if let Some(forwarder) = self.port_state.active_forwarders.remove(&key) {
            forwarder.stop().await;
            // Update detected_ports to reflect not forwarded state
            if let Some(p) = self
                .port_state
                .detected_ports
                .iter_mut()
                .find(|p| p.port == port)
            {
                p.is_forwarded = false;
            }
            self.status_message = Some(format!("Stopped forwarding port {}", port));
        }
    }

    /// Stop all port forwards for the current container
    pub(super) async fn stop_all_forwards_for_container(&mut self) {
        let container_id = match &self.port_state.provider_container_id {
            Some(id) => id.clone(),
            None => return,
        };

        let keys_to_remove: Vec<(String, u16)> = self
            .port_state
            .active_forwarders
            .keys()
            .filter(|(cid, _)| cid == &container_id)
            .cloned()
            .collect();

        for key in keys_to_remove {
            if let Some(forwarder) = self.port_state.active_forwarders.remove(&key) {
                forwarder.stop().await;
            }
        }

        // Update all detected_ports to not forwarded
        for p in &mut self.port_state.detected_ports {
            p.is_forwarded = false;
        }
        self.status_message = Some("Stopped all port forwards".to_string());
    }

    /// Install socat in the current container (spawns background task)
    pub(super) fn install_socat_in_container(&mut self) {
        let container_id = match &self.port_state.provider_container_id {
            Some(id) => id.clone(),
            None => return,
        };

        let program = self
            .port_state
            .runtime_program
            .clone()
            .unwrap_or_else(|| "docker".to_string());
        let prefix = self.port_state.runtime_prefix.clone();

        let tx = self.async_event_tx.clone();
        self.port_state.socat_installing = true;
        self.spinner_frame = 0;
        self.status_message = Some("Installing socat...".to_string());

        // Spawn background task
        tokio::spawn(async move {
            let result = install_socat(&program, &prefix, &container_id).await;
            let _ = tx.send(AsyncEvent::InstallResult(result));
        });
    }

    /// Handle install result from background task
    pub(super) fn handle_install_result(&mut self, result: InstallResult) {
        self.port_state.socat_installing = false;

        match result {
            InstallResult::Success => {
                self.port_state.socat_installed = Some(true);
                self.status_message = Some("socat installed successfully".to_string());
            }
            InstallResult::Failed(msg) => {
                self.status_message = Some(format!("Failed to install socat: {}", msg));
            }
            InstallResult::NoPackageManager => {
                self.status_message =
                    Some("No supported package manager found in container".to_string());
            }
        }
    }
}
