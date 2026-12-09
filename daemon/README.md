# flow-daemon

`flow-daemon` is the Flow engine: input routing and switching, discovery, pairing, encrypted links to other
computers, settings and permissions. This crate builds it two ways:

- a library, `flow_daemon::engine::Engine`, which the desktop app (`app/src-tauri`) and the test harness embed;
- a headless binary, `flow-daemon`, for running Flow without the desktop app (servers, scripted tests, attaching the
  UI from a browser).

The two hosts run the same code with the same configuration. Use one or the other on a computer, never both.

How the engine is put together is described in [`docs/architecture/overview.md`](../docs/architecture/overview.md);
the daemon-to-daemon protocol and security in [`docs/architecture/channels.md`](../docs/architecture/channels.md).

## Run it

```sh
cargo run -p flow-daemon            # or: just daemon
```

The daemon logs `flow-daemon listening on 127.0.0.1:47823` and runs until Ctrl-C. It also binds UDP `47824` for
discovery and TCP `47825` for peer connections.

If it cannot start (the control port is taken, the data directory is not writable, an environment variable is
invalid) it prints one line starting with `flow-daemon:` to stderr and exits with status 1.

### Control it

Clients talk to the daemon over a WebSocket on `127.0.0.1:47823`. Any local process can reach that port, so every
connection must present a token as its WebSocket subprotocol. The daemon creates the token on first run in
`~/.flow/ipc.token`.

To drive it from the UI in a browser:

```sh
npm --prefix app/ui run dev
# then open http://localhost:5173/?daemon=ws://127.0.0.1:47823&token=<contents of ~/.flow/ipc.token>
```

The commands, events and error codes are specified in [`docs/contracts/daemon-ipc.md`](../docs/contracts/daemon-ipc.md).
`daemon/tests/ipc_protocol.rs` tests that contract end to end over a real socket.

Pairing needs someone to accept it on the receiving computer. A headless daemon with no client connected rejects
every incoming pairing request, so attach a UI before pairing, or use the development mode below.

## Configuration

Every variable is optional. Both the daemon and the desktop app read them through `env_config::engine_config`.

| Variable | Default | Effect |
|---|---|---|
| `FLOW_DATA_DIR` | platform data dir (see below) | Directory holding `flow.db` (settings, paired devices, identity key, layout, history), `logs/` and `diagnostics/`. |
| `FLOW_CONFIG_DIR` | platform config dir | Base of the `keymaps/` folder for keymap overrides and `remap.toml`. |
| `FLOW_DEVICE_NAME` | hostname | The name other computers see. |
| `FLOW_IPC_PORT` | `47823` | Control WebSocket port. |
| `FLOW_IPC_TOKEN_PATH` | `~/.flow/ipc.token` | Control token file. |
| `FLOW_PEER_PORT` | `47825` | Peer listener port. If taken, the daemon falls back to an ephemeral port and logs it. |
| `FLOW_DISCOVERY_PORT` | `47824` | Discovery UDP port. |
| `FLOW_DISCOVERY_TARGETS` | LAN broadcast | Comma-separated `host:port` list to announce to instead of broadcasting. |
| `FLOW_SCREEN_SIZE` | detected | Linux only: `WIDTHxHEIGHT`, for setups where the screen size cannot be read from DRM (several displays). |
| `FLOW_DEV_WS` | off | Desktop app only: also serve the control WebSocket (`1`, `true`, `yes` or `on`). |
| `RUST_LOG` | unset | A `tracing` filter. When set it overrides everything else about log levels. |

Platform data and config directories:

| OS | Data | Config |
|---|---|---|
| Linux | `~/.local/share/flow-daemon` | `~/.config/flow-daemon` |
| macOS | `~/Library/Application Support/dev.Flow.flow-daemon` | same |
| Windows | `%APPDATA%\Flow\flow-daemon\data` | `%APPDATA%\Flow\flow-daemon\config` |

### Development and test switches

These exist for debugging and automated tests. Release builds of the desktop app ignore `FLOW_TEST_HOOKS`,
`FLOW_SECURITY` and `FLOW_DEV`.

| Variable | Effect |
|---|---|
| `FLOW_TRACE=1` | `TRACE`-level logging for Flow's own targets (`flow`, `flow_daemon`). |
| `FLOW_TEST_HOOKS=1` | Enables `debug_inject_input` and `debug_virtual_io` (see [`docs/testing/harness.md`](../docs/testing/harness.md#debug-commands-test-hooks-only)). |
| `FLOW_DEV=1` with `FLOW_SECURITY=insecure` | Turns off encryption and identity proof between daemons and auto-accepts pairing. `FLOW_SECURITY=insecure` without `FLOW_DEV=1` is ignored with a warning. Use only on a network you trust. |
| `FLOW_DAEMON_SEED_MOCK_PARITY=1` | Starts with the same fake devices as the UI's mock engine instead of the real database contents, for comparing the two. |

### Two daemons on one machine

To try discovery and pairing without a second computer, give the second instance its own data directory, control port
and token:

```sh
FLOW_DEVICE_NAME=Flow-B \
FLOW_DATA_DIR=/tmp/flow-b \
FLOW_IPC_PORT=47833 \
FLOW_IPC_TOKEN_PATH=/tmp/flow-b/ipc.token \
cargo run -p flow-daemon
```

Both instances share the discovery port (it is bound with `SO_REUSEADDR`) and hear each other. The second one finds
TCP `47825` taken and uses an ephemeral peer port. To isolate instances completely, set `FLOW_DISCOVERY_PORT` and
`FLOW_DISCOVERY_TARGETS` as well.

`examples/drive_two_daemons.rs` pairs two such instances in development mode, switches between them and injects input
through the test hooks; its header lists the exact commands.

## Logs

Both hosts write every log line to `<data dir>/logs/flow.log`, rolled to `flow.log.1` at 5 MB. The diagnostics export
records the path as `log_file`.

Without `RUST_LOG`, only Flow's own targets log, at `INFO` (or `DEBUG` when the **Debug logging** setting is on, or
`TRACE` with `FLOW_TRACE=1`), so dependency noise stays out. Product-level lines go to the `flow` target with a tag:

| Tag | Covers |
|---|---|
| `[NET]` | Listeners, discovery, unreachable peers |
| `[PAIR]` | Each pairing step on both sides, with the reason when it fails |
| `[LINK]` | Why a link ended |
| `[PEER]` | A paired computer connected or disconnected |
| `[SWITCH]` | The active screen changed |
| `[INPUT]` | Where input is being sent |
| `[KEYS]` | Keyboard capture withheld by the OS (macOS Secure Event Input) |
| `[PERMISSION]` | Which permission items are missing |
| `[SETUP]` | The one-step permission and firewall setup |
| `[ERROR]` | Failures with context |

`RUST_LOG=flow=debug` shows that trail without anything else. When `RUST_LOG` is set, the **Debug logging** setting
has no effect.

## Test

```sh
cargo test -p flow-daemon
cargo clippy -p flow-daemon --all-targets -- -D warnings
```

Integration tests in `tests/` run complete engines over loopback on the virtual platform:

| Test | Covers |
|---|---|
| `two_engines.rs` | Two engines discover, pair, link and switch. |
| `link_roles.rs` | Hello, role conflicts, `Enter`/`Leave`, heartbeat timeout releasing held input. |
| `real_network_expectations.rs` | One-way broadcast, no broadcast, restarts in either order, pairing by address, Retry. |
| `pairing_over_channel.rs` | Accept and reject over real sockets. |
| `noise_channel.rs` | Nothing readable crosses the wire inside a Noise session. |
| `ipc_protocol.rs` | The WebSocket control contract end to end. Token checks are unit tests in `src/ipc/server.rs`. |
| `service_parity.rs` | `DaemonService` against the same behavioural spec the UI's mock engine is tested with (`mockEngine.test.ts`). |
| `engine_lifecycle.rs` | Start, shutdown, several engines per process. |

The cross-OS scenario matrix lives in the harness (`just harness`); see [`docs/testing/harness.md`](../docs/testing/harness.md).

The `bluetooth` feature (Linux only, not used by the engine) has its own checks:

```sh
cargo test -p flow-daemon --features bluetooth
```

### Other operating systems

CI builds and tests the whole workspace on macOS and Windows runners. Locally, `flow-core` and `flow-platform`
cross-check from Linux:

```sh
rustup target add aarch64-apple-darwin x86_64-pc-windows-msvc
cargo clippy -p flow-core -p flow-platform --target aarch64-apple-darwin --all-targets -- -D warnings
cargo clippy -p flow-core -p flow-platform --target x86_64-pc-windows-msvc --all-targets -- -D warnings
```

`flow-daemon` itself does not cross-check this way because its dependencies compile C code (bundled SQLite and
`ring`), which needs a C toolchain for the target.

### Checking input on real Linux devices

The automated tests never touch real input devices. On a Linux machine with read access to `/dev/input` (the `input`
group) and write access to `/dev/uinput` (`modprobe uinput` and a udev rule, or root):

```sh
cargo run -p flow-daemon --example linux_input_echo
```

It prints every captured event and replays it on a virtual device named "Flow Virtual Input", which you can watch
with `evtest`. For macOS and Windows, and for two real machines, follow
[`docs/testing/physical-test-script.md`](../docs/testing/physical-test-script.md).

## Run at login

The desktop app starts itself at login through its own setting, so most people never need this. For a headless
install, `packaging/` has starting points:

- `packaging/systemd/flow-daemon.service`: a systemd user unit (`Restart=on-failure`).
- `packaging/launchd/com.flow.daemon.plist`: a per-user LaunchAgent.
- `packaging/windows/README.md`: why a Windows service does not work for input capture, and the alternatives.

Edit the binary path in each before installing. Nothing in the build installs them.
