//! Lifecycle commands: exec, shell, up, down, start, stop, build, rebuild

use anyhow::{anyhow, bail, Context, Result};
use devc_config::GlobalConfig;
use devc_core::{Container, ContainerManager, ContainerState, DevcContainerStatus};
use tokio::sync::mpsc;

use super::{find_container, find_container_in_cwd};

/// Run `f` with a fresh output channel whose lines are printed to stdout.
/// Drops the sender and awaits the reader task before returning, so the caller
/// sees `f`'s return value only after all streamed lines have been printed.
async fn with_stdout_stream<F, Fut, T>(f: F) -> T
where
    F: FnOnce(mpsc::UnboundedSender<String>) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let reader = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            println!("{}", line);
        }
    });
    let result = f(tx).await;
    let _ = reader.await;
    result
}

/// Execute a command in a container (raw docker/podman exec)
pub async fn exec(
    manager: &ContainerManager,
    container: &str,
    cmd: Vec<String>,
    root: bool,
) -> Result<()> {
    let state = find_container(manager, container).await?;

    if state.status != DevcContainerStatus::Running {
        bail!("Container '{}' is not running", state.name);
    }

    if cmd.is_empty() {
        bail!("No command specified");
    }

    // Prepare exec context: re-resolve compose ID, load feature env, set up credentials
    let exec_env = manager
        .prepare_exec_context(&state.id)
        .await
        .map_err(|e| anyhow!("{}", e))?;

    // Load config for remoteEnv/user/workdir (fallback if config is missing)
    let mut exec_config = match Container::from_config(&state.config_path) {
        Ok(container) => {
            let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            container.exec_config_with_feature_env(
                cmd,
                is_tty,
                true,
                exec_env.feature_remote_env.as_ref(),
            )
        }
        Err(_) => {
            let mut env = std::collections::HashMap::new();
            env.insert("TERM".to_string(), "xterm-256color".to_string());
            env.insert("COLORTERM".to_string(), "truecolor".to_string());
            env.insert("LANG".to_string(), "C.UTF-8".to_string());
            env.insert("LC_ALL".to_string(), "C.UTF-8".to_string());
            devc_provider::ExecConfig {
                cmd,
                env,
                working_dir: None,
                user: None,
                tty: std::io::IsTerminal::is_terminal(&std::io::stdin()),
                stdin: true,
                privileged: false,
            }
        }
    };

    // Override user to root if --root flag was passed
    if root {
        exec_config.user = Some("root".to_string());
    }

    // Inject GH_TOKEN if resolved from host
    if let Some(ref token) = exec_env.gh_token {
        exec_config
            .env
            .insert("GH_TOKEN".to_string(), token.clone());
    }

    // Build runtime args for direct spawn with inherited stdio
    let (program, prefix) = manager
        .runtime_args_for(&state)
        .map_err(|e| anyhow!("{}", e))?;

    let mut args: Vec<String> = prefix;
    args.push("exec".to_string());

    // TTY and stdin flags
    if exec_config.tty {
        args.push("-it".to_string());
    } else {
        args.push("-i".to_string());
    }

    if let Some(ref workdir) = exec_config.working_dir {
        args.push("--workdir".to_string());
        args.push(workdir.clone());
    }

    if let Some(ref user) = exec_config.user {
        args.push("--user".to_string());
        args.push(user.clone());
    }

    for (key, val) in &exec_config.env {
        args.push("-e".to_string());
        args.push(format!("{}={}", key, val));
    }

    args.push(exec_env.container_id.clone());
    args.extend(exec_config.cmd);

    let status = std::process::Command::new(&program)
        .args(&args)
        .status()
        .context("Failed to spawn command")?;

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

/// Resolved state needed to attach a shell: fresh state, runtime args, exec env, extra env.
#[doc(hidden)]
pub struct ShellPrepared {
    pub state: ContainerState,
    pub program: String,
    pub prefix: Vec<String>,
    pub exec_env: devc_core::ExecEnv,
    pub extra_env: std::collections::HashMap<String, String>,
    pub browser_queue_path: Option<String>,
    pub auto_forward_enabled: bool,
    pub preferred_shell: String,
    pub default_user: Option<String>,
}

/// Everything the `shell` command does up to (but not including) actually attaching:
/// start the container if needed, prepare exec context, run postAttachCommand.
/// Extracted for testability — `ssh_to_container` spawns a real subprocess and
/// is not mockable. Public only so integration tests in `tests/` can call it.
#[doc(hidden)]
pub async fn shell_prepare(manager: &ContainerManager, container: &str) -> Result<ShellPrepared> {
    let state = find_container(manager, container).await?;

    if state.status != DevcContainerStatus::Running {
        if !(state.status == DevcContainerStatus::Stopped
            || state.status == DevcContainerStatus::Created)
        {
            bail!(
                "Container '{}' is not running (status: {})",
                state.name,
                state.status
            );
        }
        println!("Starting container '{}'...", state.name);
        with_stdout_stream(|tx| async move {
            manager
                .start_with_channels(&state.id, None, Some(&tx))
                .await
        })
        .await?;
    }

    // Re-fetch state after (optionally) starting — prepare_exec_context handles credentials + feature env
    let state = find_container(manager, container).await?;
    let (program, prefix) = manager
        .runtime_args_for(&state)
        .map_err(|e| anyhow!("{}", e))?;
    let exec_env = manager
        .prepare_exec_context(&state.id)
        .await
        .map_err(|e| anyhow!("{}", e))?;
    print_credential_status(&exec_env);
    let mut extra_env = build_shell_extra_env(&exec_env);
    let parsed = Container::from_config(&state.config_path).ok();
    let global_config = manager.global_config();
    let browser_queue_path = devc_core::browser_forward::configure_browser_forwarding_env(
        &state,
        parsed.as_ref(),
        global_config,
        &mut extra_env,
    );
    let auto_forward_enabled = global_config.defaults.auto_forward_ports != Some(false);
    let preferred_shell = global_config.defaults.shell.clone();
    let default_user = global_config.defaults.user.clone();

    // Log-not-fail: a failing postAttach shouldn't block the user's shell.
    let state_id = state.id.clone();
    if let Err(e) = with_stdout_stream(|tx| async move {
        manager
            .run_post_attach_command_with_output(&state_id, Some(&tx))
            .await
    })
    .await
    {
        eprintln!("warning: postAttachCommand failed: {}", e);
    }

    Ok(ShellPrepared {
        state,
        program,
        prefix,
        exec_env,
        extra_env,
        browser_queue_path,
        auto_forward_enabled,
        preferred_shell,
        default_user,
    })
}

/// Open a shell in a container, optionally running a command
pub async fn shell(manager: &ContainerManager, container: &str, cmd: Vec<String>) -> Result<()> {
    let prepared = shell_prepare(manager, container).await?;
    ssh_to_container(&prepared, &cmd).await
}

/// Print a one-line credential forwarding status
fn print_credential_status(exec_env: &devc_core::ExecEnv) {
    if exec_env.docker_registries > 0
        || exec_env.git_hosts > 0
        || exec_env.git_identity_injected
        || exec_env.ssh_auth_sock.is_some()
    {
        let identity_note = if exec_env.git_identity_injected {
            " (git identity forwarded)"
        } else {
            ""
        };
        let ssh_note = if exec_env.ssh_auth_sock.is_some() {
            " + SSH agent"
        } else {
            ""
        };
        eprintln!(
            "Forwarding credentials: {} Docker registries, {} Git hosts{}{}",
            exec_env.docker_registries, exec_env.git_hosts, identity_note, ssh_note
        );
    } else {
        eprintln!("No host credentials found (run 'docker login' to store Docker credentials)");
    }
}

/// Build extra env vars for shell sessions from ExecEnv (GH_TOKEN + feature remoteEnv)
fn build_shell_extra_env(
    exec_env: &devc_core::ExecEnv,
) -> std::collections::HashMap<String, String> {
    let mut env = std::collections::HashMap::new();
    if let Some(ref feature_env) = exec_env.feature_remote_env {
        env.extend(feature_env.clone());
    }
    if let Some(ref token) = exec_env.gh_token {
        env.insert("GH_TOKEN".to_string(), token.clone());
    }
    if let Some(ref sock) = exec_env.ssh_auth_sock {
        env.insert("SSH_AUTH_SOCK".to_string(), sock.clone());
    }
    env
}

/// Connect to container, preferring SSH over stdio when explicitly enabled,
/// otherwise using the shared host-side PTY relay on interactive Unix terminals.
async fn ssh_to_container(prepared: &ShellPrepared, cmd: &[String]) -> Result<()> {
    let state = &prepared.state;
    let container_id = &prepared.exec_env.container_id;
    let program = &prepared.program;
    let prefix = &prepared.prefix;
    let extra_env = &prepared.extra_env;

    // Check if SSH is available for this container
    let ssh_available = state
        .metadata
        .get("ssh_available")
        .map(|v| v == "true")
        .unwrap_or(false);

    // Resolve effective user and workspace_folder: global default > metadata > devcontainer.json
    let parsed = Container::from_config(&state.config_path).ok();
    let effective_user = prepared
        .default_user
        .clone()
        .or_else(|| state.metadata.get("remote_user").cloned())
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|c| c.devcontainer.effective_user().map(|s| s.to_string()))
        });
    let workspace_folder = state.metadata.get("workspace_folder").cloned().or_else(|| {
        parsed
            .as_ref()
            .and_then(|c| c.devcontainer.workspace_folder.clone())
    });

    if ssh_available {
        match ssh_via_dropbear(
            state,
            container_id,
            cmd,
            program,
            prefix,
            workspace_folder.as_deref(),
            extra_env,
        )
        .await
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                // SSH exited with non-zero but we should still respect that
                std::process::exit(status.code().unwrap_or(1));
            }
            Err(e) => {
                eprintln!(
                    "Warning: SSH connection failed ({}), falling back to PTY/exec",
                    e
                );
            }
        }
    }

    // On Unix with an interactive TTY, use the shared host-side PTY relay so CLI
    // shells get proper SIGWINCH resize handling, browser-open forwarding, and
    // on-demand OAuth callback port forwarding (matching the TUI).
    #[cfg(unix)]
    if std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        return run_pty_shell(prepared, cmd, effective_user, workspace_folder).await;
    }

    // Fallback to direct exec for non-TTY/piped invocations and Windows
    exec_shell_fallback(
        program,
        prefix,
        container_id,
        &prepared.preferred_shell,
        cmd,
        effective_user.as_deref(),
        workspace_folder.as_deref(),
        extra_env,
    )
    .await
}

/// Run an interactive shell (or interactive command) through the shared host-side PTY relay.
#[cfg(unix)]
async fn run_pty_shell(
    prepared: &ShellPrepared,
    cmd: &[String],
    user: Option<String>,
    working_dir: Option<String>,
) -> Result<()> {
    let container_id = prepared.exec_env.container_id.clone();
    let args = if cmd.is_empty() {
        Vec::new()
    } else {
        vec!["-lc".to_string(), shell_words::join(cmd)]
    };

    let config = devc_core::shell::ShellConfig {
        runtime_program: prepared.program.clone(),
        runtime_prefix: prepared.prefix.clone(),
        container_id,
        shell: prepared.preferred_shell.clone(),
        args,
        user,
        working_dir,
        env: prepared.extra_env.clone(),
        browser_queue_path: prepared.browser_queue_path.clone(),
        auto_forward_enabled: prepared.auto_forward_enabled,
        detach_enabled: false,
    };

    let mut pty =
        devc_core::shell::PtyShell::spawn(&config).context("Failed to spawn PTY shell session")?;

    // Run relay on a blocking thread so tokio worker threads stay free to serve
    // on-demand PortForwarder tasks and Handle::current().block_on() works safely.
    let (reason, exit_status) = match tokio::task::spawn_blocking(move || {
        let reason = pty.relay(false);
        let status = pty.wait_status();
        (reason, status)
    })
    .await
    {
        Ok(res) => res,
        Err(e) => {
            devc_core::shell::reset_terminal();
            return Err(anyhow!("PTY relay task panicked: {}", e));
        }
    };

    match reason {
        devc_core::shell::ShellExitReason::Exited | devc_core::shell::ShellExitReason::Detached => {
            // RawModeGuard already restored the exact original Termios on normal exit.
            if let Ok(status) = exit_status {
                if !status.success() {
                    std::process::exit(status.code().unwrap_or(1));
                }
            }
            Ok(())
        }
        devc_core::shell::ShellExitReason::Error(e) => {
            devc_core::shell::reset_terminal();
            Err(anyhow!("Shell relay I/O error: {}", e))
        }
    }
}

/// Connect via SSH over stdio using dropbear in inetd mode
async fn ssh_via_dropbear(
    state: &ContainerState,
    container_id: &str,
    cmd: &[String],
    program: &str,
    prefix: &[String],
    working_dir: Option<&str>,
    extra_env: &std::collections::HashMap<String, String>,
) -> Result<std::process::ExitStatus> {
    let user = state
        .metadata
        .get("remote_user")
        .map(|s| s.as_str())
        .unwrap_or("root");

    // Get the SSH key path
    let key_path = GlobalConfig::data_dir()
        .map(|d| d.join("ssh/id_ed25519"))
        .context("Failed to get data directory")?;

    if !key_path.exists() {
        bail!("SSH key not found at {:?}", key_path);
    }

    // Build the proxy command using runtime args from the provider
    // Dropbear runs as daemon on 127.0.0.1:2222, we use socat to connect
    // Shell-quote container_id for safe interpolation into ProxyCommand
    let quoted_id = format!("'{}'", container_id.replace('\'', "'\\''"));
    let prefix_str = if prefix.is_empty() {
        String::new()
    } else {
        format!("{} ", prefix.join(" "))
    };
    let proxy_cmd = format!(
        "{} {}exec -i {} socat - TCP:127.0.0.1:2222",
        program, prefix_str, quoted_id
    );

    let key_path_str = key_path
        .to_str()
        .ok_or_else(|| anyhow!("SSH key path contains invalid UTF-8"))?;

    // Get terminal environment from host to pass through
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string());
    let colorterm = std::env::var("COLORTERM").unwrap_or_else(|_| "truecolor".to_string());

    let mut args = vec![
        "-o".to_string(),
        format!("ProxyCommand={}", proxy_cmd),
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        "UserKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
        // Pass through terminal and locale settings + extra env (feature remoteEnv, GH_TOKEN)
        "-o".to_string(),
        {
            let mut set_env = format!(
                "SetEnv=TERM={} COLORTERM={} LANG=C.UTF-8 LC_ALL=C.UTF-8",
                term, colorterm
            );
            for (key, val) in extra_env {
                set_env.push_str(&format!(" {}={}", key, val));
            }
            set_env
        },
        "-i".to_string(),
        key_path_str.to_string(),
        "-t".to_string(), // Force PTY allocation
        format!("{}@localhost", user),
    ];

    // Append command if provided — SSH runs it in a login shell and exits
    if !cmd.is_empty() {
        args.push("--".to_string());
        args.extend(cmd.iter().cloned());
    } else if let Some(wd) = working_dir {
        // For interactive shells, cd to the workspace folder
        args.push("--".to_string());
        args.push(format!("cd {} && exec $SHELL -l", shell_words::join([wd])));
    }

    let status = std::process::Command::new("ssh")
        .args(&args)
        .status()
        .context("Failed to spawn SSH")?;

    Ok(status)
}

/// Fallback to direct exec (for non-TTY/piped commands and Windows)
#[allow(clippy::too_many_arguments)]
async fn exec_shell_fallback(
    program: &str,
    prefix: &[String],
    container_id: &str,
    preferred_shell: &str,
    cmd: &[String],
    user: Option<&str>,
    working_dir: Option<&str>,
    extra_env: &std::collections::HashMap<String, String>,
) -> Result<()> {
    // Build container-side argv in a single exec call (falling back to /bin/sh if preferred is absent)
    let extra_args: Vec<String> = if cmd.is_empty() {
        Vec::new()
    } else {
        // Use login shell to get login PATH and profile.d exports
        vec!["-lc".to_string(), shell_words::join(cmd)]
    };
    let shell_args = devc_core::shell::shell_launch_args(preferred_shell, &extra_args);

    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());

    let mut args: Vec<String> = prefix.to_vec();
    args.push("exec".to_string());
    args.push(if is_tty { "-it" } else { "-i" }.to_string());
    if let Some(u) = user {
        args.push("--user".to_string());
        args.push(u.to_string());
    }
    if let Some(wd) = working_dir {
        args.push("--workdir".to_string());
        args.push(wd.to_string());
    }
    for (key, val) in extra_env {
        args.push("-e".to_string());
        args.push(format!("{}={}", key, val));
    }
    args.push(container_id.to_string());
    args.extend(shell_args);

    let status = std::process::Command::new(program)
        .args(&args)
        .status()
        .context("Failed to spawn shell")?;

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

/// Resize container terminal to match current terminal size
pub async fn resize(
    manager: &ContainerManager,
    container: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<()> {
    // Load state directly to avoid provider connection issues
    let state_store = devc_core::StateStore::load()?;

    let state = match container {
        Some(ref name) => state_store
            .get(name)
            .or_else(|| state_store.find_by_name(name))
            .ok_or_else(|| anyhow!("Container '{}' not found", name))?,
        None => {
            let cwd = std::env::current_dir()?;
            state_store
                .find_by_workspace(&cwd)
                .ok_or_else(|| anyhow!("No container found for current directory"))?
        }
    };

    if state.status != DevcContainerStatus::Running {
        bail!("Container '{}' is not running", state.name);
    }

    let container_id = state
        .container_id
        .as_ref()
        .ok_or_else(|| anyhow!("Container has no container ID"))?;

    // Get runtime args from the container's provider
    let (program, prefix) = manager
        .runtime_args_for(state)
        .map_err(|e| anyhow!("{}", e))?;

    // Get terminal size - use args if provided, otherwise detect
    let (cols, rows) = match (cols, rows) {
        (Some(c), Some(r)) => (c, r),
        _ => crossterm::terminal::size().context(
            "Could not determine terminal size. Use --cols and --rows to specify manually.",
        )?,
    };

    // Build the resize command
    let resize_cmd = format!(
        "stty rows {} cols {} 2>/dev/null; pkill -SIGWINCH tmux 2>/dev/null; pkill -SIGWINCH nvim 2>/dev/null",
        rows, cols
    );

    let mut args: Vec<String> = prefix;
    args.extend([
        "exec".to_string(),
        container_id.to_string(),
        "bash".to_string(),
        "-c".to_string(),
        resize_cmd,
    ]);

    let status = std::process::Command::new(&program)
        .args(&args)
        .status()
        .context("Failed to exec resize command")?;

    if status.success() {
        println!("Resized '{}' to {}x{}", state.name, cols, rows);
    } else {
        bail!("Failed to resize container");
    }

    Ok(())
}

/// Build a container
pub async fn build(
    manager: &ContainerManager,
    container: Option<String>,
    no_cache: bool,
) -> Result<()> {
    let state = match container {
        Some(name) => find_container(manager, &name).await?,
        None => {
            // Try current directory, init if not found
            match find_container_in_cwd(manager).await {
                Ok(state) => state,
                Err(_) => {
                    println!("No container found for current directory, initializing...");
                    manager.init(&std::env::current_dir()?).await?
                }
            }
        }
    };

    if no_cache {
        println!("Building '{}' (no cache)...", state.name);
    } else {
        println!("Building '{}'...", state.name);
    }

    let image_id = manager.build_with_options(&state.id, no_cache).await?;
    println!("Built image: {}", image_id);

    Ok(())
}

/// Start a container
pub async fn start(manager: &ContainerManager, container: &str) -> Result<()> {
    let state = find_container(manager, container).await?;

    if state.status == DevcContainerStatus::Running {
        println!("Container '{}' is already running", state.name);
        return Ok(());
    }

    if !state.can_start() {
        bail!(
            "Container '{}' cannot be started in {} state",
            state.name,
            state.status
        );
    }

    println!("Starting '{}'...", state.name);
    with_stdout_stream(|tx| async move {
        manager
            .start_with_channels(&state.id, None, Some(&tx))
            .await
    })
    .await?;
    println!("Started '{}'", state.name);

    Ok(())
}

/// Stop a container
pub async fn stop(manager: &ContainerManager, container: &str) -> Result<()> {
    let state = find_container(manager, container).await?;

    if state.status != DevcContainerStatus::Running {
        println!("Container '{}' is not running", state.name);
        return Ok(());
    }

    println!("Stopping '{}'...", state.name);
    manager.stop(&state.id).await?;
    println!("Stopped '{}'", state.name);

    Ok(())
}

/// Build, create, and start a container
pub async fn up(manager: &ContainerManager, container: Option<String>) -> Result<()> {
    let state = match container {
        Some(name) => find_container(manager, &name).await?,
        None => {
            // Try current directory, init if not found
            match find_container_in_cwd(manager).await {
                Ok(state) => state,
                Err(_) => {
                    println!("No container found for current directory, initializing...");
                    manager.init(&std::env::current_dir()?).await?
                }
            }
        }
    };

    println!("Starting '{}'...", state.name);

    with_stdout_stream(|tx| async move {
        manager
            .up_with_progress(&state.id, None, Some(&tx), None)
            .await
    })
    .await?;

    println!("Container '{}' is running", state.name);
    println!("\nConnect with: devc shell {}", state.name);

    Ok(())
}

/// Stop and remove a container (but keep state so it can be recreated with `up`)
pub async fn down(manager: &ContainerManager, container: &str) -> Result<()> {
    let state = find_container(manager, container).await?;

    println!("Stopping '{}'...", state.name);
    manager.down(&state.id).await?;
    println!("Stopped '{}'", state.name);
    println!("\nRun 'devc up {}' to start it again.", state.name);

    Ok(())
}

/// Rebuild a container (destroy and rebuild, optionally with provider migration)
pub async fn rebuild(
    manager: &ContainerManager,
    container: &str,
    no_cache: bool,
    skip_confirm: bool,
) -> Result<()> {
    let state = find_container(manager, container).await?;

    // Check for provider change
    let current_provider = manager
        .provider_type()
        .ok_or_else(|| anyhow::anyhow!("Not connected to a container provider"))?;
    let provider_changed = state.provider != current_provider;

    // Show confirmation unless --yes
    if !skip_confirm {
        println!("Rebuild '{}'?", state.name);
        if provider_changed {
            println!(
                "  Warning: Provider will change: {} -> {}",
                state.provider, current_provider
            );
        }
        if no_cache {
            println!("  Warning: Cache disabled - full rebuild");
        }
        print!("Continue? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;

        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let input = input.trim().to_lowercase();

        if input != "y" && input != "yes" {
            println!("Cancelled.");
            return Ok(());
        }
    }

    // Execute rebuild
    println!("Rebuilding '{}'...", state.name);
    manager.rebuild(&state.id, no_cache).await?;
    println!("Rebuilt '{}' successfully", state.name);

    Ok(())
}
