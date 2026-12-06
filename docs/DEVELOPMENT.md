# Developing served

You need these steps only to work on served itself. To deploy a project, use a release package (see
the [README](../README.md)).

Core requirements are in [REQUIREMENTS.md](../REQUIREMENTS.md), and technical decisions are in
[TECH-STACK.md](../TECH-STACK.md).

## Build and test

```bash
make bootstrap       # Install same-OS amd64 and arm64 targets
make check           # Format, clippy, and native tests
make msrv-check      # Compile every target with Rust 1.85
make build-headless  # Build headless into target/headless/release/served
make check-headless  # Check and test the headless build
make build-cross     # Build the other host architecture
make build-all       # Build both host architectures
make dist            # Package both host architectures
make source-dist     # Create the deterministic source archive
make shellcheck      # Check all repository shell scripts
make installer-check # Test the online installer with mocks
make systemd-check   # Validate the systemd template
make launchd-check   # Validate the launchd template
make linux-check     # Run the Linux checks in Docker
```

`make run` starts an isolated manager with `HOME` under `.dev/`. In another terminal, run
`make cli ARGS="list"` (or any other served command) against that manager.

Linux cross builds use Zig 0.16.0 and cargo-zigbuild 0.23.0. Builds do not cross operating systems:
macOS builds both macOS architectures, and Linux builds both Linux architectures. The Docker check runs
on Rust 1.85. Local builds and CI use stable unless `RUST_TOOLCHAIN` names another installed rustup
toolchain.

## Documentation

`docs/man/served.1` and `docs/man/served.5` (mdoc) are the source for the command and configuration
reference. After editing them, run `make docs` and commit the regenerated
`skills/served/references/`. `make docs-check` validates rendering, references, packaging, repair,
and rollback without installing system files. `make skill-dist` writes the standalone skill archive
and checksum to `dist/`. These targets need Python 3.9+ and mandoc.

The READMEs are for users. Put host integration and runtime details in
[OPERATIONS.md](OPERATIONS.md) and the scripting contract in [CLI-INTERFACE.md](CLI-INTERFACE.md).

## Releases

Push a `v<semver>` tag that matches the version in `Cargo.toml`. The workflow builds and tests macOS
and Linux binaries for amd64 and arm64, then creates a GitHub Release. Linux glibc binaries require
glibc 2.17 or later; Linux musl releases publish standalone static binaries (`full` and `headless`,
without a systemd archive or one-command installer). macOS amd64 targets 10.12 or later, and arm64
targets 11.0 or later. There are no Windows builds. macOS binaries are ad-hoc signed and not
notarized.

Assets for tag `vX.Y.Z`, each with a `.sha256` sidecar:

```text
served-{os}-{arch}-vX.Y.Z-binary                 # executable only
served-{os}-{arch}-vX.Y.Z-full.tar.gz            # + systemd or launchd integration, manuals, skill
served-{os}-{arch}-vX.Y.Z-headless-binary
served-{os}-{arch}-vX.Y.Z-headless-full.tar.gz
served-linux-musl-{arch}-vX.Y.Z-binary           # static musl executable only
served-linux-musl-{arch}-vX.Y.Z-headless-binary  # static musl headless executable only
served-vX.Y.Z-source.tar.gz                      # deterministic buildable source
served-vX.Y.Z-skill.tar.gz                       # standalone AI skill
```

`{os}` is `linux` or `macos`; `{arch}` is `amd64` or `arm64`.
