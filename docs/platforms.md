# Platforms: macOS and Linux

ldg runs on **macOS** and **Linux** with the same features; platform-specific bits are small and
behind unit-tested helpers (`src/platform.rs`, `src/harness.rs`), so the macOS path is unchanged.

- **Sandbox:** edit tasks run in an OS sandbox: Seatbelt (`sandbox-exec` + SBPL) on macOS, bubblewrap (`bwrap`) on Linux. On Linux install the `bubblewrap` package; without it the task fails with a message naming `bubblewrap`. Before any worker starts, ldg runs a one-time probe and fails closed: if the probe fails (no `sandbox-exec`/`bwrap`, or it cannot create namespaces) it stops with `the OS sandbox is not available …; no worker was started` and never runs unsandboxed.
- **Network:** on macOS the sandbox blocks all outbound except localhost (Ollama). On Linux the network is not isolated: workers reach Ollama on localhost but can also reach the wider network.
- **Keep-awake:** detached runners (handoff, batches) stay awake with `caffeinate` on macOS and
  `systemd-inhibit --what=idle:sleep` on Linux when it is on PATH, else the runner starts directly.
- **Notifications:** end-of-run notifications use `osascript` on macOS and `notify-send` on Linux when
  present, else nothing is shown.
- **`setup.sh`** (`--server-env`) sets Ollama's keep-alive / parallelism: via `launchctl` on macOS, and
  by **printing the systemd drop-in** (`/etc/systemd/system/ollama.service.d/ldg.conf`) to apply with
  `sudo systemctl daemon-reload && sudo systemctl restart ollama` on Linux.

## Building and testing on each platform

On the machine itself (macOS or Linux):

```sh
cargo build --release      # must finish without warnings
cargo test --release       # unit tests; hermetic: no network, no Ollama, no GPU
cargo install --path .     # installs `ldg` (the MCP server and the runners use the installed binary)
```

Tests never touch `~/.local/state/ldg`, `~/.config` or `~/.claude`.

**Linux from a Mac.** Cross-compiling does not work (the TLS dependency `aws-lc` needs a Linux C compiler).
Use Apple's [`container`](https://github.com/apple/container) to run Linux images in lightweight VMs on
Apple silicon:

```sh
brew install container
container system start --enable-kernel-install    # once; starts the service and installs its Linux kernel

# build and run the test suite on Linux (arm64); the target dir stays inside the container
container run --rm -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/tmp/target \
  docker.io/library/rust:latest sh -c 'cargo build --release && cargo test --release'
```

Any Linux host, VM, or Docker works the same: `docker run --rm -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/tmp/target rust:latest cargo test --release`. Because `verify` runs outside the worker sandbox, a handoff or batch can use this container command as its Linux check.

**The Linux sandbox needs a real Linux host or VM.** Inside containers bubblewrap cannot create the
namespaces it needs (`bwrap: Creating new namespace failed: Operation not permitted`), so `ldg sandbox` and
sandboxed edit tasks fail there, by design. Check it on a Linux machine with
user namespaces enabled:

```sh
sudo apt install bubblewrap            # or: sudo dnf install bubblewrap
ldg sandbox --cwd /tmp/w -- sh -c 'touch /tmp/w/ok && echo cwd writable; touch /etc/x || echo root read-only'
```

Running the tools (MCP server, `local_task`, batches, handoff) needs Ollama with the models from
[install.md](install.md) on the same machine: on Linux start it with `ollama serve` or `systemctl start ollama`, and apply
the settings that `scripts/setup.sh --server-env` prints.
