import AppKit
import CoreGraphics
import Foundation
import os

enum MouseSpeed: String, CaseIterable, Sendable {
    case slow
    case normal
    case fast

    var label: String {
        switch self {
        case .slow: return "Slow (300 ms — easiest to steer)"
        case .normal: return "Normal (160 ms)"
        case .fast: return "Fast (65 ms)"
        }
    }

    var glideDurationSeconds: Double {
        switch self {
        case .slow: return 0.30
        case .normal: return 0.16
        case .fast: return 0.065
        }
    }

    var glideSteps: Int {
        switch self {
        case .slow: return 24
        case .normal: return 14
        case .fast: return 6
        }
    }
}

struct ActionPayload: Decodable {
    let type: String
    let x: Double?
    let y: Double?
    let x1: Double?
    let y1: Double?
    let x2: Double?
    let y2: Double?
    let button: String?
    let count: Int?
    let dx: Int32?
    let dy: Int32?
    let text: String?
    let combo: String?
    let name: String?
    let width: Double?
    let height: Double?
    let label: String?
    let shape: String?
    let to_x: Double?
    let to_y: Double?
}

enum InputError: LocalizedError {
    case aborted
    case takeover
    case invalidAction(String)
    case cgEventFailed(String)

    var errorDescription: String? {
        switch self {
        case .aborted: return "Aborted by user"
        case .takeover: return "Paused for user manual takeover"
        case .invalidAction(let msg): return "Invalid action: \(msg)"
        case .cgEventFailed(let msg): return "CGEvent failed: \(msg)"
        }
    }
}

/// Real input executor via CGEventPost with smooth configurable cursor glide.
/// Every emitted event is tagged with `KillSwitch.syntheticEventTag` so the kill switch
/// ignores our own synthetic input while yielding cleanly (Soft Takeover) on real user touch.
enum InputExecutor {
    private static let speedLock = OSAllocatedUnfairLock(initialState: loadInitialMouseSpeed())

    private static func loadInitialMouseSpeed() -> MouseSpeed {
        if let raw = UserDefaults.standard.string(forKey: "basejump.mouseSpeed"),
           let parsed = MouseSpeed(rawValue: raw)
        {
            return parsed
        }
        return .normal
    }

    static var mouseSpeed: MouseSpeed {
        get { speedLock.withLock { $0 } }
        set {
            speedLock.withLock { $0 = newValue }
            UserDefaults.standard.set(newValue.rawValue, forKey: "basejump.mouseSpeed")
        }
    }

    static func execute(_ action: ActionPayload, killSwitch: KillSwitch) throws {
        if killSwitch.isAborted { throw InputError.aborted }
        if killSwitch.isTakeoverPaused { throw InputError.takeover }

        switch action.type {
        case "click":
            guard let x = action.x, let y = action.y else {
                throw InputError.invalidAction("click missing x/y")
            }
            let pt = CGPoint(x: x, y: y)
            let btn = action.button ?? "left"
            let count = max(1, min(3, action.count ?? 1))
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.flashClickReticle(quartzPoint: pt) }
            }
            try performClick(at: pt, button: btn, count: count, killSwitch: killSwitch)

        case "drag":
            guard let x1 = action.x1, let y1 = action.y1, let x2 = action.x2, let y2 = action.y2 else {
                throw InputError.invalidAction("drag missing coordinates")
            }
            let p1 = CGPoint(x: x1, y: y1)
            let p2 = CGPoint(x: x2, y: y2)
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.flashClickReticle(quartzPoint: p1) }
            }
            try performDrag(from: p1, to: p2, killSwitch: killSwitch)

        case "scroll":
            guard let x = action.x, let y = action.y else {
                throw InputError.invalidAction("scroll missing x/y")
            }
            let dx = action.dx ?? 0
            let dy = action.dy ?? 0
            let pt = CGPoint(x: x, y: y)
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.flashClickReticle(quartzPoint: pt) }
            }
            try postMove(to: pt, killSwitch: killSwitch)
            guard let ev = CGEvent(
                scrollWheelEvent2Source: nil,
                units: .line,
                wheelCount: 2,
                wheel1: dy,
                wheel2: dx,
                wheel3: 0
            ) else {
                throw InputError.cgEventFailed("scrollWheelEvent2Source returned nil")
            }
            try postTagged(ev, killSwitch: killSwitch)

        case "type_text":
            guard let text = action.text else {
                throw InputError.invalidAction("type_text missing text")
            }
            try performTypeText(text, killSwitch: killSwitch)

        case "press_key":
            guard let combo = action.combo else {
                throw InputError.invalidAction("press_key missing combo")
            }
            try performKeyCombo(combo, killSwitch: killSwitch)

        case "open_app":
            guard let name = action.name else {
                throw InputError.invalidAction("open_app missing name")
            }
            try runOpenApp(name)

        case "annotate":
            guard let x = action.x, let y = action.y else {
                throw InputError.invalidAction("annotate missing x/y")
            }
            let w = action.width
            let h = action.height
            let lbl = action.label ?? ""
            let shape = action.shape ?? "box"
            let toX = action.to_x
            let toY = action.to_y
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    AnnotationOverlay.shared.addAnnotation(
                        quartzX: x,
                        quartzY: y,
                        width: w,
                        height: h,
                        label: lbl,
                        shape: shape,
                        toQuartzX: toX,
                        toQuartzY: toY
                    )
                }
            }

        case "clear_annotations":
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.clearAll() }
            }

        default:
            throw InputError.invalidAction("unknown action type '\(action.type)'")
        }
    }

    private static func runOpenApp(_ name: String) throws {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
        proc.arguments = ["-a", name]
        proc.standardOutput = FileHandle.nullDevice
        let errPipe = Pipe()
        proc.standardError = errPipe

        let done = DispatchSemaphore(value: 0)
        proc.terminationHandler = { _ in done.signal() }

        try proc.run()
        if done.wait(timeout: .now() + 10.0) == .timedOut {
            proc.terminate()
            throw InputError.invalidAction("open -a '\(name)' timed out")
        }
        if proc.terminationStatus != 0 {
            let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
            let errText = String(data: errData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let suffix = errText.isEmpty ? "" : ": \(errText)"
            throw InputError.invalidAction("open -a '\(name)' exited with \(proc.terminationStatus)\(suffix)")
        }
    }

    private static func postTagged(_ event: CGEvent, killSwitch: KillSwitch) throws {
        if killSwitch.isAborted { throw InputError.aborted }
        if killSwitch.isTakeoverPaused { throw InputError.takeover }
        event.setIntegerValueField(.eventSourceUserData, value: KillSwitch.syntheticEventTag)
        event.post(tap: .cghidEventTap)
    }

    /// Unconditionally posts a tagged release event (mouse-up / key-up / modifier-up) even after
    /// abort or soft takeover so macOS never gets stuck with a held button or modifier key.
    private static func postCleanupEvent(_ event: CGEvent) {
        event.setIntegerValueField(.eventSourceUserData, value: KillSwitch.syntheticEventTag)
        event.post(tap: .cghidEventTap)
    }

    /// Smooth ease-out cubic cursor glide with live Sovereign Nocturnal agent reticle.
    /// Checks killSwitch + soft takeover on every frame so touching the mouse mid-glide
    /// halts BEFORE any click lands.
    private static func postMove(to target: CGPoint, killSwitch: KillSwitch) throws {
        let start = CGEvent(source: nil)?.location ?? target
        let dist = hypot(target.x - start.x, target.y - start.y)

        defer {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.hideAgentCursor() }
            }
        }

        if dist < 14 {
            try emitMove(to: target, killSwitch: killSwitch)
            usleep(10_000)
            return
        }

        let speed = mouseSpeed
        let steps = speed.glideSteps
        let stepDelayUs = useconds_t((speed.glideDurationSeconds / Double(steps)) * 1_000_000)

        for i in 1...steps {
            if killSwitch.isAborted { throw InputError.aborted }
            if killSwitch.isTakeoverPaused { throw InputError.takeover }
            let t = Double(i) / Double(steps)
            // Ease-out cubic for natural deceleration onto target
            let eased = 1.0 - pow(1.0 - t, 3.0)
            let cur = CGPoint(
                x: start.x + (target.x - start.x) * eased,
                y: start.y + (target.y - start.y) * eased
            )
            DispatchQueue.main.async {
                MainActor.assumeIsolated { AnnotationOverlay.shared.updateAgentCursor(quartzPoint: cur) }
            }
            try emitMove(to: cur, killSwitch: killSwitch)
            usleep(stepDelayUs)
        }
    }

    private static func emitMove(to pt: CGPoint, killSwitch: KillSwitch) throws {
        killSwitch.recordSyntheticCursor(pt)
        guard let move = CGEvent(
            mouseEventSource: nil,
            mouseType: .mouseMoved,
            mouseCursorPosition: pt,
            mouseButton: .left
        ) else {
            throw InputError.cgEventFailed("mouseMoved returned nil")
        }
        try postTagged(move, killSwitch: killSwitch)
    }

    static func performClick(
        at pt: CGPoint,
        button: String,
        count: Int,
        killSwitch: KillSwitch
    ) throws {
        let (downType, upType, cgBtn): (CGEventType, CGEventType, CGMouseButton) = switch button {
        case "right": (.rightMouseDown, .rightMouseUp, .right)
        case "middle": (.otherMouseDown, .otherMouseUp, .center)
        default: (.leftMouseDown, .leftMouseUp, .left)
        }

        try postMove(to: pt, killSwitch: killSwitch)

        for i in 1...count {
            killSwitch.recordSyntheticCursor(pt)
            guard let down = CGEvent(
                mouseEventSource: nil,
                mouseType: downType,
                mouseCursorPosition: pt,
                mouseButton: cgBtn
            ),
            let up = CGEvent(
                mouseEventSource: nil,
                mouseType: upType,
                mouseCursorPosition: pt,
                mouseButton: cgBtn
            ) else {
                throw InputError.cgEventFailed("mouse click event returned nil")
            }
            down.setIntegerValueField(.mouseEventClickState, value: Int64(i))
            up.setIntegerValueField(.mouseEventClickState, value: Int64(i))
            try postTagged(down, killSwitch: killSwitch)
            var needsRelease = true
            defer {
                if needsRelease {
                    postCleanupEvent(up)
                }
            }
            usleep(18_000)
            try postTagged(up, killSwitch: killSwitch)
            needsRelease = false
            if i < count {
                usleep(45_000)
            }
        }
    }

    private static func performDrag(from start: CGPoint, to end: CGPoint, killSwitch: KillSwitch) throws {
        try postMove(to: start, killSwitch: killSwitch)
        killSwitch.recordSyntheticCursor(start)
        guard let down = CGEvent(
            mouseEventSource: nil,
            mouseType: .leftMouseDown,
            mouseCursorPosition: start,
            mouseButton: .left
        ) else {
            throw InputError.cgEventFailed("drag mouseDown returned nil")
        }
        try postTagged(down, killSwitch: killSwitch)
        var isButtonDown = true
        var lastPoint = start
        defer {
            if isButtonDown,
               let releaseUp = CGEvent(
                   mouseEventSource: nil,
                   mouseType: .leftMouseUp,
                   mouseCursorPosition: lastPoint,
                   mouseButton: .left
               )
            {
                postCleanupEvent(releaseUp)
            }
        }
        usleep(20_000)

        let steps = 12
        for s in 1...steps {
            let t = Double(s) / Double(steps)
            let cur = CGPoint(
                x: start.x + (end.x - start.x) * t,
                y: start.y + (end.y - start.y) * t
            )
            killSwitch.recordSyntheticCursor(cur)
            guard let drag = CGEvent(
                mouseEventSource: nil,
                mouseType: .leftMouseDragged,
                mouseCursorPosition: cur,
                mouseButton: .left
            ) else {
                throw InputError.cgEventFailed("drag mouseDragged returned nil")
            }
            try postTagged(drag, killSwitch: killSwitch)
            lastPoint = cur
            usleep(10_000)
        }

        killSwitch.recordSyntheticCursor(end)
        guard let up = CGEvent(
            mouseEventSource: nil,
            mouseType: .leftMouseUp,
            mouseCursorPosition: end,
            mouseButton: .left
        ) else {
            throw InputError.cgEventFailed("drag mouseUp returned nil")
        }
        try postTagged(up, killSwitch: killSwitch)
        isButtonDown = false
    }

    private static func performTypeText(_ text: String, killSwitch: KillSwitch) throws {
        // Send UTF-16 chunks via CGEvent.keyboardSetUnicodeString for layout-independent typing,
        // splitting on Character boundaries (and UnicodeScalar boundaries for >20-unit clusters)
        // so emoji surrogate pairs are never torn across events.
        let maxChunkUnits = 16
        let maxCgEventUnits = 20
        var chunk: [UniChar] = []
        chunk.reserveCapacity(maxChunkUnits)

        func flushChunk() throws {
            guard !chunk.isEmpty else { return }
            var slice = chunk
            chunk.removeAll(keepingCapacity: true)
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false)
            else {
                throw InputError.cgEventFailed("keyboard event returned nil")
            }
            down.keyboardSetUnicodeString(stringLength: slice.count, unicodeString: &slice)
            up.keyboardSetUnicodeString(stringLength: slice.count, unicodeString: &slice)
            try postTagged(down, killSwitch: killSwitch)
            var needsRelease = true
            defer {
                if needsRelease {
                    postCleanupEvent(up)
                }
            }
            usleep(8_000)
            try postTagged(up, killSwitch: killSwitch)
            needsRelease = false
            usleep(8_000)
        }

        for ch in text {
            let charUnits = Array(ch.utf16)
            if charUnits.count <= maxCgEventUnits {
                if !chunk.isEmpty && chunk.count + charUnits.count > maxChunkUnits {
                    try flushChunk()
                }
                chunk.append(contentsOf: charUnits)
                if chunk.count >= maxChunkUnits {
                    try flushChunk()
                }
            } else {
                // Pathological grapheme cluster >20 UTF-16 units: split on scalar boundaries
                // (never splits a surrogate pair, since each scalar is at most 2 UTF-16 units).
                for scalar in ch.unicodeScalars {
                    let scalarUnits = Array(scalar.utf16)
                    if !chunk.isEmpty && chunk.count + scalarUnits.count > maxChunkUnits {
                        try flushChunk()
                    }
                    chunk.append(contentsOf: scalarUnits)
                    if chunk.count >= maxChunkUnits {
                        try flushChunk()
                    }
                }
            }
        }
        try flushChunk()
    }

    private static func performKeyCombo(_ combo: String, killSwitch: KillSwitch) throws {
        let parts = combo
            .split(separator: "+")
            .map { $0.trimmingCharacters(in: .whitespaces).lowercased() }
            .filter { !$0.isEmpty }
        guard let keyName = parts.last else {
            throw InputError.invalidAction("empty key combo")
        }

        var flags: CGEventFlags = []
        var modKeyCodes: [CGKeyCode] = []
        for mod in parts.dropLast() {
            switch mod {
            case "cmd", "command", "meta", "super":
                flags.insert(.maskCommand)
                modKeyCodes.append(55) // kVK_Command
            case "ctrl", "control":
                flags.insert(.maskControl)
                modKeyCodes.append(59) // kVK_Control
            case "alt", "opt", "option":
                flags.insert(.maskAlternate)
                modKeyCodes.append(58) // kVK_Option
            case "shift":
                flags.insert(.maskShift)
                modKeyCodes.append(56) // kVK_Shift
            default:
                throw InputError.invalidAction("unknown modifier '\(mod)'")
            }
        }

        guard let keyCode = keyCodeForName(keyName) else {
            throw InputError.invalidAction("unsupported key '\(keyName)'")
        }

        // Emit modifier key-down events first so macOS & tiling WM global shortcuts observe real modifier state.
        // Always release pressed modifiers in `defer` so an abort/takeover mid-combo never leaves a modifier stuck.
        var activeFlags: CGEventFlags = []
        var pressedMods: [CGKeyCode] = []
        defer {
            for modCode in pressedMods.reversed() {
                activeFlags.remove(flagForModifierKeyCode(modCode))
                if let modUp = CGEvent(keyboardEventSource: nil, virtualKey: modCode, keyDown: false) {
                    modUp.type = .flagsChanged
                    modUp.flags = activeFlags
                    postCleanupEvent(modUp)
                }
            }
        }

        for modCode in modKeyCodes {
            let nextFlags = activeFlags.union(flagForModifierKeyCode(modCode))
            if let modDown = CGEvent(keyboardEventSource: nil, virtualKey: modCode, keyDown: true) {
                modDown.type = .flagsChanged
                modDown.flags = nextFlags
                try postTagged(modDown, killSwitch: killSwitch)
                activeFlags = nextFlags
                pressedMods.append(modCode)
                usleep(8_000)
            }
        }

        guard let down = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: true),
              let up = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: false)
        else {
            throw InputError.cgEventFailed("keyboard combo event returned nil")
        }
        down.flags = flags
        up.flags = flags
        try postTagged(down, killSwitch: killSwitch)
        var needsKeyRelease = true
        defer {
            if needsKeyRelease {
                postCleanupEvent(up)
            }
        }
        usleep(20_000)
        try postTagged(up, killSwitch: killSwitch)
        needsKeyRelease = false

        // Release modifiers cleanly in reverse order with small inter-event spacing.
        while let modCode = pressedMods.popLast() {
            activeFlags.remove(flagForModifierKeyCode(modCode))
            usleep(8_000)
            if let modUp = CGEvent(keyboardEventSource: nil, virtualKey: modCode, keyDown: false) {
                modUp.type = .flagsChanged
                modUp.flags = activeFlags
                postCleanupEvent(modUp)
            }
        }
    }

    private static func flagForModifierKeyCode(_ code: CGKeyCode) -> CGEventFlags {
        switch code {
        case 55: return .maskCommand
        case 59: return .maskControl
        case 58: return .maskAlternate
        case 56: return .maskShift
        default: return []
        }
    }

    private static func keyCodeForName(_ name: String) -> CGKeyCode? {
        let table: [String: CGKeyCode] = [
            "a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7, "c": 8, "v": 9,
            "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16, "t": 17,
            "1": 18, "2": 19, "3": 20, "4": 21, "6": 22, "5": 23, "=": 24, "9": 25, "7": 26,
            "-": 27, "8": 28, "0": 29, "]": 30, "o": 31, "u": 32, "[": 33, "i": 34, "p": 35,
            "return": 36, "enter": 36, "l": 37, "j": 38, "'": 39, "k": 40, ";": 41, "\\": 42,
            ",": 43, "/": 44, "n": 45, "m": 46, ".": 47, "tab": 48, "space": 49, "`": 50,
            "backspace": 51, "delete": 51, "escape": 53, "esc": 53,
            "forwarddelete": 117, "home": 115, "end": 119, "pageup": 116, "pagedown": 121,
            "left": 123, "right": 124, "down": 125, "up": 126,
            "f1": 122, "f2": 120, "f3": 99, "f4": 118, "f5": 96, "f6": 97,
            "f7": 98, "f8": 100, "f9": 101, "f10": 109, "f11": 103, "f12": 111,
        ]
        return table[name]
    }
}
