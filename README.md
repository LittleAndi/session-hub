# Session hub

Desktop app for running several Claude Code orchestrators in parallel, each with its own delivery and exploration sessions. Built in Rust and Slint.

**Status:** just started. Orchestrators can be started, followed and answered in the window, but it has only been run on Linux. A trial has shown that the approach works on Windows with a Claude subscription, and the first version for real work is planned as [milestones](https://github.com/lars-nystrom-mio/session-hub/milestones) and [issues](https://github.com/lars-nystrom-mio/session-hub/issues). Until then, [session-board](https://github.com/lars-nystrom-mio/session-board) is what to use.

## Build and run on Windows

You need Rust 1.96 or later and Claude Code, signed in.

```powershell
cd C:\Workspace\session-hub
git pull
cargo run --release --locked
```

The first build downloads a few hundred packages from crates.io. If the linker is missing, open Visual Studio Installer and add "Desktop development with C++".

The window starts the hub, a process of its own that runs on when the window is closed. `session-hub quit` ends it. Work that was under way goes on the next time.

To look at the window with made-up conversations, without Claude Code: `cargo run --release --locked -- --samples`.

## Where things are

| Folder | What |
| --- | --- |
| `crates/core` | Conversations, Claude Code's messages, and where files live. Shared by the hub and the window. |
| `crates/hub` | The hub: starts and owns the Claude Code sessions. Its tests run against a stand-in for Claude Code in `stand-in`. |
| `crates/app` | The program and its Slint window. |
| `docs` | [How it fits together](docs/architecture.md) and [what has been decided](docs/decisions.md). |

## Plan

- **Milestones** are versions. An issue without a milestone is an idea for later.
- **Issues** are one pull request each, with a "Done when" list. "Blocked by" links give the order, and `/gh-orchestrate-delivery` reads them.
- **Labels** say which part: `hub`, `window` or `skills`. `decision` means it waits for an answer, not for code.
