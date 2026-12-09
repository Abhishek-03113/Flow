# Flow UI (React + TypeScript + Vite)

Frontend for the Tauri 2 app in `../src-tauri`.

```sh
npm ci
npm run dev        # http://localhost:5173 on mock data
```

Add `?daemon=ws://127.0.0.1:47823&token=<token>` to drive a running `flow-daemon` instead (token in
`~/.flow/ipc.token`), or run the whole app with `just dev` from the repository root.

## Transports

One `FlowClient` (`src/client/flowClient.ts`) talks to an engine through a pluggable `Transport`; screens never use a
transport directly. The commands and events are specified in [`docs/contracts/`](../../docs/contracts/README.md).

| Transport            | Selected when                          | Notes                                                                                                     |
| -------------------- | -------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| `TauriTransport`     | running inside Tauri                   | `invoke('flow_command', {command, payload})`, listens to `flow://event`, sends `resync` after subscribing |
| `WebSocketTransport` | `?daemon=ws://127.0.0.1:47823&token=…` | daemon IPC contract; token is the `Sec-WebSocket-Protocol` subprotocol                                    |
| `MockTransport`      | otherwise                              | in-memory engine; `?scenario=<name>&os=macos\|windows\|linux&fast=1`, `window.__flowMock` test hooks      |

Mock scenarios (`src/client/mockScenarios.ts`): `fresh-install two-devices three-devices controlling-remote controlled role-conflict permission-missing connecting reconnecting disconnected error pairing-request no-devices`.

Routes (hash): `#/home #/devices #/shortcuts #/general #/diagnostics #/tray` plus dev-only `#/design` (component gallery) and `#/debug` (engine inspector).

Scripts: `npm run lint | typecheck | test | e2e | e2e:live | build | dev`. Playwright uses the preinstalled Chromium in `$PLAYWRIGHT_BROWSERS_PATH`; both Playwright suites save their screenshots under `test-results*/screenshots/` (git-ignored); set `FLOW_UPDATE_PROGRESS_SHOTS=1` to refresh the committed ones in `docs/progress/track-{c,e,g}/` instead.

## Live E2E (`npm run e2e:live`)

`e2e/` drives the UI against `MockTransport`; `e2e-live/` (config `playwright.live.config.ts`) drives the same UI against **real engines**: each test starts its own `flow-harness up` world (virtual devices with real control servers, ephemeral ports), opens one browser context per device on `?daemon=<ws_url>&token=<token>`, and checks both what the pages show and what the engines did (`debug_virtual_io`).

| File                       | What it holds                                                                                                                                                                                                                                                                                                                                                       |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `e2e-live/harness.ts`      | `Harness` (spawn `flow-harness up --stop-on-eof` in its own process group, wait for the manifest, `disconnect`/`reconnect` a device over stdin, SIGINT then SIGKILL the group on stop) and `DaemonClient` (typed control-API client: `call`, `inject`/`tap`/`chord`/`move`, `virtualIo`/`clearIo`, latest event payloads).                                          |
| `e2e-live/fixtures.ts`     | The `world` option (`test.use({ world: { devices, paired, security } })`) and the `live` fixture: `live.daemon(name)`, `live.open(name, { onboarding, hash, theme })`, `live.disconnect/reconnect(name)`; `composite()` writes side-by-side screenshots to `test-results-live/screenshots/track-g/` (`docs/progress/track-g/` with `FLOW_UPDATE_PROGRESS_SHOTS=1`). |
| `e2e-live/global-setup.ts` | `cargo build -p flow-harness --release` (a no-op when up to date); `FLOW_HARNESS_BIN=<path>` uses a prebuilt binary instead.                                                                                                                                                                                                                                        |
| `e2e-live/*.spec.ts`       | The journeys: pairing (onboarding, codes, cancel), switching (UI, hotkey, release), link loss, role conflict, settings, arrangement, remaps and key map, three computers, diagnostics.                                                                                                                                                                              |

Run with `CARGO_TARGET_DIR` pointing at your usual target directory if you set one. Waits are `expect.poll`/locator waits only; the suite serves the built UI on port 4174 (the mock suite uses 4173).
