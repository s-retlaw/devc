//! Mock-based command tests.
//!
//! These tests call command functions directly with a `ContainerManager`
//! backed by a `MockProvider`, avoiding any real container runtime.

use devc_cli::commands;
use devc_config::GlobalConfig;
use devc_core::test_support::MockProvider;
use devc_core::{ContainerState, DevcContainerStatus, StateStore};
use devc_provider::ProviderType;

/// Create a ContainerState with the given fields, pre-populated in the store.
/// Also creates a minimal devcontainer.json at the expected path so that
/// manager operations that load the config don't fail.
fn make_container(
    name: &str,
    status: DevcContainerStatus,
    container_id: Option<&str>,
    workspace: &std::path::Path,
) -> ContainerState {
    let devcontainer_dir = workspace.join(".devcontainer");
    std::fs::create_dir_all(&devcontainer_dir).ok();
    let config_path = devcontainer_dir.join("devcontainer.json");
    if !config_path.exists() {
        std::fs::write(&config_path, r#"{"image": "ubuntu:22.04"}"#).ok();
    }
    let mut cs = ContainerState::new(
        name.to_string(),
        ProviderType::Docker,
        config_path,
        workspace.to_path_buf(),
    );
    cs.status = status;
    cs.container_id = container_id.map(|s| s.to_string());
    cs
}

/// Build a ContainerManager backed by MockProvider with the given state.
fn test_manager(mock: MockProvider, store: StateStore) -> devc_core::ContainerManager {
    devc_core::ContainerManager::new_for_testing(Box::new(mock), GlobalConfig::default(), store)
}

/// Like `test_manager` but disables all credential forwarding and agent injection,
/// so tests that exercise `start`/`shell` flows don't pick up a mess of unrelated
/// exec calls from the surrounding test environment.
fn test_manager_minimal(mock: MockProvider, store: StateStore) -> devc_core::ContainerManager {
    let mut cfg = GlobalConfig::default();
    cfg.credentials.docker = false;
    cfg.credentials.git = false;
    cfg.credentials.gh = false;
    cfg.credentials.ssh_agent = false;
    cfg.agents.codex.enabled = Some(false);
    cfg.agents.claude.enabled = Some(false);
    cfg.agents.cursor.enabled = Some(false);
    cfg.agents.gemini.enabled = Some(false);
    devc_core::ContainerManager::new_for_testing(Box::new(mock), cfg, store)
}

/// Build a StateStore containing the given containers.
fn store_with(containers: Vec<ContainerState>) -> StateStore {
    let mut store = StateStore::new();
    for cs in containers {
        store.add(cs);
    }
    store
}

// ---- tests ----

#[tokio::test]
async fn test_start_already_running() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    // start on an already-running container should succeed (prints "already running")
    let result = commands::start(&manager, &name).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_stop_not_running() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Stopped,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    // stop on a non-running container should succeed (prints "not running")
    let result = commands::stop(&manager, &name).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_remove_force_running() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let calls = mock.calls.clone();
    let manager = test_manager(mock, store);

    // force remove on a running container should succeed
    let result = commands::remove(&manager, &name, true).await;
    assert!(result.is_ok(), "remove failed: {:?}", result.err());

    // Verify that Remove was called on the provider
    let recorded = calls.lock().unwrap();
    assert!(
        recorded.iter().any(|c| matches!(
            c,
            devc_core::test_support::MockCall::Remove { force: true, .. }
        )),
        "Expected a Remove call with force=true, got: {:?}",
        *recorded,
    );
}

#[tokio::test]
async fn test_remove_no_force_running_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    // remove without force on a running container should fail
    let result = commands::remove(&manager, &name, false).await;
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("cannot be removed") || err_msg.contains("--force"),
        "Expected error about force, got: {}",
        err_msg,
    );
}

#[tokio::test]
async fn test_list_with_containers() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    let result = commands::list(&manager, false, false).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_list_empty() {
    let store = StateStore::new();
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    // Should succeed and print "No containers found"
    let result = commands::list(&manager, false, false).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_down_calls_provider() {
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    let calls = mock.calls.clone();
    let manager = test_manager(mock, store);

    let result = commands::down(&manager, &name).await;
    assert!(result.is_ok(), "down failed: {:?}", result.err());

    // down should have called Stop on the provider
    let recorded = calls.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|c| matches!(c, devc_core::test_support::MockCall::Stop { .. })),
        "Expected a Stop call, got: {:?}",
        *recorded,
    );
}

#[tokio::test]
async fn test_config_shows_defaults() {
    // config(false) should succeed -- it reads/prints the config file
    let result = commands::config(false).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_find_container_by_name_through_start() {
    // Tests that find_container resolves by name (not just by ID)
    let tmp = tempfile::tempdir().unwrap();
    let cs = make_container(
        "my-unique-name",
        DevcContainerStatus::Stopped,
        Some("cid456"),
        tmp.path(),
    );
    let store = store_with(vec![cs]);
    let mock = MockProvider::new(ProviderType::Docker);
    // Set mock inspect to return Exited so that provider.start() is actually called
    *mock.inspect_result.lock().unwrap() = Ok(devc_core::test_support::mock_container_details(
        "cid456",
        devc_provider::ContainerStatus::Exited,
    ));
    let calls = mock.calls.clone();
    let manager = test_manager(mock, store);

    // Start by name should find the container and call start
    let result = commands::start(&manager, "my-unique-name").await;
    assert!(result.is_ok(), "start failed: {:?}", result.err());

    let recorded = calls.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|c| matches!(c, devc_core::test_support::MockCall::Inspect { .. })),
        "Expected an Inspect call, got: {:?}",
        *recorded,
    );
    assert!(
        recorded
            .iter()
            .any(|c| matches!(c, devc_core::test_support::MockCall::Start { .. })),
        "Expected a Start call, got: {:?}",
        *recorded,
    );
}

#[tokio::test]
async fn test_find_container_not_found() {
    let store = StateStore::new();
    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager(mock, store);

    let result = commands::start(&manager, "nonexistent").await;
    assert!(result.is_err());
    assert!(
        result.unwrap_err().to_string().contains("not found"),
        "Expected 'not found' error",
    );
}

/// Helper: write a devcontainer.json with a postAttachCommand into `workspace`.
fn write_devcontainer_with_post_attach(workspace: &std::path::Path) {
    let devcontainer_dir = workspace.join(".devcontainer");
    std::fs::create_dir_all(&devcontainer_dir).unwrap();
    std::fs::write(
        devcontainer_dir.join("devcontainer.json"),
        r#"{"image": "ubuntu:22.04", "postAttachCommand": "echo post-attach"}"#,
    )
    .unwrap();
}

/// Drive `shell_prepare` against a Running container and assert the MockProvider
/// recorded an Exec call for the postAttachCommand shell.
#[tokio::test]
async fn test_shell_runs_post_attach_on_running_container() {
    let tmp = tempfile::tempdir().unwrap();
    write_devcontainer_with_post_attach(tmp.path());

    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);

    let mock = MockProvider::new(ProviderType::Docker);
    let calls = mock.calls.clone();
    let manager = test_manager_minimal(mock, store);

    commands::shell_prepare(&manager, &name)
        .await
        .expect("shell_prepare");

    let recorded = calls.lock().unwrap();
    let ran_post_attach = recorded.iter().any(|c| {
        matches!(
            c,
            devc_core::test_support::MockCall::Exec { cmd, .. }
                if cmd == &["/bin/sh".to_string(), "-lc".to_string(), "echo post-attach".to_string()]
        )
    });
    assert!(
        ran_post_attach,
        "Expected postAttachCommand (`echo post-attach`) to be executed; got: {:?}",
        *recorded
    );
}

/// Drive `shell_prepare` against a Stopped container — it should start the
/// container, then run postAttachCommand.
#[tokio::test]
async fn test_shell_runs_post_attach_after_start() {
    let tmp = tempfile::tempdir().unwrap();
    write_devcontainer_with_post_attach(tmp.path());

    let cs = make_container(
        "myapp",
        DevcContainerStatus::Stopped,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);

    let mock = MockProvider::new(ProviderType::Docker);
    let calls = mock.calls.clone();
    let manager = test_manager_minimal(mock, store);

    commands::shell_prepare(&manager, &name)
        .await
        .expect("shell_prepare");

    let recorded = calls.lock().unwrap();
    // The start path runs first (invokes start_inner which may skip provider.start()
    // if the inspect mock claims the container is already running). What we care
    // about is that postAttachCommand fires regardless of the starting status.
    let ran_post_attach = recorded.iter().any(|c| {
        matches!(
            c,
            devc_core::test_support::MockCall::Exec { cmd, .. }
                if cmd == &["/bin/sh".to_string(), "-lc".to_string(), "echo post-attach".to_string()]
        )
    });
    assert!(
        ran_post_attach,
        "Expected postAttachCommand (`echo post-attach`) to be executed; got: {:?}",
        *recorded
    );
}

#[tokio::test]
async fn test_shell_prepare_populates_browser_forwarding_and_shell_defaults() {
    let tmp = tempfile::tempdir().unwrap();
    write_devcontainer_with_post_attach(tmp.path());

    let cs = make_container(
        "myapp",
        DevcContainerStatus::Running,
        Some("cid123"),
        tmp.path(),
    );
    let name = cs.name.clone();
    let store = store_with(vec![cs]);

    let mock = MockProvider::new(ProviderType::Docker);
    let manager = test_manager_minimal(mock, store);

    let prepared = commands::shell_prepare(&manager, &name)
        .await
        .expect("shell_prepare");

    assert_eq!(
        prepared.extra_env.get("BROWSER").map(String::as_str),
        Some("/usr/local/bin/xdg-open")
    );
    assert!(
        prepared.extra_env.contains_key("DEVC_BROWSER_QUEUE"),
        "Expected DEVC_BROWSER_QUEUE to be set in extra_env"
    );
    assert!(
        prepared
            .browser_queue_path
            .as_deref()
            .is_some_and(|p| p.ends_with(".devc-browser-queue")),
        "Expected browser_queue_path to end with .devc-browser-queue, got {:?}",
        prepared.browser_queue_path
    );
    assert!(prepared.auto_forward_enabled);
    assert_eq!(prepared.preferred_shell, "/bin/bash");
}
