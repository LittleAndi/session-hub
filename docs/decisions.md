# Decisions

Newest first. Add a line when something is settled that a later reader would otherwise question.

| Date | Decision | Why |
| --- | --- | --- |
| 2026-12-30 | The app has its own repository. | Another language than session-board and almost no shared code. session-board stays usable until the switch. |
| 2026-12-30 | A Rust hub with a Slint window. | Small footprint is a requirement. At rest on Linux, Slint used 19 MB, against 144 MB for GPUI, 335 MB for Tauri and 361 MB for Dioxus. It held up in the trial on Windows. |
| 2026-12-30 | Not Electron. | Ruled out from the start. |
| 2026-12-30 | The app runs the sessions itself through `claude -p`. | The person works in the app, not in terminals. It counts against the Claude subscription, which is a requirement. |

## Known risk

Anthropic has paused, not dropped, a plan to bill `claude -p` use separately from the subscription. If it comes back, sessions can be reopened as ordinary terminal sessions with `claude --resume`. Keep that way open.
