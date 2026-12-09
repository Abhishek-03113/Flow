# Architecture overview

This page is for a developer who needs to find where a behaviour lives. It describes the code as it is; the reasoning
behind the control model is in [ADR 0001](../adr/0001-controller-controlled-input-model.md), and the exact UI-facing
interface is in [`../contracts/`](../contracts/README.md).

## Processes and crates

One engine runs on every computer. It is a library (`flow_daemon::engine::Engine`) with three hosts:

```mermaid
flowchart TB
    subgraph app["Desktop app (app/src-tauri, flow-app)"]
        ui["React UI (app/ui)"]
        bridge["bridge.rs: flow_command / flow://event"]
        shell["tray, windows, notifications, launch at login"]
    end
    daemon["flow-daemon binary (daemon/src/main.rs)"]
    harness["flow-harness (harness/)"]
    ws["loopback WebSocket + token (ipc/server.rs)"]

    subgraph engine["Engine (daemon/src)"]
        dispatch["ipc::dispatch::run_command"]
        events["ipc::events::StateStream"]
        service["service::DaemonService"]
        router["router::InputRouter"]
        links["link.rs, channel/*, discovery/*"]
        storage["storage/* (SQLite)"]
    end

    backend["PlatformBackend"]
    native["NativeBackend → flow-platform (macOS, Windows, Linux)"]
    virtualb["VirtualBackend (virtual_backend.rs)"]

    ui --> bridge --> dispatch
    events --> bridge
    daemon --> ws --> dispatch
    events --> ws
    harness --> engine
    dispatch --> service
    service --> router
    service --> links
    service --> storage
    router --> backend
    links --> backend
    backend --> native
    backend --> virtualb
```

| Crate | Path | Contents |
|---|---|---|
| `flow-core` | `core/` | Types shared by every crate: devices, settings, pairing, permissions, link states, the daemon-to-daemon message set (`channel`), input events and key names (`protocol`), keymaps and remap rules. No OS or I/O code. |
| `flow-platform` | `platform/` | Per-OS input capture, injection, cursor position, keymap loading and the permission probe and one-step setup (`permissions.rs`). |
| `flow-daemon` | `daemon/` | The engine library and the headless `flow-daemon` binary. |
| `flow-app` | `app/src-tauri/` | The Tauri desktop app. It embeds the engine and adds the tray, windows, notifications and launch at login. |
| `flow-harness` | `harness/` | Runs many engines on virtual operating systems for scenario tests and for the live UI tests. |

Both the binary and the app build their `EngineConfig` with `env_config::engine_config`, so data directory, keymap
directory, ports and discovery settings are the same in both. The app serves no WebSocket unless `FLOW_DEV_WS=1`, and
release builds of the app ignore the test-hook and insecure-mode switches.

## Inside the engine

`Engine::start` (`daemon/src/engine.rs`) opens storage, builds the `DaemonService`, and starts these tasks:

| Task | What it does |
|---|---|
| History logger | Appends device and pairing transitions to the connection history table. |
| Permission watcher | Re-probes OS permissions and publishes `PermissionStatus`. |
| Capture manager (`manage_capture`) | Runs the one OS capture while this computer is a controller, with the `InputRouter` as its sink. |
| Local pointer driver (`drive_local_pointer`) | Feeds the local cursor position to the router for edge switching, and warps the local pointer when control comes home. |
| Peer listener | Accepts daemon-to-daemon connections on TCP `47825` (`FLOW_PEER_PORT`; an ephemeral port if taken). |
| Reconnect supervisor | Redials paired computers at their last known address with backoff, so they reconnect without broadcast. |
| Discovery | One UDP socket on `47824` that announces this computer every 5 s and listens for others. |
| Control server | The loopback WebSocket on `127.0.0.1:47823`, only when the host asks for one. |

### State and commands

`service::DaemonService` (`daemon/src/service/`) holds all engine state in `tokio::sync::watch` channels: devices,
link state, pairing session, settings, permissions, the incoming pairing request, control state, remap rules, screen
layout and diagnostics. Every command, from either transport, goes through `ipc::dispatch::run_command`, and every
state change reaches clients through `ipc::events::StateStream`. The list of commands and events is in
[`daemon-ipc.md`](../contracts/daemon-ipc.md).

Three concepts are kept separate on purpose:

- `Device.state == active` marks the screen that currently receives input. Exactly one device is active.
- `DaemonLinkState` is this computer's overall connection health, shown in the tray and banners.
- A device in the device table is paired and therefore trusted.

### Routing input (controller side)

`router::InputRouter` is the only sink of the only capture. For each physical event it decides, synchronously and
under one lock, where the event goes and whether local apps see it (`Disposition::Pass` or `Swallow`), and the OS
adapter enforces that decision inside its hook. The router:

- matches the switch shortcut and the return-home shortcut (`hotkey::SwitchKeyMatcher`, with a 500 ms debounce),
  swallows the whole chord, and cycles `local → peer 1 → … → local`;
- turns suppression on before sending `Enter` and off only after `Leave`;
- sends every key or button release to wherever its press went;
- applies `share_keyboard`, `share_mouse`, `pointer_sensitivity` (×0.6, ×1, ×1.6) and the remap rules for the target's
  OS;
- tracks a virtual cursor on the remote screen and switches when it crosses an edge that has a neighbour in the
  `ScreenLayout`. Local edges need the OS cursor position, which Linux does not provide.
- returns home when the active peer's link drops or the controlled side sends `ReleaseRequest`.

### Links (daemon to daemon)

`link.rs` runs one authenticated connection per peer. Both sides send `Hello` with protocol version, role, OS, screen
size and name; same-role pairs are refused with `Goodbye{role_conflict}`, other versions with `protocol_mismatch`.
The controller then sends what the router queued (`Enter`, `Leave`, `Input`, each with a per-connection `seq`) and
its screen `Arrangement`. The controlled side injects only between `Enter` and `Leave`, drops any `seq` it has
already seen, and releases every held key and button on `Leave`, on disconnect and after 7 s without a heartbeat
(heartbeats go every 2 s).

When two computers dial each other at once, `DaemonService::connection_precedence` keeps the connection opened by the
side with the smaller identity key.

Transport, encryption, trust and discovery are described in [`channels.md`](channels.md).

### Controlled side

A controlled computer runs no capture. It creates its injector when the link to its controller comes up; if that
fails, the link ends with `link_error: "injector_unavailable"`. It shows the controller's arrangement read-only. Its user can ask for the machine back with **Release control**
(`release_control`).

## Platform seam

`platform_backend::PlatformBackend` is the only way the engine touches the OS: capture, injection, cursor position,
screen size, permissions and permission setup. `NativeBackend` calls `flow-platform`; `VirtualBackend` stands in for
any OS and records what local apps received and what was injected. The harness and `daemon/tests/two_engines.rs` use
the virtual one.

How each OS hides swallowed input:

| OS | Capture | How a swallowed event is hidden | Self-injection guard |
|---|---|---|---|
| Windows | `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks | The hook returns `LRESULT(1)` | Skips `LLKHF_INJECTED` / `LLMHF_INJECTED` events and Flow's `dwExtraInfo` marker |
| macOS | Active `CGEventTap` | The tap callback returns a null event; the cursor is detached while suppressing | Skips events carrying Flow's event-source marker; re-arms the tap if macOS disables it |
| Linux | evdev | Exclusive `EVIOCGRAB` while suppressing; passes local events through a uinput device | Ignores Flow's own uinput devices |

Linux grabs the devices only after the event that started suppression, so that one event (usually the switch key)
still reaches local apps.

## Persistence

`storage/` keeps one SQLite database (`flow.db` in the data directory, with bundled SQLite and versioned migrations).
It holds settings, paired devices (which are also the trust store), this computer's Ed25519 identity, the screen
layout and the connection history. A device's runtime `state` is not stored. A fresh database contains only this
computer.

Keymap overrides and remap rules are files in the config directory, not in the database; see
[`config/keymaps/README.md`](../../config/keymaps/README.md).

## The desktop app

`app/src-tauri/src/`:

| File | Role |
|---|---|
| `lib.rs` | Starts the engine in-process, installs plugins (single instance, autostart), and the window and tray. |
| `bridge.rs` | `flow_command` → `run_command`; the state stream → `flow://event` and the other observers. Answers `open_main_window` and `restart_app` itself. |
| `shell.rs` | Window lifecycle: closing hides the window while the tray icon is shown; Quit stops the engine. |
| `tray.rs`, `tray_model.rs` | The tray menu and popover. |
| `integrations.rs` | Launch at login, tray visibility and pairing-request notifications, driven by engine state. |

The UI never talks to a transport directly. `FlowClient` (`app/ui/src/client/`) picks Tauri, WebSocket or an
in-memory mock; see [`app/ui/README.md`](../../app/ui/README.md).
