# Changelog

## Unreleased

### CLI & Shell
- Interactive Unix `devc shell` sessions now use the shared host-side PTY relay, bringing live `SIGWINCH` terminal resize, container-to-host browser URL forwarding, and on-demand OAuth callback port forwarding to the CLI (matching the TUI)
- CLI `devc shell` now honors global `defaults.user` (overriding container `remote_user`, matching TUI behavior) and `defaults.shell` with `/bin/sh` fallback resolved in a single container `exec` call
- Propagate non-zero exit codes consistently when a CLI shell session is terminated by a signal, and preserve exact terminal settings on normal exit (only running `stty sane` on relay error/panic)
- Route CLI `tracing` logs to `stderr` instead of `stdout` so piped `devc shell` / `devc exec` commands produce clean `stdout`
- Use POSIX `/bin/sh` with an interruptible `SIGTERM` trap for the default `overrideCommand` keep-alive so minimal/Alpine images start without `/bin/bash` and `devc stop`/`down`/`rebuild` exit immediately (~0.1s instead of Docker's 10s SIGKILL timeout)

### Reliability & Architecture
- Replace `create_new` lock files with crash-safe OS advisory file locks (`flock` / `LockFileEx`) for `config.toml` and `containers.json` so crashed or `SIGKILL`ed processes can never wedge future saves
  - **Upgrade / downgrade note**: `config.toml.lock` and `containers.json.lock` intentionally remain on disk as 0-byte files under OS advisory locking. Older `devc` binaries (`<= 1.6.1`) treat any existing `.lock` file as held and will time out on save; if downgrading or running an older binary alongside this version, remove those `.lock` files first
- Move shared `ports`, `tunnel`, and `shell` modules into `devc-core` (with Unix PTY terminal handling implemented directly via `nix`), remove unused `bollard` workspace dependency, and decompose `devc-tui`'s `app` module into focused submodules

## 1.6.1

### Port Forwarding & Browser URLs
- Probe container listening ports at URL-open time instead of scanning URL strings, ensuring OAuth callback ports are forwarded reliably before opening the host browser

## 1.6.0

### Port Forwarding & Browser URLs
- Pre-forward OAuth callback ports embedded in outgoing browser URLs before launching the host browser

## 1.5.8

### Fixes
- Fix `auto_open_browser` so it only governs explicit `openBrowser` / `openBrowserOnce` port configs rather than opening browsers for unconfigured ports

## 1.5.7

### Lifecycle & Credentials
- Run lifecycle commands via login shell and export `GH_TOKEN` via `/etc/profile.d`

## 1.5.6

### Credentials
- Register the git credential helper at the system level so it works inside lifecycle hooks

## 1.5.5

### Credentials & Compose
- Inject credentials before running lifecycle commands in `compose up`

## 1.5.4

### Lifecycle UX
- Stream `postStartCommand` and `postAttachCommand` output to TUI Build logs and CLI stdout
- Fire `postAttachCommand` when attaching via CLI `devc shell`

## 1.5.3

### Port Forwarding
- Forward localhost URLs on-demand when triggered from container browser opens

## 1.5.2

### Settings
- Add global `auto_forward_ports` and `auto_open_browser` settings

## 1.5.1

### Browser Forwarding & Releases
- Forward browser URL open requests (`xdg-open`, `open`, `sensible-browser`) from container to host
- Pin Rust toolchain to 1.95.0, fix Clippy 1.95 lints, and ensure cross-compilation targets are installed in the release workflow

## 1.5.0

### CLI
- Add `--root` flag to `devc exec` for executing commands as root

## 1.4.8

### Fixes
- Fix selection preservation across container list replacement during refresh

## 1.4.7

### TUI UX
- Sort container list stably by status and name, preserving selection by container ID across refreshes

## 1.4.6

### Credentials
- Forward host SSH agent socket into containers for SSH-based git authentication

## 1.4.5

### Agent Sync
- Rewrite host home paths in injected Claude configuration (`.claude.json`)

## 1.4.4

### Credentials
- Inject host git identity (`user.name` / `user.email`) into containers

## 1.4.3

### Fixes
- Clear stale per-view state when switching between containers in the TUI

## 1.4.2

### Agent Sync
- Improve agent injection diagnostics with tracing, error visibility, nvm PATH fix, and TUI sync persistence

## 1.4.1

### Build Output UX
- Stream live Docker build logs to the Build Output view when pressing `l` during `Up`

## 1.4.0

### TUI UX
- Extract `spawn_container_op` helper and add operation spinner for `Adopt`, `Forget`, and `Reconnect`

## 1.3.9

### TUI UX
- Add arrow-key navigation to confirmation dialogs

## 1.3.8

### Cleanup
- Remove demo mode

## 1.3.7

### Credentials
- Inject credentials before lifecycle commands run

## 1.3.6

### Port Forwarding & Credentials
- Add auto-forward-all port behavior and per-registry credential resolution

## 1.3.5

### Build Output UX
- Stream lifecycle and dotfiles command output into the dedicated Build Output view only, instead of spilling verbose hook output into other TUI surfaces
- Add structured build stage tracking in the Build Output title with a shared dots spinner
- Insert clear stage markers into the Build Output log so transitions remain visible during long rebuilds
- Tighten stage labels in the Build Output header and markers for better scanability

### Fixes
- Stop using output text matching to decide when a build is complete; completion now comes from explicit terminal events
- Keep the Build Output close hint disabled until the build actually finishes
- Restore visibility of dotfiles install output and devcontainer lifecycle hook output during build and rebuild flows

## 1.1.1

### Fixes
- Include stderr detail in compose error messages instead of generic "compose up failed"
- Use actual runtime name (docker/podman) in compose error messages
- Start Podman API socket in devcontainer so `podman compose` works correctly

## 1.1.0

### Podman Improvements
- Install `podman-compose` in devcontainer for `podman compose` support
- Skip feature install tests that fail under rootless Podman (kernel setegid/setgroups limitation)
- Fix hardcoded `docker` in test cleanup to use provider runtime type

### E2E Testing
- Add Toolbox provider support across all e2e test suites
- Improve credential injection for multi-user container environments
- Fix test summary to show passed/failed counts only (drop misleading nextest skip count)
- Add `just test-e2e-docker`, `test-e2e-podman`, and `test-all` targets

### Docker Compose
- Fix compose lifecycle for Podman runtime

## 1.0.0

Initial stable release.

### Container Lifecycle
- Full devcontainer.json support: `image`, `build.dockerfile`, `dockerComposeFile`
- Container lifecycle management: init, up, down, start, stop, rebuild, adopt
- Docker and Podman runtime support
- Docker Compose multi-container projects

### Dev Container Features
- OCI-based feature installation from registries (ghcr.io, etc.)
- Variable substitution in devcontainer.json (`${localWorkspaceFolder}`, `${devcontainerId}`, etc.)
- All lifecycle commands: `initializeCommand`, `onCreateCommand`, `updateContentCommand`, `postCreateCommand`, `postStartCommand`, `postAttachCommand`
- `remoteEnv` and `containerEnv` environment variable support
- `runArgs`, `privileged`, `capAdd`, `securityOpt` container options
- `mounts`, `forwardPorts`, `appPort`, `portsAttributes` configuration

### TUI Dashboard
- Interactive terminal UI with vim-style navigation (j/k, g/G, Ctrl+d/u)
- Container detail view with logs viewer
- Port forwarding management panel
- Docker Compose services view
- Shell session management

### CLI
- Full command-line interface: `init`, `up`, `down`, `shell`, `run`, `build`, `start`, `stop`, `rm`, `rebuild`, `adopt`, `resize`, `list`, `config`
- Interactive container selection when name is omitted
- Global configuration via `~/.config/devc/config.toml`

### Networking & Security
- Port forwarding via socat tunnels with auto-forward detection
- SSH agent forwarding into containers
- Docker credential forwarding (credsStore, credHelpers, auths)
- Git credential forwarding (GitHub, GitLab, Bitbucket, Azure DevOps)
- Credential cache on tmpfs (RAM only, never written to disk)

### Other
- Dotfiles repository support (automatic clone and install)
- Persistent shell sessions with host-side PTY relay
- Container state persistence across restarts
- Cross-platform: Linux (x86_64, aarch64), macOS (x86_64, Apple Silicon), Windows
