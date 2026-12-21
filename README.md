<div align="center">

<img src="docs/assets/banner.svg" alt="Basejump: Local-First Desktop Voice and Computer Use Agent" width="100%" />

<br />

[![CI](https://img.shields.io/github/actions/workflow/status/jparavisini/basejump/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&label=CI&color=22D3EE)](https://github.com/jparavisini/basejump/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/jparavisini/basejump?style=for-the-badge&logo=github&color=F59E0B)](https://github.com/jparavisini/basejump/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-38BDF8.svg?style=for-the-badge)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-E88B28?style=for-the-badge&logo=rust&logoColor=white)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/macOS%20%7C%20Linux-0C0E12?style=for-the-badge&logo=apple&logoColor=D4D8E0)](#-install)
[![Backends](https://img.shields.io/badge/Ollama%20%7C%20Decisions%20%7C%20Tailscale%20%7C%20OpenAI-0C0E12?style=for-the-badge&color=1A1D24&labelColor=F59E0B)](#-models-and-backends)

<br />

**A local-first desktop voice and Computer Use Agent for macOS and Linux.**  
Pure-Rust core (~4 MB binary) with thin native adapters (Swift menu-bar app on macOS, Hyprland/Wayland binary on Linux). Runs on local Ollama, a homelab GPU over Tailscale/LAN, or any OpenAI-compatible API if you don't mind sending screenshots to the cloud.

[**Install**](#-install) · [**Demos**](#-demos) · [**How It Stays Fast**](#-how-it-stays-fast) · [**Models & Backends**](#-models-and-backends) · [**Safety**](#-safety-in-the-harness) · [**Architecture**](docs/ARCHITECTURE.md)

</div>

---

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/jparavisini/basejump/main/install.sh | sh
```

Detects macOS (Apple Silicon) or Linux (`x86_64`), downloads the latest release, checks SHA256, installs `Basejump.app` or the `basejump` binary, and scaffolds `~/.config/basejump/config.toml` and `~/brain/` without touching existing files.

Prefer building from source: `git clone https://github.com/jparavisini/basejump.git && cd basejump && make app` (macOS) or `make linux` (Linux).

---

## Demos

<div align="center">
  <img src="docs/assets/demo.gif" alt="Basejump demo: voice WCAG batching, confirm card safety gate, standby mode, and Command Bar" width="900" />
</div>

<br />

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/assets/screenshot-wcag.png" alt="Native WCAG batch selection" />
      <sub><strong>Native AX / WCAG Batching</strong><br/>Queries labeled controls in the Accessibility tree and toggles N items in one ~80ms call.</sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/assets/screenshot-confirm.png" alt="Harness Confirm Card safety gate" />
      <sub><strong>Default-Deny Confirm Cards</strong><br/>Messages, mail archives, and mutating shell commands pause for <code>Return</code> or <code>Esc</code>.</sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/assets/screenshot-commandbar.png" alt="Opt+Space Command Bar on Local Ollama" />
      <sub><strong><code>Opt+Space</code> Command Bar</strong><br/>Type or speak hands-free against local Ollama, a homelab GPU, or a frontier API.</sub>
    </td>
  </tr>
</table>

---

## How It Stays Fast

Screenshot-and-click loops burn 5-10 seconds per step just to switch a tab. Basejump avoids them whenever possible by layering a System-1 decision model and four execution paths behind one Rust core:

| Layer | Latency | What it handles |
| :--- | :---: | :--- |
| **System-1 Decision Model (`[gate]`)** | **Sub-second** | Filters room chatter, routes voice commands, and scores action risk via `/v1/decisions` (e.g. H2O-Lightning-4B) or a small chat model before the main planner wakes up |
| **1. Deterministic Reflexes** | **`< 15 ms`** | Browser tabs, Google search, Spotify playback, workspace chords, date/time with zero LLM round-trip |
| **2. Native AX / WCAG Batch** | **`~ 80 ms`** | Queries checkboxes, buttons, and links in the live Accessibility tree and acts on multiple IDs in one call |
| **3. [Cua Driver](https://github.com/trycua/cua) MCP** | **Background** | Batches up to 12 native UI actions plus Chrome CDP automation without stealing your cursor or window focus |
| **4. Vision Loop + Pixel Diff** | **Fallback** | Retina capture, KV-cache compaction, and local/global pixel-diff verification when an app has no structured UI tree |

---

## Models and Backends

<div align="center">
  <img src="docs/assets/architecture-backends.svg" alt="Basejump multi-backend and hybrid execution stack" width="100%" />
</div>

<br />

Every model slot (`[planner]`, optional `[gate]` decision model, `[grounder]`, `[stt]`, `[tts]`) is independently configurable in `~/.config/basejump/config.toml`. Plain `http://` is allowed on loopback (`localhost`/`127.0.0.1`), Tailscale (`allow_tailscale_http = true`), and opt-in private LAN (`allow_local_network_http = true`), and blocked on public hosts.

<table>
<tr>
<th width="33%">Local Ollama (Default)</th>
<th width="33%">Self-Hosted Network</th>
<th width="33%">Frontier APIs</th>
</tr>
<tr>
<td valign="top">

Keyless and 100% on-device:
```bash
ollama pull qwen2.5vl:7b
ollama pull llama3.2:3b # optional [gate]
```
```toml
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
```

</td>
<td valign="top">

vLLM, oMLX, llama.cpp, LiteLLM, or a `/v1/decisions` server over Tailscale/LAN:
```toml
allow_tailscale_http = true
allow_local_network_http = false

[planner]
base_url = "http://gpu.tailnet.ts.net:8000/v1"
model = "your-vision-model"

[gate]
base_url = "http://gpu.tailnet.ts.net:8010/v1"
model = "h2o-lightning-4b"
```

</td>
<td valign="top">

OpenAI, OpenRouter, Together (if you don't mind cloud privacy tradeoffs):
```bash
export OPENAI_API_KEY="sk-..."
```
```toml
[planner]
base_url = "https://api.openai.com/v1"
model = "gpt-4o"
api_key_env = "OPENAI_API_KEY"
```

</td>
</tr>
</table>

Mix and match freely across slots. Full commented template in [`config.example.toml`](config.example.toml).

---

## Safety in the Harness

Safety rules live in the Rust and OS harness rather than hoping the prompt obeys:

- **`Esc+Esc` and mouse-takeover kill switch:** Double-tapping `Esc` or moving your real mouse/keyboard flips an atomic abort flag inside the OS event tap, dropping queued input and cancelling in-flight HTTP streams.
- **GPU-level privacy fence:** Password managers (`1Password`, `Bitwarden`, `KeePassXC`, `Keychain`) and focused secure text fields are blacked out inside capture before frames reach the core.
- **Default-deny confirmation gates:** Sending messages (`Messages`, `Slack`, `Signal`), archiving/deleting mail, and mutating shell commands require explicit `Return` (or spoken yes) confirmation.
- **Strict shell allowlist:** `run_shell` hard-blocks any executable outside `[shell].allowlist` by default.
- **Coach Mode and Standby Mode:** Coach Mode draws screen annotations (circles, arrows, notes) without clicking. Saying "go to sleep" puts voice listening into Standby until you say "wake up".

---

## Markdown Brain (`~/brain`)

All preferences, app shortcuts, skills, and transcripts live in plain Markdown files that hot-reload between turns with no restart:

```text
~/brain/
├── SOUL.md          # Persona and operating rules
├── USER.md          # Preferences (+ optional gitignored USER.local.md)
├── MEMORY.md        # Compact durable index
├── apps/            # Auto-loaded when the matching app/window is frontmost
├── skills/          # On-demand skills via load_skill() (includes skill-creator)
└── sessions/        # Daily YYYY-MM-DD.md transcripts
```

---

## Running It

<details>
<summary><strong>macOS (14+, Apple Silicon)</strong></summary>

```bash
basejump check-config
open /Applications/Basejump.app
```

Grant **Screen Recording**, **Accessibility**, and (if `[stt]` is configured) **Microphone** when prompted. Use **`Opt+Space`** for the Command Bar, **`Esc+Esc`** to abort, or click the menu-bar K.I.T.T. bar to toggle mic, TTS, Coach Mode, Wake-Word, or Standby.

</details>

<details>
<summary><strong>Linux (Hyprland / Wayland)</strong></summary>

```bash
basejump check-config
basejump run "Open Firefox and check the weather"
```

Uses `grim` for capture and `ydotool` / `wtype` for input, or [`cua-driver`](https://github.com/trycua/cua) when installed.

</details>

---

## Docs and License

- [Architecture & Design](docs/ARCHITECTURE.md) · [Changelog](CHANGELOG.md) · [Contributing & Conventional Commits](CONTRIBUTING.md)
- MIT License. See [LICENSE](LICENSE).
