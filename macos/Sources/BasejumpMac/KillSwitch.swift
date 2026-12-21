import AppKit
@preconcurrency import ApplicationServices
@preconcurrency import CoreFoundation
import CoreGraphics
import Darwin
import Foundation
import os

private func killSwitchMonotonicSeconds() -> TimeInterval {
    Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1_000_000_000.0
}

private struct SendableMachPort: @unchecked Sendable {
    let port: CFMachPort
}

/// OS-level atomic kill switch, soft-takeover detector, global hotkey tap, and Return/Esc
/// confirm interceptor running on a dedicated CGEventTap thread.
/// - `Esc Esc` (within 450 ms): always hard-aborts immediately.
/// - Untagged user mouse/keyboard input while `guiActuating == true`: triggers **Soft Takeover**
///   (resumable pause that auto-resumes after 2.5 s of user stillness, or immediately on voice/Return).
/// - While `confirmWaiting == true`: intercepts `Return` (allow) and `Esc` (deny).
/// - `Ctrl+Opt+V`: toggles hands-free voice listening.
/// - `Ctrl+Opt+Space`: toggles the ephemeral Sovereign Nocturnal hybrid command/steer bar.
/// - `Ctrl+Opt+R`: replays the last caption response.
/// - Automatically re-enables or recreates its `CGEventTap` on timeout, macOS wake, screen wake,
///   or session unlock without leaking Mach ports or deadlocking the tap thread.
final class KillSwitch: @unchecked Sendable {
    static let syntheticEventTag: Int64 = 0x424A_554D_50 // "BJUMP"

    private struct State {
        var aborted: Bool = false
        var takeoverPaused: Bool = false
        var lastTakeoverInputTime: TimeInterval = 0
        var lastSyntheticPoint: CGPoint = .zero
        var lastSyntheticTime: TimeInterval = 0
        var guiActuating: Bool = false
        var confirmWaiting: Bool = false
        var lastEscTime: TimeInterval = 0
        var reason: String = ""
        var activePort: SendableMachPort?
        var onToggleVoice: (@Sendable () -> Void)?
        var onSummonCommandBar: (@Sendable () -> Void)?
        var onReplayLast: (@Sendable () -> Void)?
        var onSingleEsc: (@Sendable () -> Void)?
        var onConfirmKey: (@Sendable (Bool) -> Void)?
        var onAbort: (@Sendable () -> Void)?
    }

    private final class RunLoopBox: @unchecked Sendable {
        private let lock = NSLock()
        private var _rl: CFRunLoop?
        private var _cancelled: Bool = false

        func setRunLoopIfNotCancelled(_ rl: CFRunLoop) -> Bool {
            lock.lock()
            defer { lock.unlock() }
            if _cancelled { return false }
            _rl = rl
            return true
        }

        func cancelAndTakeRunLoop() -> CFRunLoop? {
            lock.lock()
            defer { lock.unlock() }
            _cancelled = true
            let cur = _rl
            _rl = nil
            return cur
        }
    }

    private let state = OSAllocatedUnfairLock(initialState: State())
    private let lifecycleQueue = DispatchQueue(label: "basejump.killswitch.lifecycle", qos: .userInitiated)
    private static let lifecycleQueueKey = DispatchSpecificKey<UInt8>()

    // Owned exclusively by `lifecycleQueue`.
    private var wantsStarted: Bool = false
    private var tapThread: Thread?
    private var tapRunLoopBox: RunLoopBox?
    private var tapExitSema: DispatchSemaphore?
    private var tapSource: CFRunLoopSource?
    private var machPort: CFMachPort?
    private var wakeWorkItem: DispatchWorkItem?
    private var workspaceObservers: [NSObjectProtocol] = []

    init() {
        lifecycleQueue.setSpecific(key: Self.lifecycleQueueKey, value: 1)
    }

    var onToggleVoice: (@Sendable () -> Void)? {
        get { state.withLock { $0.onToggleVoice } }
        set { state.withLock { $0.onToggleVoice = newValue } }
    }

    var onSummonCommandBar: (@Sendable () -> Void)? {
        get { state.withLock { $0.onSummonCommandBar } }
        set { state.withLock { $0.onSummonCommandBar = newValue } }
    }

    var onReplayLast: (@Sendable () -> Void)? {
        get { state.withLock { $0.onReplayLast } }
        set { state.withLock { $0.onReplayLast = newValue } }
    }

    var onSingleEsc: (@Sendable () -> Void)? {
        get { state.withLock { $0.onSingleEsc } }
        set { state.withLock { $0.onSingleEsc = newValue } }
    }

    var onConfirmKey: (@Sendable (Bool) -> Void)? {
        get { state.withLock { $0.onConfirmKey } }
        set { state.withLock { $0.onConfirmKey = newValue } }
    }

    var onAbort: (@Sendable () -> Void)? {
        get { state.withLock { $0.onAbort } }
        set { state.withLock { $0.onAbort = newValue } }
    }

    deinit {
        let cleanup = {
            self.wantsStarted = false
            self.wakeWorkItem?.cancel()
            self.wakeWorkItem = nil
            self.removeWorkspaceObserversLocked()
            self.teardownTapLocked()
        }
        if DispatchQueue.getSpecific(key: Self.lifecycleQueueKey) != nil {
            cleanup()
        } else {
            lifecycleQueue.sync(execute: cleanup)
        }
    }

    var isAborted: Bool {
        state.withLock { $0.aborted }
    }

    var abortReason: String {
        state.withLock { $0.reason }
    }

    /// True while user holds manual control after touching mouse/keyboard during actuation.
    /// Auto-releases after 2.5 s of stillness so Basejump seamlessly resumes where you left off.
    var isTakeoverPaused: Bool {
        let now = killSwitchMonotonicSeconds()
        return state.withLock { s in
            guard s.takeoverPaused else { return false }
            if (now - s.lastTakeoverInputTime) >= 2.5 {
                s.takeoverPaused = false
                return false
            }
            return true
        }
    }

    func setGuiActuating(_ actuating: Bool) {
        state.withLock { $0.guiActuating = actuating }
    }

    func recordSyntheticCursor(_ pt: CGPoint) {
        let now = killSwitchMonotonicSeconds()
        state.withLock {
            $0.lastSyntheticPoint = pt
            $0.lastSyntheticTime = now
        }
    }

    func setConfirmWaiting(_ waiting: Bool) {
        state.withLock { $0.confirmWaiting = waiting }
    }

    func clearAbort() {
        state.withLock {
            $0.aborted = false
            $0.takeoverPaused = false
            $0.reason = ""
            $0.lastEscTime = 0
        }
    }

    func clearTakeover() {
        state.withLock {
            $0.takeoverPaused = false
        }
    }

    func triggerTakeover(reason: String) {
        let now = killSwitchMonotonicSeconds()
        let first = state.withLock { s -> Bool in
            let was = s.takeoverPaused
            s.takeoverPaused = true
            s.lastTakeoverInputTime = now
            return !was
        }
        if first {
            fputs("\n[basejump] SOFT TAKEOVER: \(reason)\n", stderr)
        }
    }

    func triggerAbort(reason: String) {
        let (shouldLog, abortCb) = state.withLock { s -> (Bool, (@Sendable () -> Void)?) in
            if s.aborted { return (false, s.onAbort) }
            s.aborted = true
            s.takeoverPaused = false
            s.reason = reason
            return (true, s.onAbort)
        }
        if shouldLog {
            fputs("\n[basejump] KILL SWITCH: \(reason)\n", stderr)
        }
        abortCb?()
    }

    @discardableResult
    func start() -> Bool {
        lifecycleQueue.sync {
            wantsStarted = true
            installWorkspaceObserversLocked()
            return ensureTapHealthyLocked()
        }
    }

    /// Asynchronously verifies the event tap is valid & enabled, recreating it if macOS
    /// invalidated it across sleep/wake or if Accessibility permission was just granted.
    func ensureHealthy() {
        lifecycleQueue.async { [weak self] in
            guard let self, self.wantsStarted else { return }
            _ = self.ensureTapHealthyLocked()
        }
    }

    func stop() {
        lifecycleQueue.sync {
            wantsStarted = false
            wakeWorkItem?.cancel()
            wakeWorkItem = nil
            removeWorkspaceObserversLocked()
            teardownTapLocked()
        }
    }

    // MARK: - Tap Lifecycle (all methods below run on `lifecycleQueue`)

    private func installWorkspaceObserversLocked() {
        guard workspaceObservers.isEmpty else { return }
        let ws = NSWorkspace.shared.notificationCenter
        let names: [Notification.Name] = [
            NSWorkspace.didWakeNotification,
            NSWorkspace.screensDidWakeNotification,
            NSWorkspace.sessionDidBecomeActiveNotification,
        ]
        workspaceObservers = names.map { name in
            ws.addObserver(forName: name, object: nil, queue: nil) { [weak self] _ in
                self?.scheduleHealthCheck(delay: 0.55)
            }
        }
    }

    private func removeWorkspaceObserversLocked() {
        for obs in workspaceObservers {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
        }
        workspaceObservers.removeAll()
    }

    private func scheduleHealthCheck(delay: TimeInterval) {
        lifecycleQueue.async { [weak self] in
            guard let self, self.wantsStarted else { return }
            self.wakeWorkItem?.cancel()
            let item = DispatchWorkItem { [weak self] in
                guard let self, self.wantsStarted else { return }
                _ = self.ensureTapHealthyLocked()
            }
            self.wakeWorkItem = item
            self.lifecycleQueue.asyncAfter(deadline: .now() + delay, execute: item)
        }
    }

    @discardableResult
    private func ensureTapHealthyLocked() -> Bool {
        if let port = machPort, CFMachPortIsValid(port) {
            if !CGEvent.tapIsEnabled(tap: port) {
                CGEvent.tapEnable(tap: port, enable: true)
            }
            if CGEvent.tapIsEnabled(tap: port) {
                return true
            }
            fputs("[killswitch] CGEventTap stayed disabled — recreating tap\n", stderr)
            teardownTapLocked()
        } else if machPort != nil {
            fputs("[killswitch] CGEventTap Mach port invalidated — recreating tap\n", stderr)
            teardownTapLocked()
        }

        return createTapLocked()
    }

    private func createTapLocked() -> Bool {
        let mask: CGEventMask =
            (1 << CGEventType.keyDown.rawValue)
            | (1 << CGEventType.leftMouseDown.rawValue)
            | (1 << CGEventType.rightMouseDown.rawValue)
            | (1 << CGEventType.otherMouseDown.rawValue)
            | (1 << CGEventType.mouseMoved.rawValue)

        let refcon = Unmanaged.passUnretained(self).toOpaque()
        guard let tap = CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .defaultTap,
            eventsOfInterest: mask,
            callback: { _, type, event, userInfo -> Unmanaged<CGEvent>? in
                guard let userInfo else { return Unmanaged.passUnretained(event) }
                let ks = Unmanaged<KillSwitch>.fromOpaque(userInfo).takeUnretainedValue()
                let swallow = ks.handleEvent(type: type, event: event)
                return swallow ? nil : Unmanaged.passUnretained(event)
            },
            userInfo: refcon
        ) else {
            return false
        }

        guard let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0) else {
            CFMachPortInvalidate(tap)
            return false
        }

        self.machPort = tap
        self.tapSource = source
        state.withLock { $0.activePort = SendableMachPort(port: tap) }

        let ready = DispatchSemaphore(value: 0)
        let exitSema = DispatchSemaphore(value: 0)
        let rlBox = RunLoopBox()
        self.tapRunLoopBox = rlBox
        self.tapExitSema = exitSema

        nonisolated(unsafe) let tapRef = tap
        nonisolated(unsafe) let sourceRef = source

        let thread = Thread {
            defer { exitSema.signal() }
            let rl = CFRunLoopGetCurrent()
            guard let rl, rlBox.setRunLoopIfNotCancelled(rl) else {
                ready.signal()
                return
            }
            CFRunLoopAddSource(rl, sourceRef, .commonModes)
            CGEvent.tapEnable(tap: tapRef, enable: true)
            ready.signal()
            CFRunLoopRun()
            CFRunLoopRemoveSource(rl, sourceRef, .commonModes)
        }
        thread.name = "basejump.killswitch"
        thread.start()
        self.tapThread = thread
        _ = ready.wait(timeout: .now() + 1.0)
        return true
    }

    private func teardownTapLocked() {
        state.withLock { $0.activePort = nil }

        if let port = machPort {
            CGEvent.tapEnable(tap: port, enable: false)
            CFMachPortInvalidate(port)
            machPort = nil
        }
        if let rl = tapRunLoopBox?.cancelAndTakeRunLoop() {
            if let src = tapSource {
                CFRunLoopRemoveSource(rl, src, .commonModes)
            }
            CFRunLoopStop(rl)
            CFRunLoopWakeUp(rl)
        }
        if let exitSema = tapExitSema {
            _ = exitSema.wait(timeout: .now() + 1.0)
            tapExitSema = nil
        }
        tapRunLoopBox = nil
        tapSource = nil
        tapThread = nil
    }

    // MARK: - Event Callback (runs on `basejump.killswitch` thread — MUST NEVER BLOCK)

    /// Returns true if the event should be swallowed (only for Return/Esc during Confirm or hotkeys).
    private func handleEvent(type: CGEventType, event: CGEvent) -> Bool {
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            let active = state.withLock { $0.activePort }
            if let port = active?.port, CFMachPortIsValid(port) {
                CGEvent.tapEnable(tap: port, enable: true)
                if !CGEvent.tapIsEnabled(tap: port) {
                    scheduleHealthCheck(delay: 0.15)
                }
            } else {
                scheduleHealthCheck(delay: 0.15)
            }
            return false
        }

        if event.getIntegerValueField(.eventSourceUserData) == Self.syntheticEventTag {
            return false
        }

        if type == .keyDown {
            let keyCode = event.getIntegerValueField(.keyboardEventKeycode)
            let flags = event.flags

            // Intercept plain Return (36 / 76 numpad) and Esc (53) while Sovereign Nocturnal Confirm card is open.
            // Esc still tracks `lastEscTime` so `Esc Esc` hard-aborts cleanly even during Confirm.
            let hasBlockingConfirmModifiers = flags.contains(.maskCommand)
                || flags.contains(.maskControl)
                || flags.contains(.maskAlternate)
            let confirmNow = killSwitchMonotonicSeconds()
            let confirmAction: (cb: (@Sendable (Bool) -> Void), allow: Bool, doubleEsc: Bool)? = state.withLock { s in
                guard s.confirmWaiting else { return nil }
                if (keyCode == 36 || keyCode == 76) && !hasBlockingConfirmModifiers {
                    s.confirmWaiting = false
                    if let cb = s.onConfirmKey {
                        return (cb, true, false)
                    }
                    return nil
                }
                if keyCode == 53 {
                    s.confirmWaiting = false
                    let hit = s.lastEscTime > 0 && (confirmNow - s.lastEscTime) <= 0.45
                    s.lastEscTime = hit ? 0 : confirmNow
                    if let cb = s.onConfirmKey {
                        return (cb, false, hit)
                    }
                    return ({ _ in }, false, hit)
                }
                return nil
            }
            if let act = confirmAction {
                act.cb(act.allow)
                if act.doubleEsc {
                    triggerAbort(reason: "Esc Esc")
                }
                return true
            }

            // Global hotkeys: Ctrl+Opt+V (voice), Ctrl+Opt+Space (command/steer), Ctrl+Opt+R (replay last caption)
            let ctrlOpt = flags.contains(.maskControl) && flags.contains(.maskAlternate)
                && !flags.contains(.maskCommand) && !flags.contains(.maskShift)
            if ctrlOpt && keyCode == 9 { // 'v'
                let cb = state.withLock { $0.onToggleVoice }
                cb?()
                return true
            }
            if ctrlOpt && keyCode == 49 { // Space
                let cb = state.withLock { $0.onSummonCommandBar }
                cb?()
                return true
            }
            if ctrlOpt && keyCode == 15 { // 'r'
                let cb = state.withLock { $0.onReplayLast }
                cb?()
                return true
            }

            if keyCode == 53 { // Escape
                let now = killSwitchMonotonicSeconds()
                let (doubleEsc, singleCb) = state.withLock { s -> (Bool, (@Sendable () -> Void)?) in
                    let hit = s.lastEscTime > 0 && (now - s.lastEscTime) <= 0.45
                    s.lastEscTime = hit ? 0 : now
                    return (hit, s.onSingleEsc)
                }
                if doubleEsc {
                    triggerAbort(reason: "Esc Esc")
                    return false
                }
                singleCb?()
            }
        }

        // If already in Soft Takeover, extend the stillness timer ONLY if the 2.5 s window hasn't expired.
        let now = killSwitchMonotonicSeconds()
        let inTakeover = state.withLock { s -> Bool in
            guard s.takeoverPaused else { return false }
            if (now - s.lastTakeoverInputTime) >= 2.5 {
                s.takeoverPaused = false
                return false
            }
            s.lastTakeoverInputTime = now
            return true
        }
        if inTakeover {
            return false
        }

        // Real user mouse/keyboard touch while Basejump is gliding/clicking yields control cleanly (Soft Takeover).
        let (isActuating, synthPt, synthTime) = state.withLock {
            ($0.guiActuating, $0.lastSyntheticPoint, $0.lastSyntheticTime)
        }
        if isActuating {
            switch type {
            case .leftMouseDown, .rightMouseDown, .otherMouseDown:
                triggerTakeover(reason: "User clicked mouse")
            case .mouseMoved:
                // macOS WindowServer often emits an untagged echo `.mouseMoved` at the exact
                // synthetic position we just posted. Only treat it as user takeover if the
                // pointer actually moved >28 px away from our synthetic glide position.
                let loc = event.location
                let dist = hypot(loc.x - synthPt.x, loc.y - synthPt.y)
                if dist > 28 || (now - synthTime) > 0.25 {
                    triggerTakeover(reason: "User moved mouse")
                }
            case .keyDown:
                triggerTakeover(reason: "User pressed key")
            default:
                break
            }
        }
        return false
    }
}
