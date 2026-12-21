# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-21

### Added
- Pure-Rust Computer Use Agent core (`basejump-core`), C-ABI static library (`basejump-ffi`), native macOS Swift menu-bar app (`Basejump.app`), and Linux Hyprland/Wayland CLI (`basejump-linux`).
- OpenAI-compatible multi-backend model support across `[planner]`, `[grounder]`, `[gate]`, `[stt]`, and `[tts]`:
  - Keyless local **Ollama** (`http://127.0.0.1:11434/v1`).
  - Frontier HTTPS APIs (OpenAI, OpenRouter, etc.) via `api_key_env`.
  - Self-hosted network servers over Tailscale (`allow_tailscale_http`) or opt-in private LAN (`allow_local_network_http`).
- Hybrid automation stack: sub-150 ms deterministic reflexes, native Accessibility/WCAG element queries (`ui_elements` + batched `ui_act`), optional [Cua Driver](https://github.com/trycua/cua) MCP backend (`cua_apps`, `cua_computer`, `cua_browser`), and vision-grounded screenshots with local/global pixel-diff verification.
- Hands-free macOS voice pipeline with energy VAD, soft wake-word matching, optional System-1 chatter/risk gate, voice Standby mode, mid-task stop/steering, and optional TTS playback.
- Visible Markdown Brain (`~/brain`) with mtime hot-reload, app-matched notes, on-demand skills, path-jailed memory, and daily session transcripts (plus starter `brain.example/`).
- Safety harness: OS-level `Esc Esc` / user-input kill switch, password-manager exclusion and secure-field redaction inside capture, strict `run_shell` allowlist, Coach Mode (annotate-only), and confirmation gates for destructive and messaging actions.
- Auto-detected optional integrations (`[tools]`, `[browser]`, `[window_manager]`) for Chrome, Spotify, iMessage, Things 3, Rex, and tiling window manager chords.
- GitHub Actions CI (`fmt`, `clippy`, `test`, macOS & Linux builds, Conventional Commits check) and tag-based GitHub Releases (`v*.*.*`).

[Unreleased]: https://github.com/jparavisini/basejump/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/jparavisini/basejump/releases/tag/v0.1.0
