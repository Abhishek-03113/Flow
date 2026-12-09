# Feature sprint

The open features and improvements after the Flow 2.0 redesign. They come from the review
(`docs/redesign/review.md`, ids `H-…`) and the UI/engine gap analysis
(`docs/redesign/gap-analysis.md`, ids `G-…`). Bugs are being fixed separately and are not listed here.

## Features

### 1. Detect Wayland (G-23)
On a Wayland session, capturing input can silently fail. The engine should detect Wayland
(`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`) and report it as a permission item, so the UI can show a
clear reason and what to do (for example, use an X11 session). Today Wayland is only mentioned in the
guidance text.
- Area: `platform/src/permissions.rs`, `PermissionStatus.items`, onboarding permission step.

### 2. Version display and update check (G-57)
General → About shows only the app name.
- Show the app version from Tauri (`app.package_info().version`).
- Add "Check for updates" using `tauri-plugin-updater`. The release workflow already signs every
  installer with the Tauri updater key (`app/src-tauri/signing-key.pub`); the plugin and an update
  manifest are still missing.
- Area: `app/src-tauri`, `app/ui/src/features/general`.

### 3. Rename a computer (G-58, G-28)
This computer's name comes from the hostname or `FLOW_DEVICE_NAME`. Since contract 0.3.0 peers already
pick up a changed name from the link `Hello`, so only the local side is missing.
- Add a `set_device_name {name}` command that persists the name.
- Add a rename field for "This computer" on the Computers page.
- Contract change: next minor version.
- Area: `daemon/src/service`, protocol `Hello`, `docs/contracts/`, `app/ui/src/features/devices`.

### 4. Translations (G-56)
All copy is English, but it is already centralised in `app/ui/src/copy.ts` and relative times use
`Intl`. Add an i18n layer (message catalogue keyed by id, locale from the OS) and extract the copy into
`locales/en.json` as the first catalogue.

### 5. Signed and notarised installers
`release.yml` passes the Apple signing and notarisation secrets to `tauri-action` when they are set, but
none are configured, so macOS builds are ad-hoc signed. Windows Authenticode signing is not set up.
- Configure the Apple secrets (Developer ID certificate, Apple ID, team) and a Windows signing command
  for the msi and nsis installers.
- Needs the owner's certificates and an Apple Developer account.

## Improvements

### 6. Automatic contract-drift check (H-05)
Nothing checks that the engine, the TypeScript client, the mock engine, the UI copy and
`docs/contracts/` agree on commands, events, error codes and link errors. A blocker (H-01) came from
exactly this drift.
- Add a Rust test that writes the canonical lists to a JSON fixture.
- Add a vitest that compares that fixture with the TS union types, `MockTransport` and `copy.ts`.
- Add a docs check that each name appears in `docs/contracts/daemon-ipc.md`.

### 7. Windows hook watchdog (H-18)
Windows silently removes a low-level hook whose callback exceeds `LowLevelHooksTimeout`, and nothing
reinstalls it. The macOS event tap already re-arms itself. Add a heartbeat that detects a dead hook
(no callbacks while input is clearly happening, or `SetWindowsHookEx` health) and reinstalls it.
Validate on Windows hardware.
- Area: `platform/src/windows/capture.rs`.

### 8. Accessibility checks (H-20)
Add `@axe-core/playwright` checks over the main routes (onboarding, Home, Computers, Keyboard &
Shortcuts, General, Diagnostics, tray) in light and dark, and fix the violations they find in
`design-system/`, not as one-off CSS.

### 9. Per-computer connection state (G-18)
`link_state` is still one global value, although every device already carries its own `state` and
`link_error`. Narrow the global value to engine health (running / not responding) and derive all
per-computer UI from the device fields.
- Contract change.

### 10. Remove stale wording in code comments (H-13)
The docs were updated; these code comments still refer to the old pipeline, the hotkey runner,
"Flutter↔daemon" or "slave":
- `daemon/src/ipc/server.rs`
- `daemon/examples/drive_two_daemons.rs`
- `platform/src/windows/{mod,inject_translate}.rs`

These comments point at `daemon/README.md` sections that no longer exist ("Auto-reconnect", "E1: Linux
capture via evdev", "E2: Linux injection via uinput"):
- `daemon/src/logging.rs`
- `daemon/src/ipc/server.rs`
- `daemon/examples/linux_input_echo.rs`

Done since this list was written: the architecture overview (H-12, now
`docs/architecture/overview.md`), documenting `open_main_window` (H-17) and the duplicate prettier run
in `just lint` (H-19).

### 11. Hardware validation
Run `docs/testing/physical-test-script.md` on real Windows, macOS and Linux machines. It covers what
has never run on real hardware:
- the Windows LL hooks and the macOS event tap
- the permission prompts
- the tray on each OS
- the installers
- pairing between two physical computers
- the original Windows → Mac bug scenario
