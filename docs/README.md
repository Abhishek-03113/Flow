# Flow documentation

Documents in the first two tables describe the code as it is and are updated with it. The rest record plans,
decisions and history; read them for context, and trust the code and the current documents where they disagree.

## Reference

| Document | Read it for |
|---|---|
| [`architecture/overview.md`](architecture/overview.md) | How the engine, desktop app, daemon and harness fit together, and where each behaviour lives. |
| [`architecture/channels.md`](architecture/channels.md) | Discovery, encryption, trust, pairing and the messages between two computers. |
| [`contracts/`](contracts/README.md) | The exact interface between the UI and the engine: commands, events, data shapes, error codes, version history. |
| [`../daemon/README.md`](../daemon/README.md) | Running and configuring the engine, environment variables, logs. |
| [`../app/ui/README.md`](../app/ui/README.md) | The UI's transports, mock scenarios and Playwright suites. |
| [`../config/keymaps/README.md`](../config/keymaps/README.md) | Keymap files, overrides and remap rules. |
| [`../design-system/README.md`](../design-system/README.md), [`GUIDELINES.md`](../design-system/GUIDELINES.md) | The UI component library and the rules for using it. |
| [`release/bundling-and-release.md`](release/bundling-and-release.md) | Installers, versioning and the release workflow. |

## Testing

| Document | Read it for |
|---|---|
| [`testing/harness.md`](testing/harness.md) | The scenario harness: running it, the scenario language, `up` mode for live UI tests. |
| [`testing/physical-test-script.md`](testing/physical-test-script.md) | The manual test on two real computers. |
| [`testing/user-journeys.md`](testing/user-journeys.md) | Each user journey and what verifies it today. |

## Backlog

| Document | Contents |
|---|---|
| [`backlog/feature-sprint.md`](backlog/feature-sprint.md) | Open features and improvements. |
| [`backlog/testing-ci-followups.md`](backlog/testing-ci-followups.md) | Test-suite and CI problems that are tooling, not product bugs. |

## Decisions, plans and history

| Document | Status |
|---|---|
| [`adr/`](adr/) | Architecture decisions. An ADR is not edited after it is accepted; a later ADR supersedes it. |
| [`redesign/PLAN.md`](redesign/PLAN.md) | The Flow 2.0 redesign plan. Done; kept for its reasoning. |
| [`redesign/gap-analysis.md`](redesign/gap-analysis.md), [`redesign/review.md`](redesign/review.md) | Findings from the 2.0 redesign, each with a status column. Open items are collected in the backlog. |
| [`redesign/flows-v3.md`](redesign/flows-v3.md) | The Flow 3 onboarding and connection-flow design (contract 0.3.0). |
| [`product/vision.md`](product/vision.md) | The original product vision. Historical where it disagrees with the current design. |
| [`archive/`](archive/README.md) | Plans and task lists from the first, Flutter-based design. |
| [`progress/`](progress/) | Milestone screenshots. |
