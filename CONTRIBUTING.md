# Contributing to Flow

This guide covers setting up a checkout, the task runner, how to test, and what a pull request needs. For what the
pieces are and how they fit, start with [`docs/architecture/overview.md`](docs/architecture/overview.md).

## Setup

1. Install Rust with [rustup](https://rustup.rs). `rust-toolchain.toml` pins the version and components (rustfmt,
   clippy), and rustup installs them on first use.
2. Install Node 22. The UI (`app/ui`) and the Tauri build need it.
3. Optionally install [`just`](https://github.com/casey/just) (`cargo install just`, `brew install just` or
   `winget install Casey.Just`). Every `just` recipe calls `./scripts/dev.sh <verb>`, so the script works the same
   without it.
4. Install the system dependencies:
   - **Debian/Ubuntu:**
     `sudo apt-get install -y build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev`
   - **Fedora:**
     `sudo dnf install webkit2gtk4.1-devel gtk3-devel libappindicator-gtk3-devel librsvg2-devel libxdo-devel`
   - **macOS:** `xcode-select --install`.
   - **Windows:** Visual Studio Build Tools with the C++ workload, and the WebView2 runtime.
5. Run `just setup`. It prints the hint above for your OS and runs `npm ci` in `app/ui`.
6. For the Playwright suites, install the browser once: `cd app/ui && npx playwright install chromium`.

To capture and inject real input at runtime, Linux needs read access to `/dev/input` and write access to
`/dev/uinput`, and macOS needs Accessibility and Input Monitoring granted to the app. The app's first-run setup
handles both.

## Task runner

| Verb | What it runs |
|---|---|
| `just setup` | System-dependency hint, `npm ci` in `app/ui` |
| `just fmt` | `cargo fmt --all`, and prettier on the UI and design system |
| `just lint` | `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`, eslint, prettier, `tsc` |
| `just test` | `cargo test --workspace` and Vitest |
| `just e2e` | Playwright against the UI on mock data |
| `just harness` | The scenario matrix, with reports in `target/harness-report/` |
| `just dev` | `tauri dev` (run from `app/`) |
| `just build` | `tauri build`, producing installers for the current OS |
| `just daemon` | The headless `flow-daemon` |
| `just ci` | `lint`, `test`, `harness`, then `e2e` (`SKIP_E2E=1 just ci` skips Playwright) |

`just ci` covers the Linux part of CI. CI also runs clippy and the tests on macOS and Windows runners and the live
Playwright suite (`npm run e2e:live` in `app/ui`); see [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

## Testing

- **Rust unit and integration tests:** `cargo test --workspace`. `daemon/tests/` runs whole engines over loopback,
  including two engines pairing and switching (`two_engines.rs`) and the WebSocket contract (`ipc_protocol.rs`).
- **Scenario harness:** `just harness` runs every scenario in `harness/scenarios/` on every OS pair, with real
  engines on virtual operating systems. Narrow a run with `just harness --scenario 'held-*' --pairs win-mac`. Each
  scenario is also a `cargo test -p flow-harness` test. Reference: [`docs/testing/harness.md`](docs/testing/harness.md).
- **UI unit tests:** `npm test` in `app/ui` (Vitest).
- **UI end-to-end:** `just e2e` drives the UI on mock data. `npm run e2e:live` in `app/ui` drives it against real
  engines started by `flow-harness up`. See [`app/ui/README.md`](app/ui/README.md).
- **Physical machines:** nothing above exercises the real OS hooks. Use
  [`docs/testing/physical-test-script.md`](docs/testing/physical-test-script.md) for changes to `platform/`.

## Branches and commits

Branch names are `<type>/<scope>-<desc>`, for example `feat/engine-controller-model` or
`fix/platform-macos-modifiers`. Types: `feat`, `fix`, `refactor`, `test`, `chore`, `docs`, `ci`.

Commits follow [Conventional Commits](https://www.conventionalcommits.org): `<type>(<scope>): <summary>`. Common
scopes: `core`, `engine`, `platform`, `keymap`, `app`, `ui`, `harness`, `pairing`, `setup`, `release`, `ci`, `docs`.

```
feat(engine): add release_control command for the controlled side
fix(platform): stop re-injecting remote key events on Windows
test(harness): add macos<->linux pair to the scenario matrix
docs: document the keymap override format
```

Mark incompatible changes to the UI contract or the settings format with `!` or a `BREAKING CHANGE:` footer, and
update `docs/contracts/` (including its `CHANGELOG.md` and version) in the same commit.

## Pull requests

- [ ] `just ci` passes locally, or at least `just lint` and `just test`.
- [ ] Behaviour changes are covered by a unit test or a harness scenario.
- [ ] Docs and `docs/contracts/` are updated in the same PR.
- [ ] UI changes include light and dark screenshots.
- [ ] No new `unwrap()`, `dbg!` or `todo!` in non-test code.
- [ ] The PR has one concern and a conventional title.

The workspace lint policy lives in `[workspace.lints]` in the root `Cargo.toml`. A new crate opts in with:

```toml
[lints]
workspace = true
```

## Progress screenshots

Milestones that change the UI or behaviour commit a screenshot under `docs/progress/<track>/NN-<milestone>.png`:
Playwright captures in light and dark for UI work, a rendering of test or harness output for engine work. Keep each
PNG viewport-sized and free of real device names or keys.

The Playwright suites write screenshots to the git-ignored `app/ui/test-results*/screenshots/`. Run them with
`FLOW_UPDATE_PROGRESS_SHOTS=1` to refresh the committed copies in `docs/progress/` instead.

## Security

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).
