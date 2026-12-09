# Bundling and release

Flow ships as one desktop app per OS. The engine is a library linked into the Tauri app, so there is nothing else to install and no background service to register. The headless `flow-daemon` binary is built separately for servers and tests and is not part of the installers.

## Bundles

`app/src-tauri/tauri.conf.json` (product `Flow`, identifier `dev.flow.app`):

| OS | Targets | Notes |
|---|---|---|
| macOS | `.app`, `.dmg` (universal) | `Info.plist` carries the Accessibility / Input Monitoring / local-network usage descriptions. Needs signing and notarization for distribution (secrets below). |
| Windows | `.msi`, NSIS `.exe` | Per-user NSIS install. No elevation needed; apps running as administrator can only be driven by an elevated Flow. |
| Linux | `.deb`, `.AppImage` | Depends on `libwebkit2gtk-4.1`, GTK 3 and `libayatana-appindicator3`. Input-device access and firewall rules are set up from the app's first-run setup behind one administrator prompt. |

Build locally on the target OS (no cross-compiling): `npm --prefix app/ui ci && cd app && npm --prefix ui exec -- tauri build` (or `just build`; the Tauri CLI must run from `app/`).

## Versioning

One number for the whole product: `Cargo.toml` `workspace.package.version`, `app/src-tauri/tauri.conf.json` `version` and `app/ui/package.json` `version` are bumped together in one commit, then tagged `vX.Y.Z`.

## CI release

`.github/workflows/release.yml` runs on `v*` tags: a matrix (macOS universal, Windows, Linux) installs the Tauri Linux dependencies where needed, builds the UI and calls `tauri-apps/tauri-action` with `projectPath: app`, which reads the config above and attaches the installers to a **draft** GitHub release. Signing is optional and driven by repository secrets: `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` (macOS, not set yet), `bundle.windows.signCommand` in `tauri.conf.json` (Windows, not configured), and `TAURI_SIGNING_PRIVATE_KEY[_PASSWORD]` (set). With `bundle.createUpdaterArtifacts` on, every installer ships with a minisign `.sig` made by that key; the public key is `app/src-tauri/signing-key.pub` and the private key lives outside the repo (`~/.tauri/flow.key` on the maintainer's machine). Without an Apple Developer ID, macOS builds are ad-hoc signed (`signingIdentity: "-"`), so Gatekeeper still warns on first open.

## Not verified yet

Installers were not built in this repository's Linux development environment, so the macOS/Windows bundles, notarization, autostart on those OSes and the tray on each OS are untested on real machines.
