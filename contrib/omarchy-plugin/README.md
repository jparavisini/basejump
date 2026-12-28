# Basejump for the Omarchy bar

An Omarchy shell plugin that puts Basejump in the bar: the live state mark the
macOS app draws in its menu bar, the toggles that menu offered, the confirm
gate, a command bar for typing a prompt, and the coach-mode overlay.

It talks to `basejump voice` over `basejump ctl` — no extra daemon, no polling.

## Install

```bash
cp -r contrib/omarchy-plugin/jblasbalg.basejump ~/.config/omarchy/plugins/
omarchy plugin validate ~/.config/omarchy/plugins/jblasbalg.basejump
omarchy agent look plugin ~/.config/omarchy/plugins/jblasbalg.basejump   # optional: see it first
omarchy bar put jblasbalg.basejump --section right
```

`basejump` must be on the plugin's path at `~/.local/bin/basejump`:

```bash
ln -sf "$PWD/target/release/basejump" ~/.local/bin/basejump
```

## Hotkey

The command bar is a `KeyboardPanel`, so a Hyprland binding opens it. Add to
`~/.config/hypr/bindings.lua`:

```lua
-- Ask Basejump with the keyboard
o.bind("ALT + SHIFT + SPACE", "Ask Basejump", { panel = "jblasbalg.basejump" })
-- Stop/start listening: releases the microphone, so background TV is not picked up
o.bind("SUPER + ALT + V", "Basejump: listen on/off", "basejump ctl listen-toggle")
```

(`ALT + SPACE` is Omarchy's dictation toggle, so neither of these takes it.)

## Listening

`basejump voice` starts **not listening**: the microphone is closed and nothing
said is transcribed or acted on. Toggle it on when you want to talk:

```bash
basejump ctl listen-toggle     # or SUPER + ALT + V, or the Listen button
```

While it is on the microphone is held open and every utterance is treated as a
command — no wake word. That is why `[gate]` is best left out of
`config.toml`: a gate re-litigates each utterance against a wake phrase the STT
keeps mishearing ("Hey Jump"), and the toggle has already answered the
question of whether you meant to talk.

Turning it off drops the capture stream, which releases the microphone so
dictation, calls and anything else can have it.

## What it does

| Surface | Behaviour |
| :--- | :--- |
| **Bar mark** | a **Linux penguin** — bright with its flippers out while listening, dim with them tucked in when not listening, offline or in standby · **K.I.T.T. scanner** while thinking/acting · urgent `?` when confirmation is pending |
| **Left click** | the card: state, last heard, last answer, Listen / Voice / Standby / Coach toggles, voice picker, Stop, New session, recent actions |
| **Right click** | stop the running turn |
| **Middle click** | the command bar |
| **Command bar** | type a prompt, Enter sends it as a turn (the daemon speaks the answer) |
| **Confirm gate** | when the agent asks for confirmation the card grows Allow / Deny — or say yes/no out loud |
| **Coach mode** | the agent's `annotate` actions are drawn over the desktop as rings, arrows and labels, click-through |

## How it talks to the daemon

`Service.qml` runs one long-lived `basejump ctl watch` and splits its stdout on
newlines; `basejump voice` pushes a status line on every change. The watcher
stays alive across daemon restarts (reporting `{"state":"offline"}` in
between), so the widget holds one process and no polling timer.

Actions are short-lived `basejump ctl <command>` processes — argv arrays, never
a shell string:

```
stop · new-session · listen-on|off|toggle · tts-on|off · standby-on|off
coach-on|off · wake-on|off · confirm-allow|deny · clear-annotations
voice <name> · ask <text> · quit
```

## Tests

```bash
node tests/logic.test.js
```

Covers the widget's own decisions — state to label, state to glyph, the voice
cycle, and rejecting a watch line that is not a status object — without a
compositor or a daemon.

## Renaming

The plugin id is `jblasbalg.basejump` (Omarchy's `<username>.<name>` form). To
ship it under another name, change `id` in `manifest.json`, `moduleName` in
`BarWidget.qml`, the `ShellIpc` target, and the `omarchy bar put` argument.
