# Running the headless daemon at login on Windows

The desktop app does not need this: it registers itself to start at login through its **Launch at login** setting.
This page is for running the headless `flow-daemon.exe` without the app. Nothing in this repository installs it.

## Why not a Windows service

A Windows service runs in Session 0, which has no interactive desktop. The APIs Flow uses to capture and inject input
(`SetWindowsHookEx` low-level hooks and `SendInput`) only work in the signed-in user's session, so a daemon running as a
service could neither capture nor inject anything. Wrapping the binary with a service manager such as NSSM or WinSW
has the same problem.

## What works instead

- **Start at sign-in, in the user's session.** Add a value under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` that runs `flow-daemon.exe`, or put a shortcut in the Startup
  folder (`shell:startup`). Windows does not restart the process if it crashes.
- **A supervisor in Session 0 that starts the daemon in the user's session.** A small service finds the active
  console session (`WTSGetActiveConsoleSessionId`) and starts `flow-daemon.exe` there with `CreateProcessAsUser`,
  restarting it when it exits. This keeps crash recovery but is more code to write and maintain.

Neither is implemented. Pick one when there is a need for an unattended Windows install.
