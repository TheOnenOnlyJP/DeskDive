# CLI, TUI Console, MCP, and Local ACP Guide

DeskDive `v0.4.2` gives you three interchangeable ways to work: an interactive terminal console (`deskdive ui`), 19 scriptable CLI subcommands (all supporting `--json`), and native MCP / local ACP integrations.

## 1. Terminal console (`deskdive ui`)

Run `deskdive ui` in any terminal (works locally and over SSH):

- **First-run wizard** (when no `deskdive.toml` exists yet):
  1. Choose interface language (auto-selects from your system locale across 8 languages, including German and Russian).
  2. Pick a model provider preset, select an auto-detected local ACP CLI tool, or skip for later.
  3. Choose execution mode (`Standard`, `Confirm all`, `Dry run`) and pacing.
- **Four console views** (switch with `1`-`4` or `Tab`, exit with `q`):
  - **`1 Live`**: Resident daemon status, `[s] Start daemon`, typed pause reason when paused, active route, execution defaults, local recording toggle (`v`), transient path-free still-export notices, and most recent run.
  - **`2 Models`**: Manage named providers, assign the 5 roles (`Brain`, `Decide`, `Motor`, `Verify`, `Speech`), set credentials, and test reachability. When a shared provider omits a provider-level `model`, the detail pane displays `Model override`.
  - **`3 Activity`**: Recent 7-day execution history (`u` opens usage and estimated cost).
  - **`4 System`**: Persistent preferences (8 locales, desktop HUD style/anchor/skin, execution mode, pacing, recording settings), memory browser (`g`), diagnostics (`h`), and session reset (`x`).

On narrow terminals (including 79 columns), the layout switches cleanly to a single-column view with compact tabs and printable ASCII fallbacks for Windows Console compatibility.

![DeskDive v0.4 terminal console Models view](../assets/deskdive-tui-models.png)

## 2. Full CLI reference (19 commands)

Every command accepts `--json` for scripting and agent callers, plus `--config <TOML>`, `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--skin`, and `--session <wayland|x11>`.

| Group | Commands | Purpose |
| --- | --- | --- |
| **Console & interactive** | `deskdive ui`<br>`deskdive run [--prompt TEXT] [--text-only] [--headless] [--dev]` | Open the terminal console or start a direct voice/text session. `--dev` writes redacted standalone model diagnostics to `stderr` only (incompatible with `--json` and attached sessions). |
| **Daemon, session & recording** | `deskdive daemon start\|stop\|status\|run\|logs`<br>`deskdive session status\|pause\|resume\|stop\|reset`<br>`deskdive record start\|status\|stop` | Manage the single-writer background service, inspect or control the live session, or toggle default-off local screen recording. |
| **Config & models** | `deskdive config show\|migrate`<br>`deskdive provider list\|add\|edit\|remove\|route\|test`<br>`deskdive credential list\|set\|remove` | Inspect/migrate `deskdive.toml`, wire named providers to roles, test reachability without leaking secrets, and store keys privately via stdin. |
| **Host integration & MCP** | `deskdive connect <claude-code\|codex\|opencode\|cursor\|antigravity>`<br>`deskdive disconnect <host>`<br>`deskdive mcp [--headless] [--print-config]` | Register/remove DeskDive cleanly in coding agent configs, or serve the 6 desktop tools over JSON-RPC stdio. |
| **Local ACP uplinks** | `deskdive uplink list\|prompt\|cancel\|steer\|progress` | List auto-detected local ACP CLI agents, send jobs, steer active jobs, inspect cursor-based progress, or cancel running work. |
| **Memory & diagnostics** | `deskdive memory list\|add\|forget\|edit\|reload`<br>`deskdive self-check`<br>`deskdive doctor [--all-routes] [--auth]` | Manage private persistent memory, test local capture/HUD/input monitoring, and check environment health. |
| **Records & benchmarks** | `deskdive usage [--days N]`<br>`deskdive history [--days N]`<br>`deskdive bench --output <DIR> [--gui]`<br>`deskdive register [--overwrite]` | Summarize token usage and cost, list recorded runs, benchmark capture/models, or register KWin Wayland desktop authorization. |
| **Click diagnostics** | `deskdive uia-probe <QUERY> [--foreground APP] [--repeat N] [--hit-test]`<br>`deskdive flight report [SESSION] [--last N]`<br>`deskdive flight fixture <EVENT> --expect <LABEL> [--out FILE]` | Look up a Windows control by name without clicking it, explain recorded actions by failure class, or export a recorded scan as an anonymous test case. Recording needs [`[flight]`](configuration.md). |

> **Note**: Changing and persisting UI/pacing preferences (`locale`, `hud_style`, `hud_anchor`, `skin`, `execution_mode`, `pacing`) is currently done in `deskdive ui` (`4 System`) or by editing `deskdive.toml`. CLI flags apply per invocation.

### Common CLI examples

```sh
# Check host readiness in JSON
deskdive doctor --json

# Add an OpenAI-compatible provider (explicit --model required) and route brain to it
deskdive provider add local_vllm --kind openai-compat --endpoint http://127.0.0.1:8000/v1 --model my-model
deskdive provider route brain local_vllm

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | deskdive credential set work

# Register DeskDive inside Claude Code without touching other settings
deskdive connect claude-code

# Preview v0.3 -> v0.4 config migration before applying
deskdive config migrate
```

## 3. What local ACP uplinks are (`deskdive uplink`)

**ACP (Agent Client Protocol)** lets DeskDive talk to local command-line agents over stdin/stdout JSON-RPC without asking you to configure a separate API key.

During first-run setup, DeskDive checks `PATH` for five supported local CLIs:
- `codex-acp`
- `claude-agent-acp`
- `qwen` (invoked with `--acp`)
- `gemini` (invoked with `--acp`)
- `qodercli` (invoked with `--acp`)

If any are found, DeskDive lists them dynamically under setup step 2 (machines without them do not see those entries). Choosing one adds an `[uplinks.<name>]` entry so you can dispatch jobs via `deskdive uplink prompt` while permission requests route through DeskDive's native desktop approval card.

## 4. MCP desktop tools (`deskdive mcp`)

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded screenshot and display geometry (`monitor_id`, `max_size` optional). |
| `desktop_act` | Submit one action or update with the observed envelope (`post_action` defaults to `automatic`; `client_managed` skips optional verification for point moves, clicks, and scrolls while keeping local review and progress checks. `return_observation` optionally returns a fresh post-action JPEG without losing applied receipts on capture failure). |
| `overlay_annotate` | Draw click-through highlights (`circle`, `box`, `arrow`, `label`) or clear with an empty list. |
| `session_status` | Read current state (`Active`, `Paused`, `Reviewing`, etc.) and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held inputs, and flush pending audio immediately. |

Pass `--headless` to keep desktop tools available without rendering the floating HUD pill.
