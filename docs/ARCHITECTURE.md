# Basejump — Architecture & Design

A minimal, local-first Computer Use Agent (CUA) built with a shared pure-Rust core (`basejump-core`) and thin native OS adapters for **macOS** and **Linux (Hyprland/Wayland)**.

---

## 1. Design Principles

- **OpenAI-compatible endpoints only:** Zero vendor-locked SDKs, zero onboarding bloat, zero telemetry. Every model slot (`planner`, optional `grounder`, optional `gate`, optional `stt`, optional `tts`) is a URL + model ID + optional secret reference in `~/.config/basejump/config.toml` — supporting **local Ollama**, **frontier HTTPS APIs** (OpenAI, OpenRouter, etc.), and **self-hosted network servers** (vLLM, oMLX, llama.cpp, LiteLLM over Tailscale or private LAN).
- **Single native binary per OS (zero IPC hop):**
  - **macOS:** Thin Swift `.app` host (`Basejump.app/Contents/MacOS/basejump`) linking `libbasejump_ffi.a` via a narrow C-ABI. One TCC identity (Screen Recording, Accessibility, Microphone), native `NSApplication` / `NSPanel` HUD, zero orphan processes.
  - **Linux:** Pure Rust single binary (`basejump`) using Hyprland IPC, `grim`, and Wayland/uinput adapters.
- **Deep modules behind one narrow `Platform` seam:** ~85–90% of the system lives in `basejump-core` with zero OS dependencies and fast unit tests against `FakePlatform`.
- **Privacy and safety enforced at the lowest layer:** Excluded-app filtering and secure-field blackout happen *inside* capture before frames leave the adapter; `Esc Esc` and untagged user input trip an atomic abort flag directly inside the OS input tap.

---

## 2. Workspace Layout

```text
basejump/
├── Cargo.toml
├── Makefile
├── config.example.toml
├── brain.example/              # Starter Markdown brain template
├── docs/
│   └── ARCHITECTURE.md
├── crates/
│   ├── basejump-core/          # Pure Rust, zero unsafe, zero OS deps
│   │   └── src/
│   │       ├── config.rs       # TOML config, URL policy (loopback/HTTPS/Tailscale/LAN), secrets
│   │       ├── http.rs         # Shared HTTP client pool & 1-shot transient transport retry
│   │       ├── platform.rs     # The Seam: Platform trait, CapturedFrame, CoordinateTransform, InputAction
│   │       ├── image_ops.rs    # BGRA/RGBA conversion, privacy rect masking, downscale, JPEG, pixel diff
│   │       ├── llm.rs          # OpenAI-compat clients (Planner SSE, Grounder, Gate, STT, TTS)
│   │       ├── agent.rs        # CUA loop, KV-cache compaction, post-action verification, background subagents
│   │       ├── policy.rs       # Shell allowlist, destructive action & messaging send gates
│   │       ├── reflex.rs       # Sub-150ms deterministic fast-paths & positive-match guardrails
│   │       ├── brain.rs        # Markdown brain loader, progressive disclosure, daily sessions
│   │       ├── voice.rs        # VAD utterance framer, rolling conversation window
│   │       ├── voice_session.rs# Full voice pipeline, standby mode, mid-task stop/steer/confirm
│   │       └── tools/          # Auto-detected desktop tools (cua_driver, chrome, spotify, imessage, things, rex)
│   ├── basejump-ffi/           # Thin C-ABI staticlib + include/basejump_core.h for macOS Swift host
│   └── basejump-linux/         # Linux Hyprland/Wayland adapter + CLI binary
└── macos/                      # Thin Swift macOS adapter + Basejump.app host linking libbasejump_ffi.a
    ├── Package.swift
    └── Sources/
        ├── CBasejumpCore/      # C modulemap pointing to basejump_core.h
        └── BasejumpMac/        # ScreenCaptureKit, AX/WCAG, CGEvent/CGEventTap, AVAudioEngine, NSPanel HUD
```

---

## 3. The `Platform` Seam

`basejump-core` depends only on the `Platform` trait:

```rust
pub trait Platform: Send + Sync {
    /// Captures the active display with excluded apps already omitted/blacked out
    /// and focused secure text fields redacted.
    fn capture(&self, excluded_apps: &[String]) -> Result<RawFrame>;

    /// Optional 1ms Accessibility lookup at normalized [0, 1] point on the captured frame.
    /// macOS implements via AXUIElementCopyElementAtPosition; Linux returns None cleanly.
    fn inspect_point(&self, transform: &CoordinateTransform, norm_x: f64, norm_y: f64) -> Option<AxElement>;

    /// Executes real OS input (tagged synthetic events on macOS; Wayland/uinput on Linux).
    /// Must check the OS-level atomic abort flag before emitting any event.
    fn execute(&self, action: &PlatformAction) -> Result<()>;

    /// Returns true if Esc Esc or real (untagged) user input has tripped the kill switch.
    fn is_aborted(&self) -> bool;

    /// Resets the abort flag before starting a new explicit user turn.
    fn clear_abort(&self);

    /// Updates HUD state (no-op in CLI mode).
    fn set_hud(&self, state: HudState);
}
```

### Coordinate Discipline

Four coordinate spaces exist in desktop automation: physical HiDPI pixels, global logical points (which can be negative on secondary monitors), downscaled VLM image pixels, and model formats (`pixels` vs `norm1000`).

To prevent coordinate leakage:
1. Every `RawFrame` carries an immutable `CoordinateTransform { display_origin_x, display_origin_y, logical_width, logical_height, raw_width, raw_height }`.
2. Inside `basejump-core`, all coordinates are normalized `[0.0, 1.0]` relative to the captured frame.
3. `llm.rs` translates between the model's `coordinate_space` (`pixels` of the **sent** downscaled image, or `norm1000`) and `[0.0, 1.0]`.
4. `CoordinateTransform::to_logical_point(norm_x, norm_y)` maps `[0.0, 1.0]` to exact global logical points for native input injection.

---

## 4. Configuration & Endpoint URL Policy

All user-specific settings live in `~/.config/basejump/config.toml` (see [`config.example.toml`](../config.example.toml)):

- **Local Ollama:** `http://127.0.0.1:11434/v1` (keyless, always allowed)
- **Frontier OpenAI-compatible APIs:** `https://api.openai.com/v1`, `https://openrouter.ai/api/v1`, etc. (`api_key_env = "OPENAI_API_KEY"`, always allowed)
- **Self-hosted network servers:**
  - Tailscale hosts (`*.ts.net`, CGNAT `100.64.0.0/10`, ULA `fd7a:115c:a1e0::/48`) when `allow_tailscale_http = true` (default)
  - Private LAN hosts (RFC1918 `10/8`, `172.16/12`, `192.168/16`, link-local, `*.local`) when `allow_local_network_http = true` (opt-in)
- Plain `http://` to public hosts is always rejected.

---

## 5. CUA Execution, Verification & KV-Cache Strategy

### Tool Schema (Auto-Detected & Mode-Switched)
- Pointer tools mode-switch cleanly between raw coordinates and semantic `target` descriptions when `[grounder]` is configured.
- Optional integrations (`chrome_focus`/`chrome_tabs`, `cua_apps`/`cua_computer`/`cua_browser`, `spotify_control`, `imessage_control`, `things_control`, `rex_control`) are auto-detected at startup and only exposed in the tool schema and system prompt when available (or explicitly enabled in `[tools]`).
- `ask(question)` keeps the active voice/CLI session open awaiting an immediate reply; `done(reply, spoken?)` finishes the turn, optionally speaks a short summary, and compacts inter-turn screenshots.

### Adaptive Settle & Post-Action Verification
After interactive actions (`click`, `drag`, `scroll`, `type_text`, `press_key`):
1. Wait briefly and capture frame `A`; if UI is still animating, allow an extra settle beat.
2. Compute structured verification signals: `local_diff_pct` (96×96 px window around pointer target), `global_diff_pct`, and `ax_changed`.
3. Return the fresh screenshot and verification JSON, warning on pointer/scroll no-ops only when all three signals stay below threshold.

### KV-Cache Policy
- **Tier 0 (Static prefix):** System prompt + tool schemas + `SOUL.md` + `USER.md` + `USER.local.md` + `MEMORY.md` + auto-generated `skills/*/SKILL.md` frontmatter index. Reloaded automatically on file `mtime` change.
- **Within a task:** Append-only messages (compacting only the oldest frames on very long tasks) to maximize prompt-prefix cache hits.
- **Between turns:** Compact completed multi-step image traces into a concise text summary.
- **Tier 1 (`apps/*.md`):** Appended as context when frontmost app changes without mutating Tier 0.

---

## 6. Cross-Platform Markdown Brain

```text
brain/
├── SOUL.md                  # Tier 0: identity, operating rules, safety boundaries
├── USER.md                  # Tier 0: shared preferences
├── USER.local.md            # Tier 0 (gitignored): machine-specific shortcuts & notes
├── MEMORY.md                # Tier 0: compact durable index (<2 KB)
├── apps/                    # Tier 1: auto-matched by macOS bundle_id, Linux class, or window title
│   └── browser.md
├── skills/                  # Tier 2: Agent Skills format (frontmatter indexed; body loaded via load_skill)
│   ├── cua-driver/SKILL.md
│   └── skill-creator/SKILL.md
├── memory/                  # Tier 2: topic notes via read_memory / write_memory (path-jailed)
└── sessions/                # Append-only YYYY-MM-DD.md transcripts
```

---

## 7. Safety Model

1. **OS-level atomic kill switch:** `Esc Esc` or real (untagged) mouse/keyboard takeover sets an atomic abort/takeover flag inside the OS input tap, dropping queued synthetic actions and cancelling in-flight HTTP streams.
2. **Privacy fence:** GPU-level excluded-app filtering (`SCContentFilter` on macOS) or window-rect blackout (`hyprctl clients` on Hyprland), plus O(1) `AXFocusedUIElement` `AXSecureTextField` redaction on macOS — all sealed inside capture.
3. **Harness gates:** Strict `run_shell` executable allowlist, explicit confirmation prompts for destructive clicks/keys/shell commands and external message sends (`Messages`, `Slack`, `Signal`, mail archive/delete modals), plus optional System-1 risk scoring via `[gate]`.
