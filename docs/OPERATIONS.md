# Operating served

This guide covers host integration, upgrades, and runtime behavior. For everyday use, see the
[README](../README.md). For the command and configuration reference, see `man served` and
`man 5 served`.

## Running the manager

The manager is a foreground process that any supervisor can run. Start it as the target user with
that user's normal `HOME`:

```bash
served daemon
```

- `served shutdown`, `SIGTERM`, or `SIGINT` stops it gracefully along with all runners. Enabled
  registrations are kept for the next start.
- `served daemon --handoff` replaces the running manager with the requesting executable and keeps
  runners and service PIDs.
- `served daemon --relinquish` exits the manager with status 75 and keeps runners for another
  supervisor to adopt.

The manager records its environment when it starts. Changes to shell startup files such as
`/etc/profile` reach services only after the manager restarts.

## systemd (Linux)

The full Linux package installs the shared `/usr/local/bin/served` and
`/etc/systemd/system/served@.service` with `sudo`, then enables and starts `served@$USER.service` at
`multi-user.target`. Run the installer as the normal user who will own the manager. served itself
does not call `systemctl` or D-Bus.

The template uses `User=%i`. Each instance gets that account's login environment, home directory,
socket, registry, runners, and services. It refuses the `root` instance, does not set `Group=`,
and sets `NoNewPrivileges=no` so per-service `noNewPrivileges` (default `true`) controls privilege
elevation on Linux rather than locking down the entire manager irreversibly.
To add another account:

```bash
sudo systemctl enable --now served@alice.service
```

- `systemctl reload "served@$USER.service"` performs a manager handoff.
- `systemctl restart` and `systemctl stop` stop that account's runners.
- If a manager exits unexpectedly, systemd starts it again and it adopts the surviving runners.

**Upgrades** keep every instance's enabled and active state. When the shared binary changes, the
installer reloads every active `served@*.service`. If a handoff fails, that instance gets a
controlled restart. Stopped instances stay stopped. If a file or service step fails, the installer
restores the previous shared files and tries to restore each instance's recorded state. When
upgrading an active instance that was originally started under an older unit with
`NoNewPrivileges=yes`, an in-place reload cannot clear the inherited kernel flag, so the installer
prints a reminder to run `sudo systemctl restart <unit>` for that instance.

**Legacy layouts**: the installer detects `/etc/systemd/system/served.service`,
`~/.config/systemd/user/served.service`, and `~/.local/bin/served`, and checks that a fixed unit
belongs to the invoking account. An active fixed service is upgraded, relinquishes its socket, and is
adopted by the new template instance. If that handoff is unavailable, a controlled stop is used
instead. Old files are deleted only after the new instance reaches its requested state. Custom XDG
directories are reported but not moved.

**Uninstall**: `./uninstall.sh` from the package disables and stops only the invoking account's
instance and keeps its configuration and state. The shared binary and template stay while any other
instance is enabled or active. Otherwise a separate `y/N` prompt decides whether they are removed.
Non-interactive runs that need confirmation stop without changing anything.

## launchd (macOS)

The full macOS package installs `/usr/local/bin/served` and a per-user LaunchDaemon at
`/Library/LaunchDaemons/io.github.tunafish2k.served.<uid>.plist`. The plist is owned by root, but
`UserName` runs the manager and all services as the installing user, with that user's home, login
shell, primary group, socket, registry, runners, and logs. It does not need a graphical login.

The first installation bootstraps and starts the invoking user's daemon. An upgrade replaces the
shared binary and then hands off every active served LaunchDaemon. If the current user's plist
changes, the installer relinquishes the manager before bootstrapping the new plist, so the new
manager adopts the existing runners. On failure, the old binary, plist, and active managers are
restored. An instance that was not loaded stays unloaded.

`./uninstall.sh` removes only the invoking user's LaunchDaemon and keeps configuration and state.
The shared binary stays while another served LaunchDaemon exists; otherwise a `y/N` prompt decides.

macOS privacy controls can block a LaunchDaemon from reading Desktop, Documents, or Downloads.
Grant Full Disk Access to `/usr/local/bin/served`, or keep projects somewhere else. Release
binaries are ad-hoc signed and not notarized.

## Installer variants

The online installer installs the full build on first install. Upgrades keep the installed variant
unless `--variant full|headless` is given; older installs count as full. If no asset exists for the
selected variant, installation fails instead of falling back to the other one. The headless build
drops the management TUI and configuration form and keeps every CLI command, PTY support, and
attach. Use `served version --output json` to see which build is installed.

The installer detects the OS and architecture, downloads the full package and its SHA-256 sidecar,
verifies the checksum, and then runs the packaged installer. The Linux package contains `served`,
`served@.service`, `install.sh`, `uninstall.sh`, manuals, the AI skill, the READMEs, and the license.
The macOS package ships `served.plist` instead of the systemd template.

On Linux, GitHub Releases also publish standalone static musl binaries
(`served-linux-musl-<arch>-v<version>-binary` and `-headless-binary` with `.sha256` sidecars) for
musl or non-systemd environments. The one-command installer and systemd full archives target Linux
glibc + systemd (and macOS launchd) only.

## Supervision model

- The manager runs as a normal user. Only that user can read and write its socket.
- Each service has its own runner under `$HOME/.local/state/served/runtime/runners/<name>/`. The
  runner owns the process, PTY, log cache, restart state, and crash-loop window, so a manager crash
  does not stop the service.
- After an unexpected manager restart, the manager scans enabled symlink registrations, adopts live
  runners without restarting them, and recreates services whose runners are missing.
- Each service runs in its own process group. Stopping sends `SIGTERM` to the group, then `SIGKILL`
  after a timeout, and confirms the leader was reaped. A failed stop or restart returns an error. A
  manager crash does not run this cleanup.
- Children that detach with `nohup`, background jobs, or daemonization fall outside this cleanup.
- Upgrading from the old worker architecture may require one controlled restart.

### Stop, start, and recovery

`served stop` cancels automatic restarts, even with `restart: "always"`, and keeps the registration,
runner, and history. The stop survives handoff, relinquish, and manager crash recovery while the
runner is alive. There is no durable stop flag: after a normal shutdown and fresh start, or a host
reboot, enabled services start again. Use `served disable` to prevent that.

### Registry format and legacy upgrades

`~/.config/served/enabled/<name>` is always a symlink:

- `served enable` links to the service directory (loading `.served.json5` or deprecated `.served.json`).
- `served enable -f <path>` links directly to the explicit configuration file.

Working directories are always configured via `cwd` inside the configuration file (defaulting to the
configuration file's directory).

Legacy registrations from earlier versions — non-symlink JSON files under `~/.config/served/enabled/`,
definitions under `~/.config/served/run/`, and `runners/<name>/transient.json` — are **ignored with
a warning** and left untouched on disk without affecting valid symlinked services. Both `install.sh`
and `install-macos.sh` print a prominent notice when any legacy records are detected. To migrate:

1. For legacy non-symlink files in `enabled/`: set `cwd` inside the service's configuration file,
   remove the old file, and run `served enable [-f <path>]`.
2. For legacy `run/` definitions: create a `.served.json5` file and register it with `served enable`.

## Logs

Each process start, including automatic and manual restarts, creates a new history record. The
runner owns the history, so a manager restart keeps it.

With `persist_logs: true`, logs are written to `$HOME/.local/state/served/logs/<name>/` (directory
mode `0700`, files `0600`). The current run writes to `latest.log`. When it reaches `log_max_bytes`,
it is archived as `YYYYMMDD-HHMMSS.log` using the run's start time, with a `-1`, `-2`, … suffix on name
clashes, and `.latest.started` stores that start time. `log_max_files` archives are kept along with
`latest.log`.

With `persist_logs: false`, the runner keeps the current record and the latest 100 records in memory.
They survive a manager restart and are cleared when the runner exits. `served history --stdout` and
`--output json` read both kinds. If persistent storage fails, the service falls back to memory history and
the manager logs a warning.

TTY history stores raw PTY bytes. Pipe history merges stdout and stderr in event order. History views
strip ANSI and invisible control sequences.

### Attach and crash loops

An attach session first shows the latest 48 cleaned lines of the current run (about 16 KiB at most).
This snapshot is never sent to the service and does not reproduce the PTY screen state. The previous
screen is restored when the session ends. Terminal dimensions are sent in the initial `attach`
request and updated inline via `attach_resize` events on the same NDJSON connection. Detaching does
not reset the PTY size.

The runner counts non-zero exits and start errors in a rolling 60-second window. If attach finds the
service stopped after three failures, it reports a crash loop. In an interactive terminal it then asks
`Open latest.log? [y/N]` (in the TUI, `y`/Enter opens the log and `n`/Esc cancels). After the editor
closes, attach reports the original error and does not retry.

## Compatibility

Public clients communicate with the manager over `$HOME/.local/state/served/runtime/served.sock`
using the NDJSON v1 protocol (see [PROTOCOL.md](PROTOCOL.md)), while manager lifecycle controls
(`shutdown`, `handoff`, `relinquish`) use the private `$HOME/.local/state/served/runtime/control.sock`
(`0600`). CLI `--output json` uses the aligned `version: 1` single-shot envelope (without connection
`id`/`reply_to`), and internal manager-to-runner IPC uses runner protocol v2.

Upgrading from older releases (`<= v0.18.0`, which used binary length-prefixed frames without
`control.sock`) does not perform an in-place hot upgrade: both `install.sh` and `install-macos.sh`
detect the legacy protocol socket layout, print a prominent notice, and perform a single controlled
restart so the manager and runners cleanly switch to NDJSON v1 and runner protocol v2. Subsequent
upgrades within the same protocol era continue to use zero-downtime `handoff` and `relinquish`.
