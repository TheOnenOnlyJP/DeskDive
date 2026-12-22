# Architecture and Extension Guide

DeskDive `v0.4.2` organizes the codebase into clear, decoupled layers so new models, desktop environments, and agent integrations plug into existing interfaces instead of patching across unrelated modules.

## System overview

```mermaid
flowchart TB
  subgraph L1["1. Entry Points"]
    UI["deskdive ui\n(Wizard + 4-view TUI)"]
    CLI["18 CLI commands\n(--json)"]
    MCP["deskdive mcp / connect\n(Claude Code, Codex, OpenCode, Cursor)"]
    ACP["Local ACP uplinks\n(qwen, gemini, codex-acp, claude-agent-acp)"]
    HUD["Native HUD & Tray\n(Pill, Companion, Confirm cards)"]
  end

  subgraph L2["2. Resident Daemon & Local Control"]
    IPC["Local IPC v2\n(0700 Unix socket / SID-locked Named Pipe)"]
    CLAIM["Single-writer DesktopClaim\n(runtime.lock)"]
    OWNER["Owner / Authority / Gate / Motion\n(Takeover pause, Confirm, Calm 300 ms)"]
  end

  subgraph L3["3. Five-Role Inference Catalog"]
    CAT["Catalog & RoutePlan\n(version = 1 TOML, 0600 credentials)"]
    ROLES["Speech | Brain (required) | Decide | Motor | Verify"]
    EX["Bounded HTTP & Realtime WebSocket exchanges"]
  end

  subgraph L4["4. Four Unified Desktop Backends"]
    X11["Linux X11\n(MIT-SHM, XTest, XI2)"]
    WL["Linux Wayland\n(ScreenShot2 / Portal, layer-shell)"]
    MAC["macOS\n(ScreenCaptureKit, CGEvent, AppKit)"]
    WIN["Windows\n(Win32, layered HUD, tray recovery)"]
  end

  L1 --> IPC
  IPC --> CLAIM --> OWNER
  OWNER --> CAT --> ROLES --> EX
  OWNER --> L4
  HUD --> OWNER
```

## Module structure

In `v0.3`, a single interactive loop mixed display calls, model turns, overlays, and terminal output. Adding Wayland, Windows HiDPI, macOS `ScreenCaptureKit`, a resident daemon, and a terminal console onto that loop would have tightly coupled platform fixes across unrelated files.

`v0.4.2` separates responsibilities into explicit contracts:

1. **Entry points (`src/cli/`, `src/tui/`, `src/mcp.rs`, `src/connect/`, `src/overlay/`, `src/tray/`)**
   All user-facing surfaces talk to the same daemon IPC or direct control interfaces. The TUI never duplicates safety logic, and `deskdive connect` edits only DeskDive's own MCP entry inside supported host configurations.
2. **Resident daemon and local IPC (`src/daemon/`, `src/host/`)**
   A single background process owns active desktop sessions under an exclusive lock (`DesktopClaim`). Local IPC runs over a `0700` Unix domain socket (falling back cleanly to `$XDG_RUNTIME_DIR` or `/tmp/deskdive-<uid>-<hash>` when `$HOME` exceeds `SUN_LEN`) or a current-SID-restricted Windows Named Pipe. Attached callers negotiate optional `desktop_act` submission options (`post_action`, `return_observation`) while keeping unknown older peers rejected and preserving grants across disconnects. Local ACP agent jobs (`src/daemon/acp.rs`, `src/daemon/uplink.rs`) run through this same layer so approval prompts reach the native desktop card.
3. **Single-writer control and safety gate (`src/control/`)**
   `Owner`, `Authority`, `Gate`, and `Motion` enforce execution modes (`standard`, `step_confirm`, `dry_run`, `guide`), input provenance (`Physical`, `Synthetic`, `ExternalInjected`), instant stop, repeat guards, review-time pause causes, Hold-F8 conversational pointing (derived view only, zero mutation of clean source frames), and the `Calm` `300 ms` pre-click guard. External MCP calls and synthetic inputs cannot approve `Confirm` or ACP approval cards; external injected input can interrupt only when explicitly opted in.
4. **Five-role inference router (`src/models/`, `src/config/`)**
   `Catalog` resolves provider definitions and role bindings from `deskdive.toml` (`version = 1`) into a unified `RoutePlan` across bounded HTTP and realtime WebSocket exchanges (`src/models/exchange/`). Public HTTP headers travel on HTTP model and transcription requests only (never on proxy handshakes or WebSocket upgrades), transcription language hints stay scoped to Speech requests, and generic endpoints never silently substitute stale default model IDs.
5. **Four unified desktop backends (`src/desktop/`)**
   `driver.rs` defines the shared capture, input, monitor, and window contract implemented by `x11/`, `wayland.rs` + `kwin.rs`, `macos/`, and `win32/`. Clean source observations stay isolated from operator recordings (`src/recording/`), Still Export (`src/screenshots.rs`), and optional Windows passive-annotation sharing (trusted HUD layers always remain excluded). Still Export is off by default. Setting `[screenshots] dir` enables the Brain’s `save_screenshot` tool in `standard` and `step_confirm` for one clean frame per turn. Each save shows a local notice and requires individual approval in `step_confirm`. Each backend reports supported capabilities explicitly; native Wayland remains capture-only without physical input actuation or trusted confirmation cards.
6. **Private state and telemetry (`src/config/memory.rs`, `src/telemetry/`)**
   Secrets stay in the environment or owner-only credential store (`0600`), standalone `run --dev` diagnostics write redacted metadata to `stderr` only, memory rejects secret-like lines and saved still paths/bytes, and token/latency ledgers power `deskdive usage` and `deskdive history`. The opt-in flight recorder (`src/flight/`) is separate because its records do contain names, speech, and images. It has its own directory and limits, and two bounded lanes with low-priority threads that drop data rather than delay an action.

## Where to extend DeskDive

| Task | Primary files |
| --- | --- |
| Add or fix a model provider protocol | `src/models/catalog.rs`, `src/models/brain/`, `src/models/exchange/` |
| Add a local decision or verify backend | `src/models/decider/`, `src/models/verify/`, `engine/vlx/` |
| Add a motor or grounding adapter | `src/models/motor/`, `engine/dexter/`, `engine/grounder/` |
| Fix Linux X11 capture, input, or overlay | `src/desktop/x11/`, `src/overlay/x11.rs` |
| Fix Linux Wayland compositors (KWin, Sway, Hyprland, GNOME) | `src/desktop/wayland.rs`, `src/desktop/kwin.rs`, `src/overlay/wayland/` |
| Fix macOS capture, input, tray, or safe-area HUD | `src/desktop/macos/`, `src/overlay/macos/`, `src/tray/macos.rs` |
| Fix Windows capture, input, DPI, HUD, or tray | `src/desktop/win32/`, `src/overlay/win32.rs`, `src/tray/win32.rs` |
| Adjust safety gate, takeover, or pacing rules | `src/control/owner.rs`, `src/control/gate.rs`, `src/control/motion.rs` |
| Add a CLI subcommand or TUI view | `src/cli/`, `src/tui/` |
| Add or adjust a coding agent host in `connect` | `src/connect/mod.rs` |
| Update 8-locale UI copy | `src/i18n/catalog.rs` |

## Post-v0.4.0 maintenance notes

- After `v0.4.0` lands on `main`, development returns to open PR intake and regular `v0.4.x` releases to absorb queued and new community PRs faster.
- Planned internal cleanup for `v0.4.x` includes splitting `src/desktop/wayland.rs`, trimming `Overlay` trait defaults, and moving shared value types into a neutral module without changing public CLI or config contracts.
- Compatibility across four operating systems and multiple compositors may still have uncovered edge cases. Issues and PRs with `deskdive doctor --json` output are welcome.
