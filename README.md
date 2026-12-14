# served

[简体中文](README.zh-CN.md)

served keeps your own projects running in the background: bots, webhooks, personal APIs, and
workers. Point it at a project directory that already runs, and served starts it, restarts it if it
crashes, keeps its logs, and lets you attach to its terminal at any time. It manages ordinary host
processes; there are no containers and nothing to build or upload.

**Not for** host-critical services such as `sshd`, login, or networking. served runs as a normal
user and is meant for services that can go down without locking you out of the machine.

Supported platforms: Linux (glibc and static musl binaries) and macOS, on amd64 and arm64.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/TunaFish2K/served/main/scripts/install-online.sh | sh
```

This needs `sudo`. It installs `served`, starts a per-user manager with systemd (Linux) or launchd
(macOS), and adds the manuals. Run the same command again to upgrade.

On servers, or when you only script served, add `-s -- --variant headless` after `sh`. The headless
build has every command but no interactive menu or configuration form.

Using another supervisor or a musl Linux system? Download a standalone `served-linux-*` or static
`served-linux-musl-*` `binary` asset from [Releases](https://github.com/TunaFish2K/served/releases)
and have your supervisor run `served daemon` as your user (the one-command installer targets Linux
glibc + systemd and macOS launchd only). See [Operating served](docs/OPERATIONS.md).

## Quick start

From your project directory:

```bash
served edit      # create .served.json5 and fill in the command
served enable    # register the service and start it
served list      # check that it is running
served attach    # watch its output; Ctrl-C detaches and leaves it running
```

Run `served` with no arguments to open the interactive service menu.

## Configuration

`served edit` creates a commented template. A typical config looks like this:

```json5
{
  name: "api",                 // unique; letters, digits, . _ -
  command: "python app.py",    // run with /bin/sh -c
  restart: "on-failure",       // never | on-failure | always
  persist_logs: true,          // keep logs on disk
  env: { PORT: "8080" },
}
```

| Field | Default | Meaning |
| --- | --- | --- |
| `cwd` | config file's directory | Working directory |
| `tty` | `true` | Run in a terminal; `false` uses pipes (attach is read-only) |
| `syncRowsCols` | `true` | Resize the service terminal to match yours when you attach |
| `restart` | `never` | When to restart after the program exits |
| `persist_logs` | `false` | Save output under `~/.local/state/served/logs/<name>/` |
| `log_max_bytes` / `log_max_files` | 10 MiB / 3 | Log rotation |
| `env` | `{}` | Extra environment variables; these override the manager's |

Changes take effect after `served restart`, which validates the new config before it stops the old
process. To keep configs outside a project directory, set `cwd` inside the config file and run
`served enable -f path/to/api.json5`. See `man 5 served` for all details.

## Everyday commands

| Command | What it does |
| --- | --- |
| `served` | Open the interactive menu |
| `served list` | Show all services and their state |
| `served get [name]` | Show one service and its state |
| `served attach [name]` | Connect to a service's terminal; Ctrl-C detaches |
| `served restart [name]` | Reload config and restart (also starts a stopped service) |
| `served stop [name]` / `start [name]` | Pause or resume without unregistering |
| `served history [name]` | Open the latest log; `--stdout` prints it |
| `served edit` | Edit the config |
| `served enable [-f path]` | Register and start a project or explicit config file |
| `served disable [name]` | Stop and unregister; logs on disk are kept |

Inside a project directory, you can leave out the name. Services come back after a reboot unless you
disable them. Add `--output json` for scripts ([CLI contract](docs/CLI-INTERFACE.md)). For every
command and option, see `man served`.

## When something goes wrong

1. `served list` shows whether the service is running, stopped, or restarting.
2. `served history <name> --stdout` prints the latest run's output, even if the service has exited.
   `served history <name> --list` lists earlier runs.
3. If the service keeps crashing, `served attach` says so and offers to open `latest.log`.
4. Set `persist_logs: true` to keep logs across runner restarts and rotations.

A service sees the environment the manager had when it started, plus its `env`. If you change
`/etc/profile` or similar, restart the manager.

## Limits

- No root services, containers, resource limits, dependency ordering, or health checks.
- Processes that detach themselves (`nohup`, `&`, daemonizing) are not stopped with the service.
- On macOS, projects in Desktop, Documents, or Downloads need Full Disk Access for
  `/usr/local/bin/served`.

## Uninstall

Run `./uninstall.sh` from the release package as the user who installed it. Your configs and logs
stay in place.

## More documentation

- `man served` and `man 5 served` are the full command and configuration reference.
- The **AI skill** teaches coding agents to set up and debug services with served. Copy
  [skills/served/](skills/served/SKILL.md) (installed at `/usr/local/share/served/skills/served/`, or
  `served-v<version>-skill.tar.gz` on Releases) into your agent's skills directory, then ask something
  like "use served to run my API and inspect why it restarted". Copy it again after upgrading served.
- [Operating served](docs/OPERATIONS.md): systemd, launchd, multiple users, upgrades, and runtime
  internals.
- [CLI contract](docs/CLI-INTERFACE.md): JSON output and exit codes for scripts.
- [External protocol](docs/PROTOCOL.md): public NDJSON v1 socket protocol (`served.sock`) for custom
  clients, dashboards, and SDKs.
- [Developing served](docs/DEVELOPMENT.md): building, testing, and releasing.

## License

[Unlicense](LICENSE): public domain, no warranty.
