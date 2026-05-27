[![rust](https://github.com/smelc/phalanx/actions/workflows/ci.yml/badge.svg)](https://github.com/smelc/phalanx/actions/workflows/ci.yml)
[![actionlint](https://github.com/smelc/phalanx/actions/workflows/actionlint.yml/badge.svg)](https://github.com/smelc/phalanx/actions/workflows/actionlint.yml)
[![shellcheck](https://github.com/smelc/phalanx/actions/workflows/shellcheck.yml/badge.svg)](https://github.com/smelc/phalanx/actions/workflows/shellcheck.yml)

# phalanx

Terminal control plane for managing multiple AI sessions on a single machine. Inspired by lazygit, focused on Claude Code today, designed so other terminal AIs and transports plug in behind the same protocol.

## What it does

- Auto-discovers all your Claude sessions across the host (`~/.claude/projects`) and any running Docker container — no configuration.
- Shows which ones Claude has finished responding to and is now waiting on you (bell indicator).
- Renders a session's transcript live in the right panel — user/assistant turns, tool calls, thinking blocks.
- `Enter` attaches you to a session by shelling out to `claude --resume <id>` (or the docker equivalent), lazygit-`$EDITOR`-style: the TUI suspends, Claude takes the full terminal, the TUI redraws on exit.
- `d` kills a session (with confirmation) by SIGTERM'ing the matching Claude process.

## Install

```bash
cargo build
ln -s "$PWD/bin/phalanx" ~/.local/bin/phalanx   # optional; puts `phalanx` on PATH
```

Requires Rust 1.85+, a modern terminal (OSC 52 for clipboard), `docker` in PATH for container discovery.

## Use

```bash
phalanx                # launch the TUI
phalanx run claude     # spawn Claude under the daemon; this terminal is a transparent client
phalanx list-sessions  # debug: print discovered sessions and exit
```

## Keybindings (vim-style)

| Key       | Action                                              |
|-----------|-----------------------------------------------------|
| `Tab`     | Cycle focus: Sessions → Terminal → Errors           |
| `j`/`k`   | Down / up (selection or scroll, per panel)          |
| `Enter`   | Attach to selected session                          |
| `d`       | Kill selected session (with confirmation)           |
| `y` / `yy`| Copy current line / whole panel (OSC 52 clipboard)  |
| `e` / `c` | Toggle / clear Errors panel                         |
| `q`       | Quit                                                |

## Architecture

Daemon-and-client model, like tmux. `phalanxd` runs as a single-instance-per-user daemon (auto-bootstrapped, no sudo, Unix socket at `$XDG_RUNTIME_DIR/phalanx/sock`) and owns all session state. The TUI is a thin ratatui client over msgpack RPC. Transport is abstracted — `LocalPty` and `DockerExec` today, with room for `Ssh` and others. Discovery is per-source: host scans `~/.claude/projects`; Docker discovery uses `bollard` to `exec` the same scan inside running containers.

## Status

WIP. Discovery (host + docker), bell, attach, kill, clipboard, errors panel, and protocol auto-versioning all work. `phalanx run`-spawned sessions aren't yet tracked in the daemon's session manager, so they don't appear in the list — that's the next slice.
