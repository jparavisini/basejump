.pragma library

// The bar widget's decisions, kept out of the QML so they can be checked
// without a compositor: which mark a state draws, what it is called, and which
// voice comes next.

function isOnline(state) {
  return state !== "offline"
}

function isBusy(state) {
  return state === "thinking" || state === "acting"
}

function isConfirming(state) {
  return state === "confirm"
}

// `t` is the plugin's translator: the caller passes `strings.t`.
function stateLabel(state, listening, standby, t) {
  if (!isOnline(state)) return t("state.offline")
  if (isConfirming(state)) return t("state.confirm")
  if (!listening && !isBusy(state)) return t("state.muted")
  switch (state) {
  case "idle":
  case "listening":
    return t(standby ? "state.standby" : "state.listening")
  case "thinking":
    return t("state.thinking")
  case "acting":
    return t("state.acting")
  case "paused":
    return t("state.paused")
  default:
    return t("state.idle")
  }
}

// The Linux penguin stays recognizable whether the microphone is on or off.
function glyph(state) {
  return isConfirming(state) ? "󰋗" : "󰌽"
}

function markOpacity(state, standby, listening) {
  return isConfirming(state) || (isOnline(state) && listening && !standby) ? 1 : 0.45
}

// The voice after `current`, wrapping. An unknown current starts at the top
// rather than nowhere.
function nextVoice(voices, current) {
  if (!voices || voices.length === 0) return current
  var index = voices.indexOf(current)
  if (index === -1) return voices[0]
  return voices[(index + 1) % voices.length]
}

// One line of `basejump ctl watch`, or null when it is not a status object.
function parseStatus(line) {
  var parsed
  try {
    parsed = JSON.parse(String(line))
  } catch (e) {
    return null
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null
  return parsed
}
