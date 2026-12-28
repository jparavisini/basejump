import QtQuick
import QtQuick.Layouts
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// The Omarchy stand-in for Basejump's macOS menu-bar K.I.T.T. bar: a live state
// mark in the bar, and a card with the toggles, the confirm gate and the recent
// actions.
BarWidget {
  id: root
  moduleName: "jblasbalg.basejump"

  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property color urgent: bar ? bar.urgent : Commons.Color.urgent
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property color dim: Qt.darker(foreground, 1.55)

  property bool popupOpen: false
  property bool commandOpen: false
  property int scanIndex: 0
  property int scanDir: 1

  function close() {
    popupOpen = false
    commandOpen = false
  }

  // The shape a `{ panel = "jblasbalg.basejump" }` hotkey looks for, the same
  // one the clock's calendar exposes so the bar can route to it.
  readonly property bool opened: commandOpen

  function open() {
    openCommand()
  }

  function togglePanel() {
    toggleCommand()
  }

  function openCommand() {
    popupOpen = false
    commandOpen = true
    Qt.callLater(function() {
      var item = commandBar.loadedContent
      if (item && item.promptField) item.promptField.forceActiveFocus()
    })
  }

  function toggleCommand() {
    if (commandOpen) commandOpen = false
    else openCommand()
  }

  // The command bar sends a text turn; the daemon speaks the answer.
  function submitCommand(text) {
    var prompt = String(text || "").trim()
    if (prompt === "") return
    svc.send(["ask", prompt])
    commandOpen = false
    var item = commandBar.loadedContent
    if (item && item.promptField) item.promptField.text = ""
  }

  Service {
    id: svc
  }

  ShellIpc {
    target: "jblasbalg.basejump"
    function open(): void { root.openCommand() }
    function close(): void { root.close() }
    function show(): void { root.openCommand() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggleCommand() }
    function ask(text: string): string { root.submitCommand(text); return "ok" }
  }

  // Coach mode's marks, drawn over the desktop.
  Annotations {
    annotations: svc.annotations
  }

  // Preview hook: `omarchy agent look plugin <dir> --set previewState=thinking`
  // renders a state the daemon is not in right now.
  property string previewState: ""
  property bool previewMuted: false

  readonly property string liveState: previewState !== "" ? previewState : svc.state
  readonly property bool markListening: previewState !== "" ? !previewMuted : svc.listening
  readonly property bool online: Model.isOnline(liveState)
  readonly property bool busy: Model.isBusy(liveState)
  readonly property bool confirming: Model.isConfirming(liveState)

  readonly property string stateLabel: Model.stateLabel(liveState, markListening, svc.standby, function(key) { return strings.t(key) })

  // The bar mark: the scanner while the assistant is working, a glyph otherwise.
  implicitWidth: row.implicitWidth + Style.space(14)
  implicitHeight: barSize

  Row {
    id: row
    anchors.centerIn: parent
    spacing: Style.space(5)

    // The penguin: flippers out while listening, tucked in when not.
    Penguin {
      id: penguin
      anchors.verticalCenter: parent.verticalCenter
      visible: !root.busy && !root.confirming
      width: Style.space(15)
      height: Style.space(15)
      body: root.foreground
      cutout: root.bar ? root.bar.background : Commons.Color.background
      wingsOut: root.markListening && root.online && !svc.standby
      opacity: Model.markOpacity(root.liveState, svc.standby, root.markListening)
    }

    // A pending confirmation keeps its own glyph: it must not be missed.
    Text {
      id: confirmText
      textFormat: Text.PlainText
      anchors.verticalCenter: parent.verticalCenter
      visible: !root.busy && root.confirming
      text: Model.glyph(root.liveState)
      color: root.urgent
      font.family: root.fontFamily
      font.pixelSize: Style.font.body
    }

    // K.I.T.T. scanner: a highlight sweeping back and forth, only while working.
    Row {
      id: scanner
      anchors.verticalCenter: parent.verticalCenter
      visible: root.busy
      spacing: Style.space(2)

      Repeater {
        model: 5
        Rectangle {
          required property int index
          width: Style.space(3)
          height: Style.space(11)
          radius: width / 2
          color: root.foreground
          opacity: root.scanIndex === index ? 1 : 0.22

          Behavior on opacity {
            NumberAnimation {
              duration: Style.duration(90)
            }
          }
        }
      }
    }
  }

  Timer {
    id: scanTimer
    interval: 90
    repeat: true
    running: root.busy && root.visible
    onTriggered: {
      var next = root.scanIndex + root.scanDir
      if (next < 0 || next > 4) {
        root.scanDir = -root.scanDir
        next = root.scanIndex + root.scanDir
      }
      root.scanIndex = next
    }
  }

  MouseArea {
    id: barMark
    anchors.fill: parent
    hoverEnabled: true
    cursorShape: Qt.PointingHandCursor
    acceptedButtons: Qt.LeftButton | Qt.RightButton | Qt.MiddleButton

    onClicked: function(mouse) {
      if (mouse.button === Qt.RightButton) {
        if (root.online) svc.send(["stop"])
      } else if (mouse.button === Qt.MiddleButton) {
        root.toggleCommand()
      } else {
        root.popupOpen = !root.popupOpen
      }
    }
    onEntered: if (root.bar) root.bar.showTooltip(root, "Basejump — " + root.stateLabel)
    onExited: if (root.bar) root.bar.hideTooltip(root)
  }

  // `Opt+Space` on macOS: a keyboard panel that sends a text turn.
  KeyboardPanel {
    id: commandBar
    anchorItem: barMark
    owner: root
    bar: root.bar
    open: root.commandOpen
    focusTarget: commandBar.loadedContent ? commandBar.loadedContent.promptField : null
    contentWidth: commandBar.fittedContentWidth(Style.space(460))
    contentHeight: commandBar.fittedContentHeight(commandBar.loadedContentHeight)

    content: Item {
      id: commandContent
      property alias promptField: promptField
      implicitHeight: commandColumn.implicitHeight
      width: parent ? parent.width : 0

      Column {
        id: commandColumn
        width: parent.width
        spacing: Style.space(8)

        TextField {
          id: promptField
          width: parent.width
          foreground: root.foreground
          placeholderText: strings.t("command.placeholder")
          onAccepted: root.submitCommand(text)
          Keys.onEscapePressed: root.commandOpen = false
        }

        Text {
          textFormat: Text.PlainText
          width: parent.width
          text: svc.online ? strings.t("command.hint") : strings.t("command.offline")
          color: root.dim
          font.family: root.fontFamily
          font.pixelSize: Style.font.caption
          wrapMode: Text.Wrap
        }
      }
    }
  }

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    contentWidth: popup.fittedContentWidth(Style.space(340))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(8)

      Row {
        spacing: Style.space(8)
        width: parent.width

        Text {
          textFormat: Text.PlainText
          text: strings.t("title")
          color: root.foreground
          font.family: root.fontFamily
          font.pixelSize: Style.font.subtitle
          font.bold: true
        }
        Text {
          textFormat: Text.PlainText
          anchors.baseline: parent.children[0].baseline
          text: root.stateLabel
          color: root.confirming ? root.urgent : root.dim
          font.family: root.fontFamily
          font.pixelSize: Style.font.bodySmall
        }
      }

      // Offline: nothing to drive, just say how to start it.
      Text {
        textFormat: Text.PlainText
        visible: !root.online
        width: parent.width
        wrapMode: Text.Wrap
        text: strings.t("offline.hint")
        color: root.dim
        font.family: root.fontFamily
        font.pixelSize: Style.font.bodySmall
      }

      // What it is doing, or what it needs confirmed.
      Text {
        textFormat: Text.PlainText
        visible: svc.detail !== ""
        width: parent.width
        wrapMode: Text.Wrap
        maximumLineCount: 3
        elide: Text.ElideRight
        text: svc.detail
        color: root.foreground
        font.family: root.fontFamily
        font.pixelSize: Style.font.bodySmall
      }

      // The confirm gate, in place of the macOS Confirm card.
      Row {
        visible: root.confirming
        spacing: Style.space(6)

        Button {
          text: strings.t("confirm.allow")
          iconText: "󰗠"
          bordered: true
          foreground: root.foreground
          accent: root.urgent
          onClicked: svc.send(["confirm-allow"])
        }
        Button {
          text: strings.t("confirm.deny")
          iconText: "󰅙"
          bordered: true
          foreground: root.foreground
          onClicked: svc.send(["confirm-deny"])
        }
      }

      Text {
        textFormat: Text.PlainText
        visible: svc.transcript !== ""
        width: parent.width
        elide: Text.ElideRight
        text: strings.t("last.heard").arg(svc.transcript)
        color: root.dim
        font.family: root.fontFamily
        font.pixelSize: Style.font.caption
      }

      Text {
        textFormat: Text.PlainText
        visible: svc.answer !== ""
        width: parent.width
        wrapMode: Text.Wrap
        maximumLineCount: 4
        elide: Text.ElideRight
        text: svc.answer
        color: root.foreground
        font.family: root.fontFamily
        font.pixelSize: Style.font.bodySmall
      }

      // Toggles mirror the macOS menu-bar items.
      Row {
        spacing: Style.space(6)
        visible: root.online

        Button {
          text: strings.t("toggle.listen")
          iconText: svc.listening ? "󰍬" : "󰍭"
          bordered: true
          selected: svc.listening
          foreground: root.foreground
          tooltipText: strings.t("toggle.listen.tooltip")
          onClicked: svc.send(["listen-toggle"])
        }
        Button {
          text: strings.t("toggle.tts")
          iconText: svc.tts ? "󰕾" : "󰖁"
          bordered: true
          selected: svc.tts
          foreground: root.foreground
          onClicked: svc.send([svc.tts ? "tts-off" : "tts-on"])
        }
        Button {
          text: strings.t("toggle.standby")
          iconText: "󰋣"
          bordered: true
          selected: svc.standby
          foreground: root.foreground
          onClicked: svc.send([svc.standby ? "standby-off" : "standby-on"])
        }
        Button {
          text: strings.t("toggle.coach")
          iconText: "󰑴"
          bordered: true
          selected: svc.coach
          foreground: root.foreground
          onClicked: svc.send([svc.coach ? "coach-off" : "coach-on"])
        }
      }

      // Voice picker: click walks the voices the daemon offers, the way the
      // clock walks its date formats.
      Row {
        visible: root.online && svc.voices.length > 0
        spacing: Style.space(6)

        Button {
          text: strings.t("voice.label").arg(svc.voice)
          iconText: "󰕾"
          bordered: true
          foreground: root.foreground
          tooltipText: strings.t("voice.tooltip")
          onClicked: {
            svc.send(["voice", String(Model.nextVoice(svc.voices, svc.voice))])
          }
        }
      }

      Row {
        spacing: Style.space(6)
        visible: root.online

        Button {
          text: strings.t("action.stop")
          iconText: "󰙦"
          bordered: true
          foreground: root.foreground
          onClicked: svc.send(["stop"])
        }
        Button {
          text: strings.t("action.newSession")
          iconText: "󰑐"
          bordered: true
          foreground: root.foreground
          onClicked: svc.send(["new-session"])
        }
      }

      // Recent actions, newest last, the way the macOS menu listed them.
      Column {
        width: parent.width
        spacing: Style.space(2)
        visible: svc.recent.length > 0

        Text {
          textFormat: Text.PlainText
          text: strings.t("recent.title")
          color: root.dim
          font.family: root.fontFamily
          font.pixelSize: Style.font.caption
        }
        Repeater {
          model: svc.recent
          Text {
            required property string modelData
            textFormat: Text.PlainText
            width: parent.width
            elide: Text.ElideRight
            text: "· " + modelData
            color: root.dim
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
          }
        }
      }
    }
  }

  Translations {
    id: strings
    directory: Qt.resolvedUrl("i18n")
  }
}
