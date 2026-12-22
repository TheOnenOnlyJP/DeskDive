# Configuration Guide (`deskdive.toml` v1)

DeskDive stores configuration in `~/.config/deskdive/deskdive.toml` (or pass `--config <FILE>` on any command). Secrets never belong in `deskdive.toml`.

See the full annotated template in [`deskdive.example.toml`](../deskdive.example.toml).

## Why five roles (and why you only need one model)

DeskDive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice+screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `deskdive run`** |
| `decide` | Fast yes/no/choice guardrails (addressability, risk checks) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) or, on Windows, `"uia"` (named controls, no model) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role, just like the default template in `deskdive.example.toml`:

```toml
version = 1

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
model_timeout_secs = 60
action_block_enabled = false

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Starting in `v0.4.0`, generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (either on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, DeskDive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use either standard environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or DeskDive's owner-only credentials store (`~/.config/deskdive/env`, `chmod 600`):

```sh
# Preferred: reads one secret from stdin (never appears in process argv)
printf '%s\n' "$DEEPSEEK_API_KEY" | deskdive credential set work

# Inspect stored key names (values are never printed)
deskdive credential list
```

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Clicking controls by name on Windows (`motor = "uia"`)

With `motor = "direct"`, the Brain supplies coordinates. Some models round them to two decimals, which is 51 pixels on a 5120-pixel-wide display. With `motor = "uia"`, the Brain names the control and DeskDive finds its physical rectangle through Windows UI Automation, without a model, API key, or network request:

```toml
[routing]
motor = "uia"
```

- A scan takes up to 180 ms and covers every visible window on the captured displays, so side-by-side applications both work. The active window wins a tie. Add the application to choose the other one: "Save in Notepad".
- Covered, disabled, off-screen, and password controls are never candidates.
- Equally good matches are not guessed. They go to the `decide` role and fail with `Ambiguous motor target` if it cannot separate them.
- Canvas content, games, and windows running as administrator expose no controls. Use `"direct"` or a visual grounding model for those.

Optionally, let [Jev](https://docs.typesafe.ai) choose when names alone do not identify one control:

```toml
[providers.jev]
kind = "uia-jev"
# Defaults: https://api.typesafe.ai/v1/systemone, jev-1.16.0, TYPESAFE_API_KEY.
# For OpenRouter, set endpoint = "https://openrouter.ai/api/v1/decisions" (OPENROUTER_API_KEY).

[routing]
motor = "jev"
```

Exact, unique names still resolve locally. Otherwise the request sends your phrase plus the names, types, positions, window titles, and application names of up to 254 controls. These can include list entries such as message subjects. Screenshots, static page text, and field values are never sent. DeskDive clicks the choice only at a confidence of 0.70 or higher, and falls back to local matching if the request fails or the key is missing.

## Execution modes, pacing, and HUD settings

Under `[control]`:
- `execution_mode`:
  - `"standard"` (default) runs routine actions directly and pauses risky actions at the local `Confirm` card.
  - `"step_confirm"` requires local confirmation before each desktop action and each still export.
  - `"dry_run"` plans and reports actions without touching the desktop (`executed = false`).
  - `"guide"` provides guidance without desktop input.
- `pacing`:
  - `"quick"`: minimal pause before clicking.
  - `"standard"` (default): balanced human-readable motion.
  - `"calm"`: adds a `300 ms` pre-click guard; any user pointer movement past the guard threshold (`3 px` observed on 2x macOS M4) cancels the click cleanly.
- `unknown_text_focus`: `"block"` (default) or `"confirm"`. On macOS, `"confirm"` allows a named single-operation approval prompt only when both accessibility queries return `kAXErrorNoValue` (`-25212`) for the same stable foreground application and window. Secure input, secure fields, and query errors always block.
- `capture_scope`: `"desktop"` (default) or `"active-window"`, which crops each Brain capture to the active window. This gives one application more image detail on a large display, but hides the others from both the Brain and `motor = "uia"`.
- `interrupt_on_external_input`: `false` by default. When enabled, external injected input may pause or trigger double-Escape, never approve confirmations, send F8 pointing, or restore monitor health.
- `wayland_monitor`: `false` by default. Enables opt-in read-only evdev monitoring for physical interruption tracking on Linux Wayland.
- `wayland_restore_token`: `false` by default. Permits storing only the ScreenCast selection token privately so repeated Wayland captures can reuse the chosen screen. Grants no input or approval rights.

Under `[ui]`:
- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`, `"ru"`, `"de"`
- `hud_style`: `"pill"`, `"companion"`, `"tray-only"`
- `hud_anchor`: `"top-left"`, `"top-right"`, `"middle-left"`, `"middle-right"`, `"bottom-left"`, `"bottom-right"`
- `hud_scale`: `0.5` to `3.0`
- `share_annotations`: `false` by default. On Windows, allows only the separate non-interactive passive annotation layer to be shared when display affinity exclusion is effective. Pill, Panel, Canvas, Confirm, review previews, and REC remain excluded.

Under `[screenshots]`:
- Still Export is off by default. Set `dir` to a local directory to let the Brain request `save_screenshot` in `"standard"` or `"step_confirm"`. Each save shows a local notice. In `"step_confirm"`, you must approve each save. At most one original pre-action or reviewed frame can be saved per turn. File paths and image bytes stay out of model feedback and memory.

Under `[flight]` (local diagnostics, off by default):
- `enabled`: `true` records each session under `~/.config/deskdive/flight/<session>/`, so that a missed click can be explained with `deskdive flight report`. `events.jsonl` is written line by line and can be followed while DeskDive runs. Restart the daemon after changing it. Nothing is uploaded.
- `save_images`: `true` by default. Keeps the exact JPEG of each Gemini Live upload and crops of up to 960x640 pixels around each target, before and after the action.
- `max_bytes`: `524288000` (500 MiB) by default, across all sessions. The oldest sessions go first, then the oldest images of the running one.
- `retention_days`: `7` by default. Say "flag that" or "bookmark that" to mark the previous action. Flagged sessions are kept until you delete them.
- `denylist`: parts of application names or window titles. While a match is visible, no image is saved, and its control names are replaced.

Recordings contain more than the usage history: recognized speech, the control labels you asked for, window titles, and the names of controls on the screen. Text that DeskDive types is stored only as a length, but if you dictate it, the recognized speech contains it. Password fields are never named. They are blacked out in crops, and images of that turn are withheld or deleted. They can only be found by a UI Automation scan, so `motor = "uia"` is needed for this protection. API keys, headers and audio are never recorded.

These preferences can be changed persistently in `deskdive ui` (`4 System`) or by editing `deskdive.toml`, and temporarily overridden per command via `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, and `--skin`. Changing `[control]` opt-ins or `[flight]` settings and `[screenshots]` directories applies to new sessions or after restarting the daemon.

## Optional local recording, watch, EOT, and provider metadata

- `[recording]` (human-initiated only via CLI/TUI/popover; never exposed to AI models or MCP):
  - `output_dir`: target directory for finalized MP4 files (defaults to `~/.config/deskdive/recordings`).
  - `include_hud`: `true` by default; `false` omits DeskDive's HUD when supported by the OS recorder (on Windows without capture exclusion support, returns a clean unsupported error).
  - `max_disk_mb`: optional positive cap; old recordings are never auto-deleted (stops cleanly when full).
- `[watch]` (optional passive local-first monitor; holds zero desktop control authority):
  - `enabled`: `false` by default; `interval_ms` (default `2000`), `allow_remote` (`false`), optional `max_calls`, optional `condition`.
- `[control.speech_eot]` (optional external HTTP end-of-turn sidecar):
  - `enabled`: `false` by default; optional `endpoint`, `timeout_ms`, and `threshold` (`0.0` to `1.0`).
- Per-provider `[providers.<name>]` fields:
  - `timeout_secs`: optional positive integer (`>= 1`).
  - `vision_max_edge`: optional positive pixel limit (`>= 1`); HTTP Brain defaults to `1280` without upscaling.
  - `vision_detail`: optional image detail (`auto`, `low`, `high`, or `original`); Gemini Live maps `low`/`high` to `mediaResolution`, which trades image tokens for detail.
  - `http_headers`: optional map of non-secret public HTTP headers sent on HTTP model and transcription requests only (never sent on proxy handshakes or WebSocket upgrades).
  - `transcription_language`: optional BCP 47 tag sent only on Speech transcription requests (including non-streaming retries), independent of `[ui] locale`.
- Ollama Cloud credentials: only HTTPS requests targeting `ollama.com` resolve the default Ollama Cloud API key; HTTP, localhost, custom endpoints, and lookalike hostnames never receive a default cloud key unless `api_key_env` or `credential_name` is set explicitly.

## Network proxies

Model HTTP requests and WebSocket upgrades honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, supporting `http://` CONNECT tunnels and `socks5://` / `socks5h://` proxies. Unsupported proxy schemes fail cleanly without leaking credentials. Provider-configured `http_headers` are never attached to proxy handshakes or WebSocket upgrade requests. Connectivity probes used by `doctor` and `provider test` stay direct without auth headers.

## Upgrading from v0.3

Existing `v0.3` configs (`[profiles.*]` + string `[routing]`) continue to load automatically in `v0.4.2`. To convert your file to `version = 1` cleanly:

```sh
# Preview the exact unified diff without modifying anything
deskdive config migrate

# Apply the migration after saving a private backup
deskdive config migrate --apply
```

Run `deskdive config show --json` afterwards to verify the resolved providers and role bindings.
