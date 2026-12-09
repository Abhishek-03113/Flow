# Flow

Flow shares one computer's keyboard and mouse with your other computers over the local network. It runs on macOS,
Windows and Linux, and needs no extra hardware.

## How it works

Every computer runs Flow and has one of two roles, set once per computer:

- The **controller** has the keyboard and mouse you want to share. It captures input and decides which screen it goes
  to.
- A **controlled** computer is driven by a controller. Its own keyboard and mouse keep working locally and are never
  forwarded.

On the controller you move between screens with a switch shortcut (**Scroll Lock** by default), an optional "return
home" shortcut, by pushing the pointer through a screen edge, or from the app. While another screen is active, the
controller hides its own input from its local apps; the switch shortcut still works, so the keyboard you are holding
can always bring control back.

```
   Controller (keyboard + mouse)                     Controlled
   ┌──────────────────────────┐   encrypted LAN   ┌─────────────┐
   │ captures input, decides  │──── input ───────►│ injects it  │
   │ which screen it goes to  │◄─── heartbeat ────│             │
   └──────────────────────────┘                   └─────────────┘
```

Computers pair once with an explicit Accept on the receiving side. After that they prove their identity with Ed25519
keys and talk over a Noise-encrypted connection. The reasoning behind the roles is in
[ADR 0001](docs/adr/0001-controller-controlled-input-model.md).

## Status

Flow is pre-1.0 (version 0.1.0). The engine, the desktop app and the headless daemon are implemented, and the
switching logic is tested on every OS pair against virtual operating systems (see
[`docs/testing/harness.md`](docs/testing/harness.md)). The OS input adapters are unit-tested on macOS, Windows and
Linux CI runners; behaviour on physical machines is checked by hand with
[`docs/testing/physical-test-script.md`](docs/testing/physical-test-script.md), and
[`docs/testing/user-journeys.md`](docs/testing/user-journeys.md) records what has been verified where.

Known limits:

- On Linux the very first key of a switch still reaches local apps, because evdev delivers it to every reader before
  Flow can grab the device.
- Linux reports no pointer position to Flow, so a Linux controller switches by shortcut or from the app, not by screen
  edges.
- Bluetooth transport exists as a Linux-only building block behind a Cargo feature and is not used; connections are
  TCP only.

## Run it from source

You need Rust (installed with [rustup](https://rustup.rs); `rust-toolchain.toml` pins the version), Node 22, and on
Linux the system packages listed in [CONTRIBUTING.md](CONTRIBUTING.md#setup).

```sh
npm --prefix app/ui ci
npm --prefix app/ui run build
cargo run -p flow-app
```

That starts the desktop app with the engine inside it. Other ways to run Flow:

| Command | What it starts |
|---|---|
| `cargo run -p flow-daemon` | The headless engine, controlled over a loopback WebSocket. See [`daemon/README.md`](daemon/README.md). |
| `just dev` | The desktop app with UI hot reload (`tauri dev`). |
| `npm --prefix app/ui run dev` | The UI alone in a browser at `http://localhost:5173`, on mock data. See [`app/ui/README.md`](app/ui/README.md). |

Run only one copy of Flow per computer: the desktop app already contains the engine.

Release builds (`.dmg`, `.msi`, NSIS `.exe`, `.deb`, `.AppImage`) are produced by the release workflow; see
[`docs/release/bundling-and-release.md`](docs/release/bundling-and-release.md).

### Network and permissions

Flow uses UDP port `47824` to discover other computers and TCP port `47825` for connections, both on the local network.
Computers that cannot hear each other's broadcasts can still pair by typing an address.

The first-run setup asks for what each OS needs:

- **macOS:** Accessibility (to inject input) and Input Monitoring (to capture it, controller only).
- **Linux:** read access to `/dev/input`, write access to `/dev/uinput`, and the two ports in ufw or firewalld when
  either is active. One administrator prompt sets all of it up.
- **Windows:** firewall rules for the two ports, behind one UAC prompt.

### Logs

Logs go to `<data dir>/logs/flow.log`:

| OS | Data directory |
|---|---|
| Linux | `~/.local/share/flow-daemon` |
| macOS | `~/Library/Application Support/dev.Flow.flow-daemon` |
| Windows | `%APPDATA%\Flow\flow-daemon\data` |

`FLOW_DATA_DIR` overrides the data directory. The app's **Export Diagnostics** writes a JSON bundle with settings,
devices (without keys), connection state and the recent log.

## Repository layout

```
app/src-tauri/   flow-app: the Tauri 2 desktop app (engine host, tray, windows, OS integrations, bundling)
app/ui/          React + TypeScript UI, its engine client and transports, Vitest and Playwright suites
design-system/   @flow/design-system: tokens, CSS and React components used by the UI
core/            flow-core: shared types (devices, settings, wire protocol, keymaps) with no OS or I/O code
daemon/          flow-daemon: the engine library and the headless binary
platform/        flow-platform: per-OS input capture, injection and permission setup
harness/         flow-harness: runs many engines on virtual operating systems for scenario tests
config/keymaps/  default per-OS key tables and remap rules, embedded at compile time
landing/         static product page
packaging/       service files for running the headless daemon at login
docs/            contracts, architecture, testing, release notes, decisions, plans
```

[`docs/README.md`](docs/README.md) lists every document and says which ones describe the current code and which are
historical.

## Contributing

Setup per OS, the task runner, commit conventions and the PR checklist are in [CONTRIBUTING.md](CONTRIBUTING.md).
Report security problems privately as described in [SECURITY.md](SECURITY.md).
