//! Main TUI application state and core lifecycle
//!
//! Decomposed into focused submodules:
//! - [`input`]: Keyboard and terminal event dispatch
//! - [`operations`]: Async container operations, builds, refresh, and logs
//! - [`ports`]: Auto port detection and socat forwarding management
//! - [`agents`]: Agent inspection and sync workflows
//! - [`shell`]: Host-side PTY shell entry and session loop

mod agents;
mod input;
mod operations;
mod ports;
mod shell;

use crate::clipboard::copy_to_clipboard;
use crate::compose_state::ComposeViewState;
use crate::event::{Event, EventHandler};
use crate::port_state::PortForwardingState;
use crate::ports::{spawn_port_detector, PortDetectionUpdate};
use crate::settings::{ProviderDetailState, SettingsState};
#[cfg(unix)]
use crate::shell::PtyShell;
use crate::shell::{ShellConfig, ShellExitReason};
use crate::shell_state::{ShellSession, ShellState};
use crate::tunnel::{
    check_socat_installed, install_socat, open_in_browser, spawn_forwarder, InstallResult,
};
use crate::{resume_tui, suspend_tui, ui};
use crossterm::event::{KeyCode, KeyModifiers};
use devc_config::GlobalConfig;
use devc_core::{
    agents::{AgentContainerPresence, AgentKind, AgentSyncResult, AgentSyncSelection},
    BuildStage, Container, ContainerManager, ContainerState, DevcContainerStatus,
};
use devc_provider::{
    create_provider, detect_available_providers, ContainerProvider, DevcontainerSource,
    DiscoveredContainer, ProviderType,
};
use ratatui::prelude::*;
use ratatui::widgets::TableState;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, RwLock};

#[derive(Error, Debug)]
pub enum AppError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Core error: {0}")]
    Core(#[from] devc_core::CoreError),
}

pub type AppResult<T> = Result<T, AppError>;

/// Main tab in the application (always visible at top)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Containers,
    Providers,
    Settings,
}

impl Tab {
    pub fn all() -> &'static [Tab] {
        &[Tab::Containers, Tab::Providers, Tab::Settings]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Tab::Containers => "Containers",
            Tab::Providers => "Providers",
            Tab::Settings => "Settings",
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Tab::Containers => 0,
            Tab::Providers => 1,
            Tab::Settings => 2,
        }
    }
}

/// Current view/subview in the application
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Main view (depends on current tab)
    Main,
    /// Detailed view of a single container
    ContainerDetail,
    /// Provider detail/configuration view
    ProviderDetail,
    /// Build output view
    BuildOutput,
    /// Container logs view
    Logs,
    /// Help view
    Help,
    /// Confirmation dialog
    Confirm,
    /// Port forwarding view
    Ports,
    /// Full terminal shell mode
    Shell,
    /// Detailed view of a discovered container
    DiscoverDetail,
    /// Agent diagnostics/sync result popup
    AgentDiagnostics,
}

/// Confirmation action
#[derive(Debug, Clone)]
pub enum ConfirmAction {
    Delete(String),
    Stop(String),
    Rebuild {
        id: String,
        provider_change: Option<(ProviderType, ProviderType)>, // (old, new)
    },
    /// Set a provider as the default and save to config
    SetDefaultProvider(ProviderType),
    /// Adopt a discovered container into devc management
    Adopt {
        container_id: String,
        container_name: String,
        workspace_path: Option<String>,
        source: DevcontainerSource,
        provider: ProviderType,
    },
    /// Forget (untrack) a non-devc container without deleting it
    Forget {
        id: String,
        name: String,
    },
    /// Build an Available container (with optional no-cache)
    Build {
        id: String,
        config_path: PathBuf,
    },
    /// Cancel an in-progress build/operation
    CancelBuild,
    /// Quit the application
    QuitApp,
}

/// Dialog focus state for keyboard navigation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialogFocus {
    /// Checkbox (for dialogs that have one)
    Checkbox,
    /// Confirm/Yes button
    Confirm,
    /// Cancel/No button
    #[default]
    Cancel,
}

/// A container operation in progress (shown as spinner modal)
#[derive(Debug, Clone)]
pub enum ContainerOperation {
    Starting {
        id: String,
        name: String,
    },
    Stopping {
        id: String,
        name: String,
    },
    Deleting {
        id: String,
        name: String,
    },
    Up {
        id: String,
        name: String,
        progress: String,
    },
    Adopting {
        id: String,
        name: String,
    },
    Forgetting {
        id: String,
        name: String,
    },
}

impl ContainerOperation {
    pub fn label(&self) -> String {
        match self {
            ContainerOperation::Starting { name, .. } => format!("Starting {}...", name),
            ContainerOperation::Stopping { name, .. } => format!("Stopping {}...", name),
            ContainerOperation::Deleting { name, .. } => format!("Deleting {}...", name),
            ContainerOperation::Up { name, progress, .. } => {
                if progress.is_empty() {
                    format!("Starting up {}...", name)
                } else {
                    progress.clone()
                }
            }
            ContainerOperation::Adopting { name, .. } => format!("Adopting {}...", name),
            ContainerOperation::Forgetting { name, .. } => format!("Forgetting {}...", name),
        }
    }
}

/// Result of a background container operation
pub enum ContainerOpResult {
    Success(ContainerOperation),
    Failed(ContainerOperation, String),
}

#[derive(Debug, Clone)]
pub struct AgentPanelRow {
    pub presence: AgentContainerPresence,
    pub last_sync: Option<AgentSyncResult>,
    pub last_sync_forced: bool,
}

/// Unified async event channel for all background task communication
pub enum AsyncEvent {
    /// Build/rebuild progress line
    BuildProgress(String),
    /// Structured build/rebuild stage
    BuildStage(BuildStage),
    /// Final build/rebuild terminal state
    BuildFinished { success: bool },
    /// Port detection update (from manual ports popup)
    PortDetected(PortDetectionUpdate),
    /// Container operation completed (start/stop/delete/up)
    OperationComplete(ContainerOpResult),
    /// Container operation progress update (e.g. Up steps)
    OperationProgress(String),
    /// initializeCommand output line
    UpOutput(String),
    /// socat install result
    InstallResult(InstallResult),
    /// Provider reconnection completed
    ReconnectComplete(Result<(ProviderType, Box<dyn ContainerProvider>), String>),
    /// Agent inspect completed for a container
    AgentInspectComplete {
        container_id: String,
        container_name: String,
        result: Result<Vec<AgentContainerPresence>, String>,
        /// Persisted sync results from last `devc up` / agent injection (if any)
        persisted_sync: Option<Vec<AgentSyncResult>>,
    },
    /// Agent sync completed for a container
    AgentSyncComplete {
        container_id: String,
        container_name: String,
        selection: AgentSyncSelection,
        result: Result<Vec<AgentSyncResult>, String>,
    },
}

/// Provider status information
#[derive(Debug, Clone)]
pub struct ProviderStatus {
    pub provider_type: ProviderType,
    pub name: String,
    pub socket: String,
    pub connected: bool,
    pub is_active: bool,
}

/// Application state
pub struct App {
    /// Container manager (wrapped in Arc<RwLock> for reconnection support)
    pub manager: Arc<RwLock<ContainerManager>>,
    /// Global configuration
    pub config: GlobalConfig,
    /// Workspace directory for auto-discovery
    pub workspace_dir: Option<std::path::PathBuf>,
    /// Last time auto-discovery was run (for debouncing)
    pub last_discovery: std::time::Instant,
    /// Current tab
    pub tab: Tab,
    /// Current view within the tab
    pub view: View,
    /// Active provider type (for new containers), None if disconnected
    pub active_provider: Option<ProviderType>,
    /// Provider statuses
    pub providers: Vec<ProviderStatus>,
    /// Selected provider index (in Providers tab)
    pub selected_provider: usize,
    /// Connection error message (if disconnected)
    pub connection_error: Option<String>,
    /// List of containers
    pub containers: Vec<ContainerState>,
    /// Currently selected container index
    pub selected: usize,
    /// Build output log
    pub build_output: Vec<String>,
    /// Build output scroll position
    pub build_output_scroll: usize,
    /// Auto-scroll to bottom when new build output arrives
    pub build_auto_scroll: bool,
    /// Whether the build has completed (success or error)
    pub build_complete: bool,
    /// Current structured build stage for the Build Output title
    pub current_build_stage: Option<BuildStage>,
    /// Last stage marker written into the build output log
    pub last_stage_marker: Option<BuildStage>,
    /// Container logs
    pub logs: Vec<String>,
    /// Logs scroll position (line offset from top)
    pub logs_scroll: usize,
    /// Status message
    pub status_message: Option<String>,
    /// Should quit
    pub should_quit: bool,
    /// Pending confirmation action
    pub confirm_action: Option<ConfirmAction>,
    /// Is an operation in progress
    pub loading: bool,
    /// Rebuild no-cache toggle state (for rebuild confirmation dialog)
    pub rebuild_no_cache: bool,
    /// Dialog focus state for keyboard navigation
    pub dialog_focus: DialogFocus,
    /// Settings state (for global settings)
    pub settings_state: SettingsState,
    /// Provider detail state (for provider-specific settings)
    pub provider_detail_state: ProviderDetailState,
    /// Whether we're in discover mode (showing all devcontainers, not just managed)
    pub discover_mode: bool,
    /// Discovered containers (when in discover mode)
    pub discovered_containers: Vec<DiscoveredContainer>,
    /// Selected discovered container index
    pub selected_discovered: usize,
    /// Detailed info for a discovered container (from inspect)
    pub discover_detail: Option<devc_provider::ContainerDetails>,
    /// Scroll position for discover detail view
    pub discover_detail_scroll: usize,
    /// Detailed info for a managed container (from inspect)
    pub container_detail: Option<devc_provider::ContainerDetails>,
    /// Scroll position for container detail view
    pub container_detail_scroll: usize,
    /// Table state for containers view (tracks selection and scroll)
    pub containers_table_state: TableState,
    /// Table state for discovered containers view
    pub discovered_table_state: TableState,
    /// Table state for providers view
    pub providers_table_state: TableState,

    // Port forwarding state (all fields in PortForwardingState)
    pub port_state: PortForwardingState,
    /// Spinner frame for install animation (shared across port install, build progress, container ops)
    pub spinner_frame: usize,

    // Shell session state
    pub shell_state: ShellState,

    // Container operation spinner state
    /// Current container operation in progress (shown as spinner modal)
    pub container_op: Option<ContainerOperation>,
    /// Captured output lines from initializeCommand (shown in spinner popup)
    pub up_output: Vec<String>,
    /// Whether the Up operation's output is being mirrored to BuildOutput view
    pub up_output_expanded: bool,
    /// Agent diagnostics popup container id
    pub agent_diagnostics_container_id: Option<String>,
    /// Agent diagnostics popup container name
    pub agent_diagnostics_container_name: String,
    /// Agent diagnostics popup title
    pub agent_diagnostics_title: String,
    /// Agent diagnostics rows
    pub agent_diagnostics_rows: Vec<AgentPanelRow>,
    /// Agent diagnostics selected row
    pub agent_diagnostics_selected: usize,
    /// Agent diagnostics table state
    pub agent_diagnostics_table_state: TableState,

    // Compose service visibility state
    pub compose_state: ComposeViewState,

    // Unified async event channel
    /// Sender for background tasks to communicate with the main loop
    pub async_event_tx: mpsc::UnboundedSender<AsyncEvent>,
    /// Receiver for background task events (build progress, operation results, etc.)
    async_event_rx: mpsc::UnboundedReceiver<AsyncEvent>,
}

impl App {
    /// Create an App for testing without requiring a ContainerManager
    ///
    /// This is useful for unit tests and snapshot tests.
    pub fn new_for_testing() -> Self {
        use devc_provider::ProviderType;

        let config = GlobalConfig::default();
        let (async_event_tx, async_event_rx) = mpsc::unbounded_channel();
        let manager = ContainerManager::disconnected(config.clone(), "Test mode".to_string())
            .expect("Failed to create test manager");

        Self {
            manager: Arc::new(RwLock::new(manager)),
            config,
            workspace_dir: None,
            last_discovery: std::time::Instant::now(),
            tab: Tab::Containers,
            view: View::Main,
            active_provider: Some(ProviderType::Docker),
            providers: vec![
                ProviderStatus {
                    provider_type: ProviderType::Docker,
                    name: "Docker".to_string(),
                    socket: "/var/run/docker.sock".to_string(),
                    connected: true,
                    is_active: true,
                },
                ProviderStatus {
                    provider_type: ProviderType::Podman,
                    name: "Podman".to_string(),
                    socket: "/run/user/1000/podman/podman.sock".to_string(),
                    connected: false,
                    is_active: false,
                },
            ],
            selected_provider: 0,
            connection_error: None,
            containers: Vec::new(),
            selected: 0,
            build_output: Vec::new(),
            build_output_scroll: 0,
            build_auto_scroll: true,
            build_complete: false,
            current_build_stage: None,
            last_stage_marker: None,
            logs: Vec::new(),
            logs_scroll: 0,
            status_message: None,
            should_quit: false,
            confirm_action: None,
            loading: false,
            rebuild_no_cache: false,
            dialog_focus: DialogFocus::default(),
            settings_state: SettingsState::new(&GlobalConfig::default()),
            provider_detail_state: ProviderDetailState::new(),
            discover_mode: false,
            discovered_containers: Vec::new(),
            selected_discovered: 0,
            discover_detail: None,
            discover_detail_scroll: 0,
            container_detail: None,
            container_detail_scroll: 0,
            containers_table_state: TableState::default().with_selected(0),
            discovered_table_state: TableState::default().with_selected(0),
            providers_table_state: TableState::default().with_selected(0),
            // Port forwarding
            port_state: PortForwardingState::new(),
            spinner_frame: 0,
            shell_state: ShellState::new(),
            container_op: None,
            up_output: Vec::new(),
            up_output_expanded: false,
            agent_diagnostics_container_id: None,
            agent_diagnostics_container_name: String::new(),
            agent_diagnostics_title: String::new(),
            agent_diagnostics_rows: Vec::new(),
            agent_diagnostics_selected: 0,
            agent_diagnostics_table_state: TableState::default().with_selected(0),
            compose_state: ComposeViewState::new(),
            async_event_tx,
            async_event_rx,
        }
    }

    /// Create a test container state for testing
    ///
    /// This is useful for unit tests and snapshot tests.
    /// Uses a fixed timestamp to ensure deterministic test output.
    pub fn create_test_container(name: &str, status: DevcContainerStatus) -> ContainerState {
        use chrono::{TimeZone, Utc};
        use devc_provider::ProviderType;
        use std::collections::HashMap;
        use std::path::PathBuf;

        // Use fixed timestamp for deterministic snapshots
        let fixed_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();

        ContainerState {
            id: format!("test-{}", name),
            name: name.to_string(),
            provider: ProviderType::Docker,
            config_path: PathBuf::from("/tmp/test/.devcontainer/devcontainer.json"),
            image_id: Some("sha256:abc123".to_string()),
            container_id: Some(format!("container-{}", name)),
            status,
            created_at: fixed_time,
            last_used: fixed_time,
            workspace_path: PathBuf::from("/tmp/test"),
            metadata: HashMap::new(),
            compose_project: None,
            compose_service: None,
            source: DevcontainerSource::Devc,
        }
    }

    /// Create a test compose container state for testing
    ///
    /// Similar to `create_test_container` but with compose_project and compose_service set.
    pub fn create_test_compose_container(
        name: &str,
        status: DevcContainerStatus,
        project: &str,
        service: &str,
    ) -> ContainerState {
        use chrono::{TimeZone, Utc};
        use devc_provider::ProviderType;
        use std::collections::HashMap;
        use std::path::PathBuf;

        let fixed_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();

        ContainerState {
            id: format!("test-{}", name),
            name: name.to_string(),
            provider: ProviderType::Docker,
            config_path: PathBuf::from("/tmp/test/.devcontainer/devcontainer.json"),
            image_id: Some("sha256:abc123".to_string()),
            container_id: Some(format!("container-{}", name)),
            status,
            created_at: fixed_time,
            last_used: fixed_time,
            workspace_path: PathBuf::from("/tmp/test"),
            metadata: HashMap::new(),
            compose_project: Some(project.to_string()),
            compose_service: Some(service.to_string()),
            source: DevcontainerSource::Devc,
        }
    }

    /// Create a new application
    pub async fn new(
        manager: ContainerManager,
        workspace_dir: Option<&std::path::Path>,
    ) -> AppResult<Self> {
        let (async_event_tx, async_event_rx) = mpsc::unbounded_channel();
        let mut containers = manager.list().await?;

        // Append ephemeral Available entries for unregistered configs
        if let Some(dir) = workspace_dir {
            let unregistered = manager.find_unregistered_configs(dir).await;
            for (name, config_path, ws_path) in unregistered {
                containers.push(make_available_entry(name, config_path, ws_path));
            }
        }
        let config = GlobalConfig::load().unwrap_or_default();
        let active_provider = manager.provider_type();
        let connection_error = manager.connection_error().map(|s| s.to_string());
        let mut settings_state = SettingsState::new(&config);
        let availability = devc_core::agents::host_agent_availability(&config);
        settings_state.apply_agent_host_availability(&availability, &config);

        // Test all providers at startup to show accurate connection status
        let available_providers = detect_available_providers(&config).await;
        let docker_connected = available_providers
            .iter()
            .find(|(t, _)| *t == ProviderType::Docker)
            .map(|(_, connected)| *connected)
            .unwrap_or(false);
        let podman_connected = available_providers
            .iter()
            .find(|(t, _)| *t == ProviderType::Podman)
            .map(|(_, connected)| *connected)
            .unwrap_or(false);

        // Build provider status list with accurate connection status
        // Put Docker first (more common on Windows/Mac)
        let providers = vec![
            ProviderStatus {
                provider_type: ProviderType::Docker,
                name: "Docker".to_string(),
                socket: config.providers.docker.socket.clone(),
                connected: docker_connected,
                is_active: active_provider == Some(ProviderType::Docker),
            },
            ProviderStatus {
                provider_type: ProviderType::Podman,
                name: "Podman".to_string(),
                socket: config.providers.podman.socket.clone(),
                connected: podman_connected,
                is_active: active_provider == Some(ProviderType::Podman),
            },
        ];

        Ok(Self {
            manager: Arc::new(RwLock::new(manager)),
            config,
            workspace_dir: workspace_dir.map(|p| p.to_path_buf()),
            last_discovery: std::time::Instant::now(),
            tab: Tab::Containers,
            view: View::Main,
            active_provider,
            providers,
            selected_provider: if active_provider == Some(ProviderType::Podman) {
                1
            } else {
                0
            },
            connection_error,
            containers,
            selected: 0,
            build_output: Vec::new(),
            build_output_scroll: 0,
            build_auto_scroll: true,
            build_complete: false,
            current_build_stage: None,
            last_stage_marker: None,
            logs: Vec::new(),
            logs_scroll: 0,
            status_message: None,
            should_quit: false,
            confirm_action: None,
            loading: false,
            rebuild_no_cache: false,
            dialog_focus: DialogFocus::default(),
            settings_state,
            provider_detail_state: ProviderDetailState::new(),
            discover_mode: false,
            discovered_containers: Vec::new(),
            selected_discovered: 0,
            discover_detail: None,
            discover_detail_scroll: 0,
            container_detail: None,
            container_detail_scroll: 0,
            containers_table_state: TableState::default().with_selected(0),
            discovered_table_state: TableState::default().with_selected(0),
            providers_table_state: TableState::default().with_selected(0),
            // Port forwarding
            port_state: PortForwardingState::new(),
            spinner_frame: 0,
            shell_state: ShellState::new(),
            container_op: None,
            up_output: Vec::new(),
            up_output_expanded: false,
            agent_diagnostics_container_id: None,
            agent_diagnostics_container_name: String::new(),
            agent_diagnostics_title: String::new(),
            agent_diagnostics_rows: Vec::new(),
            agent_diagnostics_selected: 0,
            agent_diagnostics_table_state: TableState::default().with_selected(0),
            compose_state: ComposeViewState::new(),
            async_event_tx,
            async_event_rx,
        })
    }

    /// Check if connected to a container provider
    pub fn is_connected(&self) -> bool {
        self.active_provider.is_some()
    }

    /// Run the application main loop
    pub async fn run<B: Backend + std::io::Write>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> AppResult<()> {
        let mut events = Some(EventHandler::new(Duration::from_millis(250)));

        while !self.should_quit {
            // Handle shell mode specially - run shell session and return to TUI
            if self.view == View::Shell {
                #[cfg(unix)]
                {
                    self.run_shell_session(terminal, &mut events).await?;
                    continue; // Re-enter loop, will now draw TUI
                }
                #[cfg(not(unix))]
                {
                    self.view = View::Main;
                    continue;
                }
            }

            // Draw UI
            terminal.draw(|frame| ui::draw(frame, self))?;

            // Get event handler (should always be Some when not in shell mode)
            let handler = events
                .as_mut()
                .expect("EventHandler missing outside shell mode");

            // Use select to handle terminal events and unified async events
            tokio::select! {
                // Terminal/keyboard events
                event = handler.next() => {
                    if let Some(e) = event {
                        self.handle_event(e).await?;
                    }
                }
                // All background task events (build progress, port detection, operation results, etc.)
                event = self.async_event_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_async_event(event).await?;
                    }
                }
            }
        }

        // Cleanup: stop all forwarders and shell sessions on exit
        for (_, forwarder) in self.port_state.active_forwarders.drain() {
            forwarder.stop().await;
        }
        self.shell_state.shell_sessions.clear();

        Ok(())
    }

    /// Push the current app config into the live manager snapshot.
    async fn sync_manager_config_from_app(&self) {
        let mut manager = self.manager.write().await;
        manager.update_global_config(self.config.clone());
    }

    /// Get the currently selected container
    pub fn selected_container(&self) -> Option<&ContainerState> {
        self.containers.get(self.selected)
    }

    /// Check if the current view is a popup overlay
    fn is_popup_view(&self) -> bool {
        matches!(
            self.view,
            View::ContainerDetail
                | View::ProviderDetail
                | View::Ports
                | View::Logs
                | View::DiscoverDetail
                | View::AgentDiagnostics
        )
    }

    /// Clean up view-specific state when leaving any view
    fn cleanup_view_state(&mut self) {
        match self.view {
            View::ContainerDetail => {
                self.compose_state.reset_detail();
                self.container_detail = None;
                self.container_detail_scroll = 0;
            }
            View::Logs => {
                self.compose_state.reset_logs();
            }
            View::DiscoverDetail => {
                self.discover_detail = None;
                self.discover_detail_scroll = 0;
            }
            View::AgentDiagnostics => {
                self.agent_diagnostics_container_id = None;
                self.agent_diagnostics_container_name.clear();
                self.agent_diagnostics_title.clear();
                self.agent_diagnostics_rows.clear();
                self.agent_diagnostics_selected = 0;
                self.agent_diagnostics_table_state.select(Some(0));
            }
            _ => {}
        }
    }

    /// Reset all per-view cached state when the user switches containers.
    /// This prevents stale data (logs, detail, diagnostics, etc.) from
    /// bleeding across containers.
    fn on_container_switch(&mut self) {
        // Logs
        self.logs.clear();
        self.logs_scroll = 0;

        // Container detail
        self.container_detail = None;
        self.container_detail_scroll = 0;

        // Compose (reset service selection + logs service name)
        self.compose_state.reset_detail();
        self.compose_state.reset_logs();

        // Port forwarding (per-view only; persistent forwarders untouched)
        self.port_state.clear_view_state();

        // Agent diagnostics
        self.agent_diagnostics_container_id = None;
        self.agent_diagnostics_container_name.clear();
        self.agent_diagnostics_title.clear();
        self.agent_diagnostics_rows.clear();
        self.agent_diagnostics_selected = 0;
        self.agent_diagnostics_table_state.select(Some(0));

        // Build output (only if no active build in progress)
        if self.build_complete || self.build_output.is_empty() {
            self.build_output.clear();
            self.build_output_scroll = 0;
            self.build_auto_scroll = true;
            self.build_complete = false;
            self.current_build_stage = None;
            self.last_stage_marker = None;
        }

        // Up output (only if no active container operation)
        if self.container_op.is_none() {
            self.up_output.clear();
            self.up_output_expanded = false;
        }
    }

    /// Close the current popup view with proper cleanup
    fn close_current_view(&mut self) {
        match self.view {
            View::Ports => {
                self.port_state.clear_view_state();
            }
            View::ProviderDetail if self.provider_detail_state.editing => {
                self.provider_detail_state.cancel_edit();
            }
            _ => {}
        }
        self.cleanup_view_state();
        self.view = View::Main;
    }

    /// Retry connection to the selected provider
    async fn retry_connection(&mut self) -> AppResult<()> {
        self.status_message = Some("Attempting to connect...".to_string());

        // Get the provider type from the selected provider
        let provider_type = self.providers[self.selected_provider].provider_type;

        // Try to create the provider
        match create_provider(provider_type, &self.config).await {
            Ok(provider) => {
                // Successfully connected - update the manager
                {
                    let mut manager = self.manager.write().await;
                    manager.connect(provider);
                }

                // Update app state
                self.active_provider = Some(provider_type);
                self.connection_error = None;

                // Update provider status
                for p in &mut self.providers {
                    p.connected = p.provider_type == provider_type;
                    p.is_active = p.provider_type == provider_type;
                }

                // Refresh container list
                self.refresh_containers().await?;

                self.status_message = Some(format!("Connected to {}", provider_type));
            }
            Err(e) => {
                self.connection_error = Some(e.to_string());
                self.status_message = Some(format!("Connection failed: {}", e));
            }
        }

        Ok(())
    }
}

/// Build an ephemeral ContainerState for an unregistered config.
/// Uses a deterministic ID derived from the config path so it stays
/// stable across refreshes.
fn make_available_entry(
    name: String,
    config_path: PathBuf,
    workspace_path: PathBuf,
) -> ContainerState {
    use std::collections::hash_map::DefaultHasher;

    let mut hasher = DefaultHasher::new();
    config_path.hash(&mut hasher);
    let id = format!("avail-{:x}", hasher.finish());

    let now = chrono::Utc::now();
    ContainerState {
        id,
        name,
        provider: ProviderType::Docker, // placeholder — not meaningful for Available
        config_path,
        image_id: None,
        container_id: None,
        status: DevcContainerStatus::Available,
        created_at: now,
        last_used: now,
        workspace_path,
        metadata: std::collections::HashMap::new(),
        compose_project: None,
        compose_service: None,
        source: DevcontainerSource::Devc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devc_provider::{ComposeServiceInfo, ContainerId, ContainerStatus};

    #[test]
    fn test_compose_service_selection_forward_wraps() {
        let mut app = App::new_for_testing();
        let container = App::create_test_compose_container(
            "myapp",
            DevcContainerStatus::Running,
            "proj",
            "app",
        );
        let cid = container.id.clone();
        app.containers.push(container);
        app.selected = 0;

        // Insert 3 services for this container
        app.compose_state.services.insert(
            cid.clone(),
            vec![
                ComposeServiceInfo {
                    service_name: "app".to_string(),
                    container_id: ContainerId::new("c1"),
                    status: ContainerStatus::Running,
                },
                ComposeServiceInfo {
                    service_name: "db".to_string(),
                    container_id: ContainerId::new("c2"),
                    status: ContainerStatus::Running,
                },
                ComposeServiceInfo {
                    service_name: "redis".to_string(),
                    container_id: ContainerId::new("c3"),
                    status: ContainerStatus::Running,
                },
            ],
        );

        assert_eq!(app.compose_state.selected_service, 0);
        app.move_compose_service_selection(1); // 0 -> 1
        assert_eq!(app.compose_state.selected_service, 1);
        app.move_compose_service_selection(1); // 1 -> 2
        assert_eq!(app.compose_state.selected_service, 2);
        app.move_compose_service_selection(1); // 2 -> 0 (wraps)
        assert_eq!(app.compose_state.selected_service, 0);
        app.move_compose_service_selection(1); // 0 -> 1
        assert_eq!(app.compose_state.selected_service, 1);
    }

    #[test]
    fn test_compose_service_selection_backward_wraps() {
        let mut app = App::new_for_testing();
        let container = App::create_test_compose_container(
            "myapp",
            DevcContainerStatus::Running,
            "proj",
            "app",
        );
        let cid = container.id.clone();
        app.containers.push(container);
        app.selected = 0;

        app.compose_state.services.insert(
            cid.clone(),
            vec![
                ComposeServiceInfo {
                    service_name: "app".to_string(),
                    container_id: ContainerId::new("c1"),
                    status: ContainerStatus::Running,
                },
                ComposeServiceInfo {
                    service_name: "db".to_string(),
                    container_id: ContainerId::new("c2"),
                    status: ContainerStatus::Running,
                },
                ComposeServiceInfo {
                    service_name: "redis".to_string(),
                    container_id: ContainerId::new("c3"),
                    status: ContainerStatus::Running,
                },
            ],
        );

        assert_eq!(app.compose_state.selected_service, 0);
        app.move_compose_service_selection(-1); // 0 -> 2 (wraps backward)
        assert_eq!(app.compose_state.selected_service, 2);
        app.move_compose_service_selection(-1); // 2 -> 1
        assert_eq!(app.compose_state.selected_service, 1);
    }

    #[test]
    fn test_compose_service_selection_empty_noop() {
        let mut app = App::new_for_testing();
        let container = App::create_test_compose_container(
            "myapp",
            DevcContainerStatus::Running,
            "proj",
            "app",
        );
        app.containers.push(container);
        app.selected = 0;
        // No services in compose_services map

        app.compose_state.selected_service = 0;
        app.move_compose_service_selection(1);
        assert_eq!(app.compose_state.selected_service, 0);
        app.move_compose_service_selection(-1);
        assert_eq!(app.compose_state.selected_service, 0);
    }

    #[tokio::test]
    async fn test_sync_manager_config_from_app_updates_live_manager_config() {
        let mut app = App::new_for_testing();
        app.config.agents.cursor.enabled = Some(false);
        app.config.credentials.git = false;

        app.sync_manager_config_from_app().await;

        let manager = app.manager.read().await;
        assert_eq!(manager.global_config().agents.cursor.enabled, Some(false));
        assert!(!manager.global_config().credentials.git);
    }

    #[test]
    fn test_sort_and_preserve_selection_stable_order() {
        let mut app = App::new_for_testing();
        // Add containers in unsorted order: stopped, running, configured
        app.containers.push(App::create_test_container(
            "beta",
            DevcContainerStatus::Stopped,
        ));
        app.containers.push(App::create_test_container(
            "alpha",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "gamma",
            DevcContainerStatus::Configured,
        ));
        app.selected = 0; // beta (Stopped)

        app.sort_and_preserve_selection(None);

        // Running first, then Stopped, then Configured
        assert_eq!(app.containers[0].name, "alpha"); // Running
        assert_eq!(app.containers[1].name, "beta"); // Stopped
        assert_eq!(app.containers[2].name, "gamma"); // Configured
                                                     // Selection should follow beta to its new position (index 1)
        assert_eq!(app.selected, 1);
        assert_eq!(app.containers_table_state.selected(), Some(1));
    }

    #[test]
    fn test_sort_and_preserve_selection_after_status_change() {
        let mut app = App::new_for_testing();
        // Two running containers
        app.containers.push(App::create_test_container(
            "alpha",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "beta",
            DevcContainerStatus::Running,
        ));
        app.selected = 1; // beta selected

        app.sort_and_preserve_selection(None);
        assert_eq!(app.selected, 1); // beta is still index 1 (alpha < beta)

        // Now beta stops — simulate a status change
        app.containers[1].status = DevcContainerStatus::Stopped;

        app.sort_and_preserve_selection(None);

        // alpha (Running) should be first, beta (Stopped) second
        assert_eq!(app.containers[0].name, "alpha");
        assert_eq!(app.containers[1].name, "beta");
        // Selection should follow beta to index 1
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn test_sort_and_preserve_selection_container_removed() {
        let mut app = App::new_for_testing();
        app.containers.push(App::create_test_container(
            "alpha",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "beta",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "gamma",
            DevcContainerStatus::Stopped,
        ));
        app.selected = 2; // gamma selected

        // Remove gamma (simulating a delete)
        app.containers.retain(|c| c.name != "gamma");

        app.sort_and_preserve_selection(None);

        // gamma is gone, selected should clamp to last valid index
        assert_eq!(app.containers.len(), 2);
        assert!(app.selected < app.containers.len());
    }

    #[test]
    fn test_sort_and_preserve_selection_empty_list() {
        let mut app = App::new_for_testing();
        app.selected = 0;

        // Should not panic on empty list
        app.sort_and_preserve_selection(None);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn test_sort_deterministic_same_status() {
        let mut app = App::new_for_testing();
        // Three containers with same status — should sort by name
        app.containers.push(App::create_test_container(
            "charlie",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "alpha",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "bravo",
            DevcContainerStatus::Running,
        ));
        app.selected = 0; // charlie

        app.sort_and_preserve_selection(None);

        assert_eq!(app.containers[0].name, "alpha");
        assert_eq!(app.containers[1].name, "bravo");
        assert_eq!(app.containers[2].name, "charlie");
        // charlie moved from 0 to 2
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn test_sort_and_preserve_selection_after_list_replacement() {
        let mut app = App::new_for_testing();
        // Start with sorted containers: alpha at 0, beta at 1
        app.containers.push(App::create_test_container(
            "alpha",
            DevcContainerStatus::Running,
        ));
        app.containers.push(App::create_test_container(
            "beta",
            DevcContainerStatus::Running,
        ));
        app.sort_and_preserve_selection(None);
        assert_eq!(app.containers[0].name, "alpha");
        assert_eq!(app.containers[1].name, "beta");

        // User selects beta (index 1)
        app.selected = 1;

        // Simulate refresh_containers: capture ID BEFORE replacing the list
        let prev_id = app.containers.get(app.selected).map(|c| c.id.clone());

        // Replace with reversed order (simulating HashMap non-determinism)
        app.containers = vec![
            App::create_test_container("beta", DevcContainerStatus::Running),
            App::create_test_container("alpha", DevcContainerStatus::Running),
        ];

        // Sort with the correctly captured prev_id
        app.sort_and_preserve_selection(prev_id);

        // After sort: alpha at 0, beta at 1
        assert_eq!(app.containers[0].name, "alpha");
        assert_eq!(app.containers[1].name, "beta");
        // Selection should still point to beta
        assert_eq!(app.selected, 1);
        assert_eq!(app.containers[app.selected].name, "beta");
    }
}
