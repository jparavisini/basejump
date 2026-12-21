import AppKit
import Foundation

/// Ephemeral Sovereign Nocturnal hybrid command / mid-task steering bar (`Ctrl+Opt+Space`).
/// Auto-dismisses on Return or Esc without disturbing the click-through caption or annotation overlays.
@MainActor
final class CommandBarPanel: NSObject, NSTextFieldDelegate, NSWindowDelegate {
    private let panel: KeyablePanel
    private let accentBar: NSView
    private let modeLabel: NSTextField
    private let inputField: NSTextField
    private var previousApp: NSRunningApplication?
    var assistantName: String = "Basejump"
    var onSubmit: ((String) -> Void)?

    override init() {
        let width: CGFloat = 560
        let height: CGFloat = 70

        let p = KeyablePanel(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        p.isFloatingPanel = true
        p.hidesOnDeactivate = false
        p.level = .statusBar
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        p.backgroundColor = .clear
        p.isOpaque = false
        p.hasShadow = true

        let root = NSView(frame: NSRect(x: 0, y: 0, width: width, height: height))
        root.wantsLayer = true
        root.layer?.backgroundColor = SN.obsidian.withAlphaComponent(0.97).cgColor
        root.layer?.cornerRadius = 4
        root.layer?.borderWidth = 1.0
        root.layer?.borderColor = SN.border.cgColor
        root.layer?.masksToBounds = true

        let accent = NSView(frame: NSRect(x: 0, y: 0, width: 3, height: height))
        accent.wantsLayer = true
        accent.layer?.backgroundColor = SN.cyan.cgColor
        root.addSubview(accent)

        let mode = NSTextField(labelWithString: "BASEJUMP(1)  INPUT")
        mode.font = SN.mono(size: 10.5, weight: .bold)
        mode.textColor = SN.cyan
        mode.frame = NSRect(x: 14, y: height - 22, width: 240, height: 14)
        root.addSubview(mode)

        let hint = NSTextField(labelWithString: "RETURN SEND  ·  ESC CLOSE")
        hint.font = SN.mono(size: 10, weight: .regular)
        hint.textColor = SN.slate
        hint.alignment = .right
        hint.frame = NSRect(x: width - 230, y: height - 22, width: 216, height: 14)
        root.addSubview(hint)

        let divider = NSView(frame: NSRect(x: 14, y: height - 28, width: width - 28, height: 1))
        divider.wantsLayer = true
        divider.layer?.backgroundColor = SN.border.cgColor
        root.addSubview(divider)

        let field = NSTextField(frame: NSRect(x: 14, y: 10, width: width - 28, height: 24))
        field.isBordered = false
        field.isBezeled = false
        field.drawsBackground = false
        field.focusRingType = .none
        field.font = SN.mono(size: 13.5, weight: .regular)
        field.textColor = SN.ash
        field.placeholderAttributedString = NSAttributedString(
            string: "Type a command or paste a URL / instruction…",
            attributes: [
                .font: SN.mono(size: 13.5, weight: .regular),
                .foregroundColor: SN.slate,
            ]
        )
        root.addSubview(field)

        p.contentView = root

        self.panel = p
        self.accentBar = accent
        self.modeLabel = mode
        self.inputField = field
        super.init()
        field.delegate = self
        panel.delegate = self
    }

    var isVisible: Bool {
        panel.isVisible
    }

    func toggle(isSteering: Bool, coachMode: Bool) {
        if panel.isVisible {
            dismiss()
        } else {
            show(isSteering: isSteering, coachMode: coachMode)
        }
    }

    func show(isSteering: Bool, coachMode: Bool) {
        previousApp = NSWorkspace.shared.frontmostApplication

        let upper = assistantName.uppercased()
        if isSteering {
            modeLabel.stringValue = "\(upper)(1)  STEER"
            modeLabel.textColor = SN.amber
            accentBar.layer?.backgroundColor = SN.amber.cgColor
            inputField.placeholderAttributedString = NSAttributedString(
                string: "Steer \(assistantName) mid-flight…",
                attributes: [
                    .font: SN.mono(size: 13.5, weight: .regular),
                    .foregroundColor: SN.slate,
                ]
            )
        } else if coachMode {
            modeLabel.stringValue = "\(upper)(1)  COACH"
            modeLabel.textColor = SN.amber
            accentBar.layer?.backgroundColor = SN.amber.cgColor
            inputField.placeholderAttributedString = NSAttributedString(
                string: "Ask \(assistantName) to point it out (annotate-only)…",
                attributes: [
                    .font: SN.mono(size: 13.5, weight: .regular),
                    .foregroundColor: SN.slate,
                ]
            )
        } else {
            modeLabel.stringValue = "\(upper)(1)  INPUT"
            modeLabel.textColor = SN.cyan
            accentBar.layer?.backgroundColor = SN.cyan.cgColor
            inputField.placeholderAttributedString = NSAttributedString(
                string: "Talk to \(assistantName) or paste a URL / instruction…",
                attributes: [
                    .font: SN.mono(size: 13.5, weight: .regular),
                    .foregroundColor: SN.slate,
                ]
            )
        }

        let screenFrame = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let x = max(screenFrame.minX + 8, min(screenFrame.maxX - panel.frame.width - 8, screenFrame.midX - panel.frame.width / 2))
        let y = max(screenFrame.minY + 8, min(screenFrame.maxY - panel.frame.height - 8, screenFrame.maxY - 56 - panel.frame.height))
        panel.setFrameOrigin(NSPoint(x: x, y: y))

        inputField.stringValue = ""
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
        panel.makeFirstResponder(inputField)
    }

    func dismiss(restorePreviousApp: Bool = true) {
        let prev = previousApp
        previousApp = nil
        panel.orderOut(nil)
        if restorePreviousApp,
           let prev,
           prev.processIdentifier != ProcessInfo.processInfo.processIdentifier
        {
            prev.activate()
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        if panel.isVisible {
            panel.orderOut(nil)
        }
        previousApp = nil
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)) {
            let text = inputField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            dismiss()
            if !text.isEmpty {
                onSubmit?(text)
            }
            return true
        }
        if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
            dismiss()
            return true
        }
        return false
    }
}

private final class KeyablePanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
}
