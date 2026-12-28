import QtQuick
import Quickshell
import Quickshell.Io
import "Model.js" as Model

// Talks to `basejump voice` through `basejump ctl`.
//
// One long-lived `ctl watch` process streams a JSON status line on every change,
// and stays alive across `basejump voice` restarts (it reports {"state":"offline"}
// in between), so the widget needs no polling timer and starts no extra processes
// while idle.
Item {
  id: root

  readonly property string binary: (Quickshell.env("HOME") || "") + "/.local/bin/basejump"

  property string state: "offline"
  property string detail: ""
  property string transcript: ""
  property string answer: ""
  property bool tts: false
  property bool listening: true
  property bool standby: false
  property bool coach: false
  property bool wakeRequired: false
  property string voice: ""
  property var voices: []
  property var recent: []
  property var annotations: []

  readonly property bool online: state !== "offline"
  readonly property bool busy: state === "thinking" || state === "acting"
  readonly property bool confirming: state === "confirm"

  function apply(line) {
    var parsed = Model.parseStatus(line)
    if (parsed === null) return
    state = String(parsed.state || "idle")
    detail = String(parsed.detail || "")
    transcript = String(parsed.transcript || "")
    answer = String(parsed.answer || "")
    tts = parsed.tts === true
    listening = parsed.listening !== false
    standby = parsed.standby === true
    coach = parsed.coach === true
    wakeRequired = parsed.wake_required === true
    voice = String(parsed.voice || "")
    voices = Array.isArray(parsed.voices) ? parsed.voices : []
    recent = Array.isArray(parsed.recent) ? parsed.recent.slice(-6) : []
    annotations = Array.isArray(parsed.annotations) ? parsed.annotations : []
  }

  // Short-lived process per action: no shell, nothing interpolated.
  function send(args) {
    action.command = [root.binary, "ctl"].concat(args)
    action.running = true
  }

  Process {
    id: watch
    command: [root.binary, "ctl", "watch"]
    running: true
    stdout: SplitParser {
      onRead: function(line) {
        root.apply(line)
      }
    }
    onExited: restartTimer.restart()
  }

  Timer {
    id: restartTimer
    interval: 2000
    onTriggered: watch.running = true
  }

  Process {
    id: action
  }
}
