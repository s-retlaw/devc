//! Shell entry and persistent PTY session management for [`App`]

use super::*;

impl App {
    /// Enter shell mode for a container
    #[cfg(unix)]
    pub(super) async fn enter_shell_mode(&mut self, container: &ContainerState) -> AppResult<()> {
        if container.status != DevcContainerStatus::Running {
            self.status_message = Some("Container must be running to open shell".to_string());
            return Ok(());
        }

        if container.container_id.is_none() {
            self.status_message = Some("Container has not been created yet".to_string());
            return Ok(());
        }

        let container_id = container.id.clone();

        // Check if we already have a session for this container
        if let Some(session) = self.shell_state.shell_sessions.get_mut(&container_id) {
            // Check if the PTY is still alive
            if session.pty.as_mut().is_some_and(|p| p.is_alive()) {
                // Reattach to existing session
                self.shell_state.active_shell_container = Some(container_id);
                self.view = View::Shell;
                return Ok(());
            }
            // PTY is dead, remove the stale session - will create a new one below
            self.shell_state.shell_sessions.remove(&container_id);
        }

        // Prepare exec context: re-resolve compose ID, load feature env, set up credentials
        let (rt_program, rt_prefix, exec_env) = {
            let manager = self.manager.read().await;
            let exec_env = match manager.prepare_exec_context(&container.id).await {
                Ok(env) => env,
                Err(e) => {
                    self.status_message = Some(format!("Failed to prepare shell context: {}", e));
                    return Ok(());
                }
            };
            let (prog, prefix) = manager
                .runtime_args_for(container)
                .unwrap_or_else(|_| (container.provider.to_string(), vec![]));
            (prog, prefix, exec_env)
        };

        // Use the live container ID from exec context (may differ for compose)
        let provider_container_id = exec_env.container_id.clone();

        // Build extra env vars to inject into the shell (feature remoteEnv + GH_TOKEN)
        let mut shell_env = std::collections::HashMap::new();
        if let Some(feature_env) = exec_env.feature_remote_env {
            shell_env.extend(feature_env);
        }
        if let Some(token) = exec_env.gh_token {
            shell_env.insert("GH_TOKEN".to_string(), token);
        }
        if let Some(sock) = exec_env.ssh_auth_sock {
            shell_env.insert("SSH_AUTH_SOCK".to_string(), sock);
        }
        // Parse devcontainer.json once for workspace_folder, user, and working dir
        let parsed = Container::from_config(&container.config_path).ok();

        // Browser URL forwarding: set BROWSER and DEVC_BROWSER_QUEUE env vars
        let host_workspace_path = devc_core::browser_forward::configure_browser_forwarding_env(
            container,
            parsed.as_ref(),
            &self.config,
            &mut shell_env,
        );

        // Resolve effective user and working dir: metadata > devcontainer.json
        let effective_user = if self.config.defaults.user.is_some() {
            self.config.defaults.user.clone()
        } else if let Some(user) = container.metadata.get("remote_user") {
            Some(user.clone())
        } else {
            parsed
                .as_ref()
                .and_then(|c| c.devcontainer.effective_user().map(|s| s.to_string()))
        };
        let effective_working_dir =
            container
                .metadata
                .get("workspace_folder")
                .cloned()
                .or_else(|| {
                    parsed
                        .as_ref()
                        .and_then(|c| c.devcontainer.workspace_folder.clone())
                });

        // Create a new session (PTY will be spawned in run_shell_session)
        self.shell_state.shell_sessions.insert(
            container_id.clone(),
            ShellSession {
                container_id: container_id.clone(),
                container_name: container.name.clone(),
                provider_container_id,
                runtime_program: rt_program,
                runtime_prefix: rt_prefix,
                user: effective_user,
                working_dir: effective_working_dir,
                env: shell_env,
                host_workspace_path,
                pty: None,
            },
        );

        // Fire-and-forget postAttachCommand for new sessions. Stream its output
        // into the Build logs view so the user can review it after detaching.
        let manager = Arc::clone(&self.manager);
        let state_id = container.id.clone();
        let event_tx = self.async_event_tx.clone();
        tokio::spawn(async move {
            let (otx, mut orx) = mpsc::unbounded_channel::<String>();
            let forward_tx = event_tx.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(line) = orx.recv().await {
                    if forward_tx.send(AsyncEvent::UpOutput(line)).is_err() {
                        break;
                    }
                }
            });
            if let Err(e) = manager
                .read()
                .await
                .run_post_attach_command_with_output(&state_id, Some(&otx))
                .await
            {
                tracing::warn!("postAttachCommand failed: {}", e);
            }
            drop(otx);
            let _ = forwarder.await;
        });

        self.shell_state.active_shell_container = Some(container_id);
        self.view = View::Shell;
        Ok(())
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn make_shell_config(
        &self,
        runtime_program: String,
        runtime_prefix: Vec<String>,
        container_id: String,
        user: Option<String>,
        working_dir: Option<String>,
        env: std::collections::HashMap<String, String>,
        browser_queue_path: Option<String>,
    ) -> ShellConfig {
        ShellConfig {
            runtime_program,
            runtime_prefix,
            container_id,
            shell: self.config.defaults.shell.clone(),
            args: Vec::new(),
            user,
            working_dir,
            env,
            browser_queue_path,
            auto_forward_enabled: self.config.defaults.auto_forward_ports != Some(false),
            detach_enabled: true,
        }
    }

    /// Run shell session - called from main loop when View::Shell
    ///
    /// Uses kill/recreate pattern for EventHandler instead of pause/resume.
    /// This prevents any keystroke competition and ensures clean state.
    #[cfg(unix)]
    pub(super) async fn run_shell_session<B: Backend + std::io::Write>(
        &mut self,
        terminal: &mut Terminal<B>,
        events: &mut Option<EventHandler>,
    ) -> AppResult<()> {
        let container_id = match &self.shell_state.active_shell_container {
            Some(id) => id.clone(),
            None => {
                self.view = View::Main;
                return Ok(());
            }
        };

        // Extract session info we need before taking the PTY
        let (
            container_name,
            provider_container_id,
            runtime_program,
            runtime_prefix,
            user,
            working_dir,
            env,
            browser_queue_path,
            has_pty,
        ) = {
            match self.shell_state.shell_sessions.get(&container_id) {
                Some(s) => (
                    s.container_name.clone(),
                    s.provider_container_id.clone(),
                    s.runtime_program.clone(),
                    s.runtime_prefix.clone(),
                    s.user.clone(),
                    s.working_dir.clone(),
                    s.env.clone(),
                    s.host_workspace_path.clone(),
                    s.pty.is_some(),
                ),
                None => {
                    self.view = View::Main;
                    self.shell_state.active_shell_container = None;
                    return Ok(());
                }
            }
        };

        let is_reattach = has_pty;

        // 1. STOP event handler entirely (drop it)
        if let Some(mut handler) = events.take() {
            handler.stop();
        }

        // 2. Suspend TUI using terminal's backend
        suspend_tui(terminal.backend_mut())?;

        // 3. Reset terminal to sane state for shell
        crate::shell::reset_terminal();

        // 4. Show entry message (first attach only)
        if !is_reattach {
            println!(
                "\nShell for '{}' (Ctrl+\\ to detach, session preserved)\n",
                container_name
            );
        }

        // 5. Get or spawn PtyShell
        // Take the existing PTY out of the session (if any)
        let existing_pty = self
            .shell_state
            .shell_sessions
            .get_mut(&container_id)
            .and_then(|s| s.pty.take());

        let mut pty = match existing_pty {
            Some(mut p) => {
                if !p.is_alive() {
                    // PTY died while we were away, spawn a new one below
                    drop(p);
                    let config = self.make_shell_config(
                        runtime_program.clone(),
                        runtime_prefix.clone(),
                        provider_container_id.clone(),
                        user.clone(),
                        working_dir.clone(),
                        env.clone(),
                        browser_queue_path.clone(),
                    );
                    match PtyShell::spawn(&config) {
                        Ok(new_p) => new_p,
                        Err(e) => {
                            self.status_message = Some(format!("Shell spawn error: {}", e));
                            self.shell_state.shell_sessions.remove(&container_id);
                            self.shell_state.active_shell_container = None;
                            self.view = View::Main;
                            crate::shell::reset_terminal();
                            resume_tui(terminal.backend_mut())?;
                            *events = Some(EventHandler::new(Duration::from_millis(250)));
                            terminal.clear()?;
                            return Ok(());
                        }
                    }
                } else {
                    // Reattach: restore alternate screen if child app was using it
                    if p.is_in_alternate_screen() {
                        let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\x1b[?1049h");
                        let _ = std::io::Write::flush(&mut std::io::stdout());
                    }
                    p
                }
            }
            _ => {
                // Spawn new PTY
                let config = self.make_shell_config(
                    runtime_program.clone(),
                    runtime_prefix.clone(),
                    provider_container_id.clone(),
                    user.clone(),
                    working_dir.clone(),
                    env.clone(),
                    browser_queue_path.clone(),
                );
                match PtyShell::spawn(&config) {
                    Ok(p) => p,
                    Err(e) => {
                        self.status_message = Some(format!("Shell spawn error: {}", e));
                        self.shell_state.shell_sessions.remove(&container_id);
                        self.shell_state.active_shell_container = None;
                        self.view = View::Main;
                        crate::shell::reset_terminal();
                        resume_tui(terminal.backend_mut())?;
                        *events = Some(EventHandler::new(Duration::from_millis(250)));
                        terminal.clear()?;
                        return Ok(());
                    }
                }
            }
        };

        // 5.5. Start background auto-forwarding during shell relay
        let (auto_fwd_stop_tx, auto_fwd_stop_rx) = tokio::sync::oneshot::channel();
        let auto_fwd_state = self.port_state.take_auto_forward_state(
            self.config.defaults.auto_forward_ports != Some(false),
            self.config.defaults.auto_open_browser != Some(false),
        );
        let auto_fwd_handle =
            crate::port_state::spawn_shell_auto_forwarder(auto_fwd_state, auto_fwd_stop_rx);

        // 6. Run relay in spawn_blocking (returns PtyShell + reason)
        let relay_result = tokio::task::spawn_blocking(move || {
            let reason = pty.relay(is_reattach);
            (pty, reason)
        })
        .await;

        // 7. Process result
        match relay_result {
            Ok((pty, reason)) => match reason {
                ShellExitReason::Detached => {
                    let was_alt = pty.is_in_alternate_screen();
                    // Set dummy size so next reattach guarantees a real size change
                    // (docker exec only propagates SIGWINCH when size actually differs)
                    pty.set_size_and_signal(1, 1);
                    // Put PTY back into session - session preserved
                    if let Some(session) = self.shell_state.shell_sessions.get_mut(&container_id) {
                        session.pty = Some(pty);
                    }
                    // Leave child's alternate screen before entering TUI's
                    if was_alt {
                        let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\x1b[?1049l");
                        let _ = std::io::Write::flush(&mut std::io::stdout());
                    }
                    self.status_message = Some(format!(
                        "Detached from '{}' (session preserved, press S to reattach)",
                        container_name
                    ));
                }
                ShellExitReason::Exited => {
                    // Shell exited - clean up session
                    drop(pty);
                    self.shell_state.shell_sessions.remove(&container_id);
                    self.status_message = Some("Shell exited".to_string());
                }
                ShellExitReason::Error(e) => {
                    drop(pty);
                    self.shell_state.shell_sessions.remove(&container_id);
                    self.status_message = Some(format!("Shell error: {}", e));
                }
            },
            Err(e) => {
                // Lost the PtyShell — clean up session and recover
                self.shell_state.shell_sessions.remove(&container_id);
                self.status_message = Some(format!("Shell error: {}", e));
            }
        }

        // 7.5. Stop background auto-forwarding and merge results
        let _ = auto_fwd_stop_tx.send(());
        match auto_fwd_handle.await {
            Ok(state) => self.port_state.restore_auto_forward_state(state),
            Err(e) => tracing::warn!("Shell auto-forwarder task panicked: {}", e),
        }

        // 8. Reset terminal before resuming TUI
        crate::shell::reset_terminal();

        // 9. Return to main view (preserve per-view state — user is still
        //    on the same container; stale data is cleared by on_container_switch
        //    when they navigate to a different container with j/k/g/G)
        self.shell_state.active_shell_container = None;
        self.view = View::Main;

        // 10. Resume TUI using terminal's backend
        resume_tui(terminal.backend_mut())?;

        // 11. Create FRESH event handler
        *events = Some(EventHandler::new(Duration::from_millis(250)));

        // 12. Force terminal to redraw everything
        terminal.clear()?;

        Ok(())
    }
}
