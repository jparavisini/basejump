import AppKit
import ApplicationServices
import CBasejumpCore
import Darwin
import Foundation
import os

private func hudMonotonicSeconds() -> TimeInterval {
    Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1_000_000_000.0
}

private struct HudPayload: Decodable {
    let state: String
    let detail: String?
    let prompt: String?
    let reason: String?
}

private struct TurnResultPayload: Decodable {
    let outcome: String
    let text: String
}

private struct VoiceEventPayload: Decodable {
    let event: String
    let prompt: String?
    let transcript: String?
    let text: String?
    let reset_session: Bool?
    let allow: Bool?
    let skip_vision: Bool?
    let sleeping: Bool?
}

/// Thread-safe one-shot resolver for the Sovereign Nocturnal Confirm card
/// (resolved by `Return`/`Esc` key tap, voice `"yes"`/`"no"`, abort/shutdown, or 30s timeout).
private final class ConfirmGate: @unchecked Sendable {
    private let lock = NSLock()
    private var pendingSema: DispatchSemaphore?
    private var pendingToken: UInt64 = 0
    private var decision: Bool = false
    private var closed: Bool = false

    func begin(isAborted: () -> Bool) -> (DispatchSemaphore, UInt64)? {
        lock.lock()
        defer { lock.unlock() }
        if closed || isAborted() {
            decision = false
            return nil
        }
        pendingToken &+= 1
        let s = DispatchSemaphore(value: 0)
        pendingSema = s
        decision = false
        return (s, pendingToken)
    }

    func isPending(token: UInt64) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return !closed && pendingSema != nil && pendingToken == token
    }

    func resolve(allow: Bool) {
        lock.lock()
        let s = pendingSema
        if s != nil {
            decision = allow
            pendingSema = nil
        }
        lock.unlock()
        s?.signal()
    }

    func close() {
        lock.lock()
        closed = true
        let s = pendingSema
        decision = false
        pendingSema = nil
        lock.unlock()
        s?.signal()
    }

    func finish(token: UInt64) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard pendingToken == token else { return false }
        pendingSema = nil
        return closed ? false : decision
    }
}

/// Sendable wrapper around the opaque C handle; all access is serialized on `coreQueue`.
private struct SendableHandle: @unchecked Sendable {
    let ptr: OpaquePointer
}

/// Tiny macOS menu bar item (`NSStatusItem`) with mic icon + live K.I.T.T. scanner bar,
/// paired with the transparent click-through screen-writing caption overlay.
/// - Left-click: stop if running, otherwise toggle mic listening.
/// - Right-click (or Option-click): compact menu (Mic, New Session, Permissions, Quit).
@MainActor
final class HudController: NSObject, NSApplicationDelegate {
    private let configPath: String?
    private let bridge = MacPlatformBridge()
    private var handle: OpaquePointer?

    private let coreQueue = DispatchQueue(label: "basejump.core", qos: .userInitiated)
    private let voiceQueue = DispatchQueue(label: "basejump.voice", qos: .userInitiated)
    private let confirmGate = ConfirmGate()
    private let voiceActive = OSAllocatedUnfairLock(initialState: false)
    private let activeAppName = OSAllocatedUnfairLock(initialState: "")
    private let pcmBacklog = OSAllocatedUnfairLock(initialState: 0)

    private var statusItem: NSStatusItem!
    private var micIconView: NSImageView!
    private var kittBar: KittScannerView!
    private var captionOverlay: ScreenCaptionOverlay!
    private var commandBar: CommandBarPanel!
    private var isRunning = false
    private var isVoiceOn = false
    private var wantsVoice = false
    private var voiceGeneration: UInt64 = 0
    private var isConfirming = false
    private var isCoachMode = false
    private var requireWakeWord = false
    private var isStandby = false
    private var isTtsOn = false
    private var selectedVoice = "af_heart"
    private var assistantName = "Basejump"
    private var cachedFullDiskAccess = false
    private var lastWakeAt: TimeInterval = 0
    private var lastSttErrorBannerAt: TimeInterval = 0
    private var errorResetWorkItem: DispatchWorkItem?
    private var pendingBackgroundNotices: [(title: String, result: String)] = []
    private var systemObservers: [NSObjectProtocol] = []

    private static let kokoroVoices: [(id: String, label: String)] = [
        ("am_onyx", "Onyx (HAL 9000 — Deep Calm US)"),
        ("bm_george", "George (K.I.T.T. — Refined UK)"),
        ("bm_daniel", "Daniel (Calm UK)"),
        ("bm_lewis", "Lewis (Deep UK)"),
        ("am_echo", "Echo (Smooth US Male)"),
        ("am_fenrir", "Fenrir (Resonant US Male)"),
        ("am_adam", "Adam (US Male)"),
        ("af_heart", "Heart (US Female)"),
        ("af_nova", "Nova (US Female)"),
    ]

    init(configPath: String?) {
        self.configPath = configPath
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        installSystemObservers()
        refreshFullDiskAccessAsync()
        buildStatusItem()
        captionOverlay = ScreenCaptionOverlay()
        commandBar = CommandBarPanel()
        commandBar.onSubmit = { [weak self] text in
            self?.handleTypedCommand(text)
        }
        positionCaptionTopCenter()
        initializeCore()
        checkInitialPermissions()
    }

    func applicationWillTerminate(_ notification: Notification) {
        errorResetWorkItem?.cancel()
        errorResetWorkItem = nil
        for obs in systemObservers {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
            NotificationCenter.default.removeObserver(obs)
        }
        systemObservers.removeAll()

        wantsVoice = false
        isVoiceOn = false
        voiceActive.withLock { $0 = false }
        confirmGate.close()
        bridge.killSwitch.triggerAbort(reason: "Quitting")
        bridge.cancelActiveCapture()

        LiveScreenBuffer.shared.stop()
        bridge.audioEngine.stopCapture(sync: true)
        bridge.killSwitch.stop()
        AccessibilityHelper.clearSnapshot()

        // Bounded drain of in-flight `voiceQueue` / `coreQueue` work so quit never hangs 30s–120s.
        let voiceDrained = DispatchSemaphore(value: 0)
        voiceQueue.async {
            voiceDrained.signal()
        }
        let voiceClean = voiceDrained.wait(timeout: .now() + 1.5) == .success

        if let h = handle {
            let sh = SendableHandle(ptr: h)
            handle = nil
            let coreDrained = DispatchSemaphore(value: 0)
            coreQueue.async {
                if voiceClean {
                    basejump_destroy(sh.ptr)
                }
                coreDrained.signal()
            }
            _ = coreDrained.wait(timeout: .now() + 1.5)
        }
    }

    private func installSystemObservers() {
        let initial = NSWorkspace.shared.frontmostApplication?.localizedName ?? ""
        activeAppName.withLock { $0 = initial }

        let ws = NSWorkspace.shared.notificationCenter
        let appObs = ws.addObserver(
            forName: NSWorkspace.didActivateApplicationNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            let app = (note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication)?
                .localizedName ?? ""
            self?.activeAppName.withLock { $0 = app }
        }

        let sleepObs = ws.addObserver(
            forName: NSWorkspace.willSleepNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                if self.commandBar.isVisible {
                    self.commandBar.dismiss()
                }
                self.bridge.audioEngine.stopPlayback()
                AnnotationOverlay.shared.clearAll()
                LiveScreenBuffer.shared.stop()
                AccessibilityHelper.clearSnapshot()
            }
        }

        let wakeObs = ws.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.lastWakeAt = hudMonotonicSeconds()
                self.refreshFullDiskAccessAsync()
                self.positionCaptionTopCenter()
                self.bridge.killSwitch.ensureHealthy()
            }
        }

        let screenObs = NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.positionCaptionTopCenter()
            }
        }

        systemObservers = [appObs, sleepObs, wakeObs, screenObs]
    }

    private func refreshFullDiskAccessAsync() {
        Task.detached(priority: .utility) { [weak self] in
            let ok = HudController.hasFullDiskAccess()
            await MainActor.run { [weak self] in
                self?.cachedFullDiskAccess = ok
            }
        }
    }

    private func positionCaptionTopCenter() {
        let screenFrame = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        // Anchor virtually at 56 px below the top edge so captions appear cleanly under the menu bar.
        let virtualPill = NSRect(x: screenFrame.midX - 10, y: screenFrame.maxY - 56, width: 20, height: 1)
        captionOverlay.positionBelow(virtualPill)
    }

    private func buildStatusItem() {
        let itemWidth: CGFloat = 86
        let item = NSStatusBar.system.statusItem(withLength: itemWidth)
        self.statusItem = item

        guard let button = item.button else { return }
        button.title = ""
        button.target = self
        button.action = #selector(handleStatusClick(_:))
        button.sendAction(on: [.leftMouseUp, .rightMouseUp])
        button.toolTip = "Basejump — Click: toggle mic / stop • Right-click: menu • Ctrl+Opt+V: mic • Esc Esc: stop"

        let btnHeight = button.bounds.height > 0 ? button.bounds.height : 22

        let micView = NSImageView(frame: NSRect(x: 5, y: (btnHeight - 13) / 2, width: 13, height: 13))
        micView.imageScaling = .scaleProportionallyUpOrDown
        self.micIconView = micView
        button.addSubview(micView)

        let kitt = KittScannerView(
            frame: NSRect(x: 22, y: (btnHeight - 10) / 2, width: 58, height: 10),
            segments: 9
        )
        self.kittBar = kitt
        button.addSubview(kitt)

        updateMicIcon(active: false)
    }

    private func updateMicIcon(active: Bool) {
        let cfg = NSImage.SymbolConfiguration(pointSize: 11, weight: .semibold)
        if active && isStandby {
            micIconView.image = NSImage(systemSymbolName: "moon.zzz.fill", accessibilityDescription: "Standby")?
                .withSymbolConfiguration(cfg)
            micIconView.contentTintColor = SN.amber
        } else if active {
            micIconView.image = NSImage(systemSymbolName: "mic.fill", accessibilityDescription: "Listening")?
                .withSymbolConfiguration(cfg)
            micIconView.contentTintColor = isRunning ? SN.amber : SN.cyan
        } else {
            micIconView.image = NSImage(systemSymbolName: "mic.slash.fill", accessibilityDescription: "Muted")?
                .withSymbolConfiguration(cfg)
            micIconView.contentTintColor = SN.slate
        }
    }

    @objc private func handleStatusClick(_ sender: NSStatusBarButton) {
        let event = NSApp.currentEvent
        let isRightClick = event?.type == .rightMouseUp
            || (event?.modifierFlags.contains(.control) ?? false)
            || (event?.modifierFlags.contains(.option) ?? false)

        if isRightClick {
            showMenu()
            return
        }

        if isRunning {
            bridge.killSwitch.triggerAbort(reason: "Menu bar clicked")
            bridge.audioEngine.stopPlayback()
            return
        }

        handleToggleVoice()
    }

    private func showMenu() {
        let menu = NSMenu()

        let nameHeader = NSMenuItem(title: "\(assistantName) — Rename…", action: #selector(handleRenameAssistant), keyEquivalent: "")
        nameHeader.target = self
        menu.addItem(nameHeader)
        menu.addItem(.separator())

        let voiceEngaged = wantsVoice || isVoiceOn
        let micItem = NSMenuItem(
            title: voiceEngaged ? "Mute Microphone  (⌃⌥V)" : "Start Listening  (⌃⌥V)",
            action: #selector(handleToggleVoice),
            keyEquivalent: ""
        )
        micItem.target = self
        micItem.state = voiceEngaged ? .on : .off
        menu.addItem(micItem)

        if voiceEngaged {
            let standbyItem = NSMenuItem(
                title: isStandby ? "Wake Up from Standby" : "Go to Sleep (Standby)",
                action: #selector(handleToggleStandby),
                keyEquivalent: ""
            )
            standbyItem.target = self
            standbyItem.state = isStandby ? .on : .off
            menu.addItem(standbyItem)
        }

        let typeItem = NSMenuItem(
            title: isRunning ? "Steer Active Task…  (⌃⌥Space)" : "Type Command…  (⌃⌥Space)",
            action: #selector(handleToggleCommandBar),
            keyEquivalent: ""
        )
        typeItem.target = self
        menu.addItem(typeItem)

        let replayItem = NSMenuItem(
            title: "Replay Last Response  (⌃⌥R)",
            action: #selector(handleReplayLastResponse),
            keyEquivalent: ""
        )
        replayItem.target = self
        replayItem.isEnabled = captionOverlay.hasLastReply
        menu.addItem(replayItem)

        if isRunning {
            let stopItem = NSMenuItem(title: "Stop Current Task  (Esc Esc)", action: #selector(handleStop), keyEquivalent: "")
            stopItem.target = self
            menu.addItem(stopItem)
        }

        menu.addItem(.separator())

        let wakeItem = NSMenuItem(
            title: "Require \"\(assistantName)\" to Wake",
            action: #selector(handleToggleRequireWakeWord),
            keyEquivalent: ""
        )
        wakeItem.target = self
        wakeItem.state = requireWakeWord ? .on : .off
        menu.addItem(wakeItem)

        let coachItem = NSMenuItem(
            title: "Coach Mode (Annotate Only)",
            action: #selector(handleToggleCoachMode),
            keyEquivalent: ""
        )
        coachItem.target = self
        coachItem.state = isCoachMode ? .on : .off
        menu.addItem(coachItem)

        let hasTts = handle.map { basejump_has_tts($0) } ?? false
        let ttsItem = NSMenuItem(
            title: hasTts ? "Spoken Replies (Kokoro TTS)" : "Spoken Replies (Configure [tts])",
            action: #selector(handleToggleTts),
            keyEquivalent: ""
        )
        ttsItem.target = self
        ttsItem.isEnabled = hasTts
        ttsItem.state = isTtsOn ? .on : .off
        menu.addItem(ttsItem)

        if hasTts {
            let voiceRoot = NSMenuItem(title: "Voice", action: nil, keyEquivalent: "")
            let voiceMenu = NSMenu()
            for v in Self.kokoroVoices {
                let item = NSMenuItem(
                    title: v.label,
                    action: #selector(handleSelectVoice(_:)),
                    keyEquivalent: ""
                )
                item.target = self
                item.representedObject = v.id
                item.state = (v.id == selectedVoice) ? .on : .off
                voiceMenu.addItem(item)
            }
            voiceRoot.submenu = voiceMenu
            menu.addItem(voiceRoot)
        }

        // Mouse Speed submenu
        let speedRoot = NSMenuItem(title: "Mouse Speed", action: nil, keyEquivalent: "")
        let speedMenu = NSMenu()
        let curSpeed = InputExecutor.mouseSpeed
        for spd in MouseSpeed.allCases {
            let item = NSMenuItem(
                title: spd.label,
                action: #selector(handleSelectMouseSpeed(_:)),
                keyEquivalent: ""
            )
            item.target = self
            item.representedObject = spd.rawValue
            item.state = (spd == curSpeed) ? .on : .off
            speedMenu.addItem(item)
        }
        speedRoot.submenu = speedMenu
        menu.addItem(speedRoot)

        // Recent Actions submenu
        let recentRoot = NSMenuItem(title: "Recent Actions", action: nil, keyEquivalent: "")
        let recentMenu = NSMenu()
        let recent = fetchRecentActions()
        if recent.isEmpty {
            let empty = NSMenuItem(title: "No actions yet", action: nil, keyEquivalent: "")
            empty.isEnabled = false
            recentMenu.addItem(empty)
        } else {
            for act in recent.reversed() {
                let item = NSMenuItem(title: act, action: nil, keyEquivalent: "")
                item.isEnabled = false
                recentMenu.addItem(item)
            }
        }
        recentRoot.submenu = recentMenu
        menu.addItem(recentRoot)

        let clearAnnItem = NSMenuItem(title: "Clear Annotations", action: #selector(handleClearAnnotations), keyEquivalent: "")
        clearAnnItem.target = self
        menu.addItem(clearAnnItem)

        let resetItem = NSMenuItem(title: "New Session", action: #selector(handleReset), keyEquivalent: "")
        resetItem.target = self
        resetItem.isEnabled = !isRunning
        menu.addItem(resetItem)

        menu.addItem(.separator())

        let axOk = AccessibilityHelper.isTrusted()
        if axOk {
            bridge.killSwitch.ensureHealthy()
        }
        let srOk = ScreenCapture.hasPermission()
        let fdaOk = cachedFullDiskAccess
        refreshFullDiskAccessAsync()
        let permHeader = NSMenuItem(
            title: "Permissions — AX: \(axOk ? "OK" : "Missing") · Screen: \(srOk ? "OK" : "Missing") · Disk: \(fdaOk ? "OK" : "Missing")",
            action: nil,
            keyEquivalent: ""
        )
        permHeader.isEnabled = false
        menu.addItem(permHeader)

        if !axOk {
            let axItem = NSMenuItem(title: "Open Accessibility Settings…", action: #selector(openAccessibilitySettings), keyEquivalent: "")
            axItem.target = self
            menu.addItem(axItem)
        }
        if !srOk {
            let srItem = NSMenuItem(title: "Open Screen Recording Settings…", action: #selector(openScreenRecordingSettings), keyEquivalent: "")
            srItem.target = self
            menu.addItem(srItem)
        }
        if !fdaOk {
            let fdaItem = NSMenuItem(title: "Open Full Disk Access (for Things CLI)…", action: #selector(openFullDiskAccessSettings), keyEquivalent: "")
            fdaItem.target = self
            menu.addItem(fdaItem)
        }

        menu.addItem(.separator())

        let quitItem = NSMenuItem(title: "Quit Basejump", action: #selector(handleQuit), keyEquivalent: "q")
        quitItem.target = self
        menu.addItem(quitItem)

        statusItem.menu = menu
        statusItem.button?.performClick(nil)
        // Clear menu immediately so normal left-clicks keep toggling mic directly.
        statusItem.menu = nil
    }

    private func checkInitialPermissions() {
        let axOk = AccessibilityHelper.isTrusted()
        let srOk = ScreenCapture.hasPermission()
        if axOk {
            _ = bridge.killSwitch.start()
        }
        if !axOk || !srOk {
            captionOverlay.write(
                "Basejump needs \(axOk ? "" : "**Accessibility**")\(axOk || srOk ? "" : " & ")\(srOk ? "" : "**Screen Recording**") permission (right-click menu bar icon).",
                tag: "PERMISSIONS",
                accent: SN.amber,
                autoFadeSeconds: 7.0
            )
        }
    }

    private func initializeCore() {
        bridge.killSwitch.onToggleVoice = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.handleToggleVoice()
                }
            }
        }
        bridge.killSwitch.onSummonCommandBar = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.handleToggleCommandBar()
                }
            }
        }
        bridge.killSwitch.onReplayLast = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.handleReplayLastResponse()
                }
            }
        }
        bridge.killSwitch.onSingleEsc = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, !self.isRunning else { return }
                    if self.captionOverlay.isVisible {
                        self.captionOverlay.hideImmediately()
                    }
                    AnnotationOverlay.shared.clearAll()
                }
            }
        }
        bridge.killSwitch.onConfirmKey = { [weak self] allow in
            self?.confirmGate.resolve(allow: allow)
        }
        let abortGate = self.confirmGate
        bridge.onAbort = {
            abortGate.resolve(allow: false)
        }
        _ = bridge.killSwitch.start()

        bridge.onHudChange = { [weak self] jsonStr in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.applyHudJson(jsonStr)
                }
            }
        }

        bridge.onBackgroundDone = { [weak self] title, result in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self else { return }
                    if self.isConfirming {
                        self.pendingBackgroundNotices.append((title: title, result: result))
                        return
                    }
                    self.showBackgroundNotice(title: title, result: result)
                }
            }
        }

        bridge.onConfirm = { [weak self] summary, reason, target in
            guard let self else { return false }
            guard let (sema, token) = self.confirmGate.begin(isAborted: { self.bridge.killSwitch.isAborted }) else {
                return false
            }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard self.confirmGate.isPending(token: token) else { return }
                    if self.commandBar.isVisible {
                        self.commandBar.dismiss()
                    }
                    self.isConfirming = true
                    self.positionCaptionTopCenter()
                    self.kittBar.setMode(.confirm)
                    self.captionOverlay.showConfirm(summary: summary, reason: reason, target: target)
                    self.bridge.killSwitch.setConfirmWaiting(true)
                }
            }
            // Wait up to 30 seconds for Return/Esc or voice yes/no (default deny on timeout/abort/shutdown).
            let waitRes = sema.wait(timeout: .now() + 30.0)
            self.bridge.killSwitch.setConfirmWaiting(false)
            let decision = self.confirmGate.finish(token: token)
            let allowed = (waitRes == .success) && !self.bridge.killSwitch.isAborted && decision
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.isConfirming = false
                    self.captionOverlay.hideImmediately()
                    if allowed {
                        self.kittBar.setMode(.acting)
                    }
                    if let next = self.pendingBackgroundNotices.popLast() {
                        self.pendingBackgroundNotices.removeAll()
                        self.showBackgroundNotice(title: next.title, result: next.result)
                    }
                }
            }
            return allowed
        }

        let vtable = bridge.makeVTable()
        var errPtr: UnsafeMutablePointer<CChar>?
        let h: OpaquePointer? = if let cfg = configPath {
            cfg.withCString { basejump_create($0, vtable, &errPtr) }
        } else {
            basejump_create(nil, vtable, &errPtr)
        }
        if let h {
            self.handle = h
            self.isTtsOn = basejump_get_tts_enabled(h)
            self.isCoachMode = basejump_get_coach_mode(h)
            self.requireWakeWord = UserDefaults.standard.bool(forKey: "basejump.requireWakeWord")
            basejump_set_require_wake_word(h, self.requireWakeWord)
            if let savedName = UserDefaults.standard.string(forKey: "basejump.assistantName"),
               !savedName.isEmpty
            {
                self.applyAssistantName(savedName, handle: h)
            } else if let ptr = basejump_get_assistant_name(h), let n = takeRustString(ptr), !n.isEmpty {
                self.applyAssistantName(n, handle: h)
            }
            if let savedVoice = UserDefaults.standard.string(forKey: "basejump.ttsVoice"),
               !savedVoice.isEmpty
            {
                self.selectedVoice = savedVoice
                savedVoice.withCString { basejump_set_tts_voice(h, $0) }
            } else if let ptr = basejump_get_tts_voice(h), let v = takeRustString(ptr) {
                self.selectedVoice = v
            }
            let hasStt = basejump_has_stt(h)
            setupAudioCallback(handle: SendableHandle(ptr: h))
            if hasStt {
                startVoice(handle: h)
            }
        } else {
            let msg = takeRustString(errPtr) ?? "Failed to load config"
            kittBar.setMode(.error)
            captionOverlay.write(msg, tag: "ERROR", accent: SN.amber, autoFadeSeconds: 8)
        }
    }

    private func setupAudioCallback(handle sendableHandle: SendableHandle) {
        let vQueue = self.voiceQueue
        let vActive = self.voiceActive
        let appLock = self.activeAppName
        let backlog = self.pcmBacklog

        bridge.audioEngine.onMicSuppressed = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self?.kittBar.updateMicLevel(0)
                }
            }
        }

        bridge.audioEngine.onCaptureRecovered = { [weak self] in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, self.wantsVoice else { return }
                    self.isVoiceOn = true
                    self.voiceActive.withLock { $0 = true }
                    self.voiceQueue.async {
                        guard vActive.withLock({ $0 }) else { return }
                        basejump_voice_reset_vad(sendableHandle.ptr)
                    }
                    self.updateMicIcon(active: true)
                    if !self.isRunning {
                        self.kittBar.setMode(.listening)
                    }
                }
            }
        }

        bridge.audioEngine.onCaptureError = { [weak self] message in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, self.wantsVoice, !self.isConfirming else { return }
                    self.positionCaptionTopCenter()
                    self.captionOverlay.write(
                        message,
                        tag: "MIC",
                        accent: SN.amber,
                        autoFadeSeconds: 6.0
                    )
                }
            }
        }

        bridge.audioEngine.onPcmChunk = { [weak self] samples in
            guard vActive.withLock({ $0 }) else { return }
            let accepted = backlog.withLock { count -> Bool in
                if count >= 6 { return false }
                count += 1
                return true
            }
            guard accepted else { return }

            vQueue.async { [weak self] in
                defer { backlog.withLock { $0 = max(0, $0 - 1) } }
                guard vActive.withLock({ $0 }) else { return }

                // Query CoreAudio output-active status off the realtime audio tap thread & main thread.
                let mediaPlaying = self?.bridge.audioEngine.isSystemAudioPlaying() ?? false
                basejump_set_media_playing(sendableHandle.ptr, mediaPlaying)
                let currentApp = appLock.withLock { $0 }
                var rms: Float = 0
                let eventPtr: UnsafeMutablePointer<CChar>? = samples.withUnsafeBufferPointer { buf in
                    guard let base = buf.baseAddress else { return nil }
                    if currentApp.isEmpty {
                        return basejump_push_audio_pcm(sendableHandle.ptr, base, buf.count, nil, &rms)
                    }
                    return currentApp.withCString { appCStr in
                        basejump_push_audio_pcm(sendableHandle.ptr, base, buf.count, appCStr, &rms)
                    }
                }

                let meterVal = CGFloat(min(1.0, Double(rms) * 8.0))
                let eventJson = takeRustString(eventPtr)

                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        guard let self else { return }
                        self.kittBar.updateMicLevel(meterVal)
                        guard let eventJson,
                              let data = eventJson.data(using: .utf8),
                              let ev = try? JSONDecoder().decode(VoiceEventPayload.self, from: data)
                        else { return }

                        if ev.event != "error" {
                            self.lastSttErrorBannerAt = 0
                        }

                        switch ev.event {
                        case "confirm_decision":
                            if let allow = ev.allow {
                                self.confirmGate.resolve(allow: allow)
                            }
                        case "abort":
                            self.bridge.killSwitch.triggerAbort(reason: "Voice stop")
                            self.bridge.audioEngine.stopPlayback()
                            self.confirmGate.resolve(allow: false)
                        case "steer":
                            if let prompt = ev.prompt, !prompt.isEmpty {
                                self.positionCaptionTopCenter()
                                self.captionOverlay.write(
                                    "Steering: **\(prompt)**",
                                    tag: "STEER",
                                    accent: SN.cyan,
                                    autoFadeSeconds: 2.0
                                )
                            }
                        case "standby":
                            let sleeping = ev.sleeping ?? false
                            self.isStandby = sleeping
                            self.updateMicIcon(active: self.isVoiceOn)
                            self.kittBar.setMode(sleeping ? .paused : (self.isVoiceOn ? .listening : .idle))
                            if let text = ev.text, !text.isEmpty {
                                self.positionCaptionTopCenter()
                                self.captionOverlay.write(
                                    text,
                                    tag: sleeping ? "STANDBY" : "AWAKE",
                                    accent: sleeping ? SN.amber : SN.cyan,
                                    autoFadeSeconds: 2.5,
                                    prefixName: true
                                )
                            }
                        case "fast_done":
                            if self.isStandby {
                                self.isStandby = false
                                self.updateMicIcon(active: self.isVoiceOn)
                            }
                            if let text = ev.text, !text.isEmpty {
                                self.positionCaptionTopCenter()
                                self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                                self.captionOverlay.write(
                                    text,
                                    tag: "FAST",
                                    accent: SN.cyan,
                                    autoFadeSeconds: 2.5,
                                    prefixName: true,
                                    rememberForReplay: true
                                )
                            }
                        case "prompt":
                            if self.isStandby {
                                self.isStandby = false
                                self.updateMicIcon(active: self.isVoiceOn)
                            }
                            if let prompt = ev.prompt, !prompt.isEmpty, !self.isRunning {
                                if ev.reset_session == true {
                                    self.coreQueue.async { basejump_reset_session(sendableHandle.ptr) }
                                }
                                self.captionOverlay.hideImmediately()
                                self.runPrompt(prompt, skipInitialVision: ev.skip_vision ?? false)
                            }
                        case "reset":
                            self.captionOverlay.write("New session.", tag: "SESSION", accent: SN.cyan, autoFadeSeconds: 2.0)
                        case "error":
                            let msg = ev.text ?? "unknown"
                            fputs("[voice] STT error: \(msg)\n", stderr)
                            let now = hudMonotonicSeconds()
                            // Suppress transient wake-reconnect blips, Confirm-card clobbering, and rapid error spam.
                            let inWakeGrace = (now - self.lastWakeAt) < 8.0
                            let inCooldown = self.lastSttErrorBannerAt > 0 && (now - self.lastSttErrorBannerAt) < 30.0
                            if !inWakeGrace && !inCooldown && !self.isConfirming {
                                self.lastSttErrorBannerAt = now
                                self.positionCaptionTopCenter()
                                self.captionOverlay.write(
                                    "STT error: \(msg)",
                                    tag: "ERROR",
                                    accent: SN.amber,
                                    autoFadeSeconds: 4.5
                                )
                            }
                        default:
                            break
                        }
                    }
                }
            }
        }
    }

    private func showBackgroundNotice(title: String, result: String) {
        positionCaptionTopCenter()
        captionOverlay.write(
            "**\(title)**\n\n\(result)",
            tag: "BACKGROUND",
            accent: SN.cyan,
            autoFadeSeconds: 12.0,
            prefixName: true,
            rememberForReplay: true
        )
    }

    @objc private func handleToggleVoice() {
        guard let h = handle, basejump_has_stt(h) else { return }
        if wantsVoice || isVoiceOn {
            stopVoice()
        } else {
            startVoice(handle: h)
        }
    }

    private func applyAssistantName(_ name: String, handle h: OpaquePointer) {
        assistantName = name
        captionOverlay.assistantName = name
        commandBar.assistantName = name
        statusItem.button?.toolTip = "\(name) — Click: toggle mic / stop • Right-click: menu • Ctrl+Opt+Space: type • Esc Esc: stop"
        name.withCString { basejump_set_assistant_name(h, $0) }
    }

    @objc private func handleRenameAssistant() {
        guard let h = handle else { return }
        let alert = NSAlert()
        alert.messageText = "Rename Assistant"
        alert.informativeText = "Sets the display name, caption prefix, and soft wake-word boost."
        alert.addButton(withTitle: "Save")
        alert.addButton(withTitle: "Cancel")
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 240, height: 24))
        field.stringValue = assistantName
        alert.accessoryView = field
        NSApp.activate(ignoringOtherApps: true)
        if alert.runModal() == .alertFirstButtonReturn {
            let trimmed = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                UserDefaults.standard.set(trimmed, forKey: "basejump.assistantName")
                applyAssistantName(trimmed, handle: h)
                positionCaptionTopCenter()
                captionOverlay.write(
                    "I'll answer to **\(trimmed)** now.",
                    tag: "NAME",
                    accent: SN.cyan,
                    autoFadeSeconds: 2.5,
                    prefixName: true
                )
            }
        }
    }

    @objc private func handleToggleCommandBar() {
        guard !isConfirming else { return }
        commandBar.toggle(isSteering: isRunning, coachMode: isCoachMode)
    }

    private func handleTypedCommand(_ text: String) {
        guard let h = handle else { return }
        if isRunning {
            let sh = SendableHandle(ptr: h)
            text.withCString { basejump_push_steering(sh.ptr, $0) }
            bridge.killSwitch.clearTakeover()
            positionCaptionTopCenter()
            captionOverlay.write(
                "Steering: **\(text)**",
                tag: "STEER",
                accent: SN.cyan,
                autoFadeSeconds: 2.2
            )
        } else {
            captionOverlay.hideImmediately()
            runPrompt(text)
        }
    }

    @objc private func handleReplayLastResponse() {
        positionCaptionTopCenter()
        captionOverlay.replayLast()
    }

    @objc private func handleToggleRequireWakeWord() {
        guard let h = handle else { return }
        requireWakeWord.toggle()
        UserDefaults.standard.set(requireWakeWord, forKey: "basejump.requireWakeWord")
        basejump_set_require_wake_word(h, requireWakeWord)
        positionCaptionTopCenter()
        captionOverlay.write(
            requireWakeWord
                ? "Wake-word mode **ON** — say **\(assistantName)** to open a 75s conversation window."
                : "Wake-word mode **OFF** — listening continuously with ambient-chatter filter.",
            tag: "WAKE",
            accent: requireWakeWord ? SN.amber : SN.cyan,
            autoFadeSeconds: 2.8
        )
    }

    @objc private func handleToggleStandby() {
        guard let h = handle else { return }
        isStandby.toggle()
        basejump_set_standby(h, isStandby)
        updateMicIcon(active: isVoiceOn)
        if !isRunning {
            kittBar.setMode(isStandby ? .paused : (isVoiceOn ? .listening : .idle))
        }
        positionCaptionTopCenter()
        captionOverlay.write(
            isStandby
                ? "Standing by — say **\"\(assistantName), wake up\"** when you need me."
                : "I'm back.",
            tag: isStandby ? "STANDBY" : "AWAKE",
            accent: isStandby ? SN.amber : SN.cyan,
            autoFadeSeconds: 2.5,
            prefixName: true
        )
    }

    @objc private func handleToggleCoachMode() {
        guard let h = handle else { return }
        isCoachMode.toggle()
        basejump_set_coach_mode(h, isCoachMode)
        positionCaptionTopCenter()
        captionOverlay.write(
            isCoachMode ? "Coach Mode **ON** — annotate & guide only (zero clicks)." : "Coach Mode **OFF** — full desktop control restored.",
            tag: isCoachMode ? "COACH" : "MODE",
            accent: isCoachMode ? SN.amber : SN.cyan,
            autoFadeSeconds: 2.5
        )
    }

    @objc private func handleToggleTts() {
        guard let h = handle, basejump_has_tts(h) else { return }
        isTtsOn.toggle()
        basejump_set_tts_enabled(h, isTtsOn)
        positionCaptionTopCenter()
        captionOverlay.write(
            isTtsOn ? "Spoken replies **ON** (`\(selectedVoice)`)." : "Spoken replies **OFF**.",
            tag: "VOICE",
            accent: SN.cyan,
            autoFadeSeconds: 2.0
        )
    }

    @objc private func handleSelectVoice(_ sender: NSMenuItem) {
        guard let h = handle, let voiceId = sender.representedObject as? String else { return }
        selectedVoice = voiceId
        UserDefaults.standard.set(voiceId, forKey: "basejump.ttsVoice")
        voiceId.withCString { basejump_set_tts_voice(h, $0) }
        positionCaptionTopCenter()
        captionOverlay.write(
            "Voice set to **\(sender.title)** (`\(voiceId)`).",
            tag: "VOICE",
            accent: SN.cyan,
            autoFadeSeconds: 2.0
        )
    }

    @objc private func handleSelectMouseSpeed(_ sender: NSMenuItem) {
        guard let raw = sender.representedObject as? String,
              let spd = MouseSpeed(rawValue: raw)
        else { return }
        InputExecutor.mouseSpeed = spd
        positionCaptionTopCenter()
        captionOverlay.write(
            "Mouse speed: **\(spd.rawValue)**.",
            tag: "SPEED",
            accent: SN.cyan,
            autoFadeSeconds: 1.8
        )
    }

    @objc private func handleClearAnnotations() {
        AnnotationOverlay.shared.clearAll()
    }

    private func fetchRecentActions() -> [String] {
        guard let h = handle,
              let ptr = basejump_recent_actions(h),
              let jsonStr = takeRustString(ptr),
              let data = jsonStr.data(using: .utf8),
              let parsed = try? JSONDecoder().decode([String].self, from: data)
        else {
            return []
        }
        return parsed
    }

    @objc private func handleStop() {
        bridge.killSwitch.triggerAbort(reason: "Stop menu item")
        bridge.audioEngine.stopPlayback()
    }

    @objc private func handleReset() {
        guard !isRunning, let h = handle else { return }
        let sh = SendableHandle(ptr: h)
        coreQueue.async {
            basejump_reset_session(sh.ptr)
        }
        captionOverlay.hideImmediately()
    }

    private func startVoice(handle h: OpaquePointer) {
        let useAec = basejump_should_use_aec(h)
        let sh = SendableHandle(ptr: h)
        wantsVoice = true
        voiceGeneration &+= 1
        let gen = voiceGeneration
        errorResetWorkItem?.cancel()
        errorResetWorkItem = nil

        AudioEngine.requestMicPermission { [weak self] granted in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, self.wantsVoice, self.voiceGeneration == gen else { return }
                    guard granted else {
                        self.wantsVoice = false
                        self.captionOverlay.write(
                            "Microphone permission required in **System Settings**.",
                            tag: "MIC",
                            accent: SN.amber,
                            autoFadeSeconds: 6
                        )
                        return
                    }
                    self.voiceQueue.async {
                        basejump_voice_reset_vad(sh.ptr)
                    }
                    self.bridge.audioEngine.startCapture(enableAec: useAec) { [weak self] error in
                        DispatchQueue.main.async {
                            MainActor.assumeIsolated {
                                guard let self else { return }
                                guard self.wantsVoice else {
                                    self.bridge.audioEngine.stopCapture()
                                    return
                                }
                                guard self.voiceGeneration == gen else {
                                    return
                                }
                                if let error {
                                    self.captionOverlay.write(
                                        "Mic unavailable (retrying in background): \(error.localizedDescription)",
                                        tag: "MIC",
                                        accent: SN.amber,
                                        autoFadeSeconds: 5
                                    )
                                } else {
                                    self.isVoiceOn = true
                                    self.isStandby = false
                                    basejump_set_standby(sh.ptr, false)
                                    self.voiceActive.withLock { $0 = true }
                                    self.updateMicIcon(active: true)
                                    if !self.isRunning {
                                        self.kittBar.setMode(.listening)
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private func stopVoice() {
        wantsVoice = false
        voiceGeneration &+= 1
        isVoiceOn = false
        isStandby = false
        if let h = handle {
            basejump_set_standby(h, false)
        }
        voiceActive.withLock { $0 = false }
        errorResetWorkItem?.cancel()
        errorResetWorkItem = nil
        bridge.audioEngine.stopCapture()
        updateMicIcon(active: false)
        kittBar.updateMicLevel(0)
        if !isRunning {
            kittBar.setMode(.idle)
        }
    }

    @objc private func openAccessibilitySettings() {
        let opts = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(opts)
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility") {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func openScreenRecordingSettings() {
        _ = CGRequestScreenCaptureAccess()
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture") {
            NSWorkspace.shared.open(url)
        }
    }

    nonisolated static func hasFullDiskAccess() -> Bool {
        let fm = FileManager.default
        let home = fm.homeDirectoryForCurrentUser
        let thingsDir = home.appendingPathComponent("Library/Group Containers/JLMPQHK86H.com.culturedcode.ThingsMac")
        if fm.fileExists(atPath: thingsDir.path) {
            return canOpenDirectory(thingsDir.path)
        }
        let safariDir = home.appendingPathComponent("Library/Safari")
        return canOpenDirectory(safariDir.path)
    }

    /// Probes TCC directory readability via `opendir`/`closedir` without enumerating directory entries.
    private nonisolated static func canOpenDirectory(_ path: String) -> Bool {
        guard let dir = opendir(path) else { return false }
        closedir(dir)
        return true
    }

    @objc private func openFullDiskAccessSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles") {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func handleQuit() {
        NSApp.terminate(nil)
    }

    private func runPrompt(_ prompt: String, skipInitialVision: Bool = false) {
        guard !prompt.isEmpty, !isRunning, let h = handle else { return }

        errorResetWorkItem?.cancel()
        errorResetWorkItem = nil
        isRunning = true
        AnnotationOverlay.shared.clearAll()
        positionCaptionTopCenter()
        updateMicIcon(active: isVoiceOn)
        kittBar.setMode(.thinking)
        // Instant micro-ack so there is zero dead-air silence while System-2 thinks.
        let ackPreview = prompt.count > 64 ? String(prompt.prefix(61)) + "…" : prompt
        captionOverlay.write(
            "On it — **\(ackPreview)**",
            tag: skipInitialVision ? "FAST" : "THINKING",
            accent: SN.cyan,
            autoFadeSeconds: 6.0
        )

        let sendableHandle = SendableHandle(ptr: h)
        let bridgeRef = self.bridge

        coreQueue.async { [weak self] in
            var errPtr: UnsafeMutablePointer<CChar>?
            let ptr = prompt.withCString {
                basejump_run_turn_opts(sendableHandle.ptr, $0, skipInitialVision, &errPtr)
            }
            bridgeRef.killSwitch.setGuiActuating(false)
            LiveScreenBuffer.shared.stop()
            AccessibilityHelper.clearSnapshot()
            basejump_voice_reset_vad(sendableHandle.ptr)

            let resultStr = takeRustString(ptr)
            let errStr = takeRustString(errPtr)

            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.isRunning = false
                    self.updateMicIcon(active: self.isVoiceOn)

                    if let resultStr,
                       let data = resultStr.data(using: .utf8),
                       let parsed = try? JSONDecoder().decode(TurnResultPayload.self, from: data)
                    {
                        switch parsed.outcome {
                        case "done":
                            self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                            self.captionOverlay.write(
                                parsed.text,
                                tag: "REPLY",
                                accent: SN.amber,
                                autoFadeSeconds: 8.0,
                                prefixName: true,
                                rememberForReplay: true
                            )
                        case "ask":
                            self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                            self.captionOverlay.write(
                                parsed.text,
                                tag: "DECIDE",
                                accent: SN.amber,
                                autoFadeSeconds: nil,
                                prefixName: true,
                                rememberForReplay: true
                            )
                        case "aborted":
                            self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                            let why = self.bridge.killSwitch.abortReason
                            let msg = why.isEmpty ? "Stopped." : "Stopped (\(why))."
                            self.captionOverlay.write(msg, tag: "PAUSED", accent: SN.amber, autoFadeSeconds: 2.5)
                        default:
                            self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                            self.captionOverlay.write(parsed.text, tag: parsed.outcome.uppercased(), accent: SN.amber, autoFadeSeconds: 7.0)
                        }
                    } else {
                        self.kittBar.setMode(.error)
                        self.captionOverlay.write(
                            errStr ?? "Unknown error",
                            tag: "ERROR",
                            accent: SN.amber,
                            autoFadeSeconds: 7.0
                        )
                        // Return the scanner bar to normal listening/idle state after a brief error flash.
                        let reset = DispatchWorkItem { [weak self] in
                            MainActor.assumeIsolated {
                                guard let self, !self.isRunning else { return }
                                self.kittBar.setMode(self.isVoiceOn ? .listening : .idle)
                            }
                        }
                        self.errorResetWorkItem = reset
                        DispatchQueue.main.asyncAfter(deadline: .now() + 4.0, execute: reset)
                    }
                }
            }
        }
    }

    private func applyHudJson(_ jsonStr: String) {
        guard let data = jsonStr.data(using: .utf8),
              let hud = try? JSONDecoder().decode(HudPayload.self, from: data)
        else { return }

        switch hud.state {
        case "idle":
            kittBar.setMode(isStandby ? .paused : (isVoiceOn ? .listening : .idle))
        case "listening":
            kittBar.setMode(isStandby ? .paused : .listening)
        case "thinking":
            kittBar.setMode(.thinking)
        case "acting":
            kittBar.setMode(.acting)
        case "confirm":
            kittBar.setMode(.confirm)
        case "paused":
            kittBar.setMode(.paused)
            if let reason = hud.reason, !reason.isEmpty {
                positionCaptionTopCenter()
                captionOverlay.write(reason, tag: "TAKEOVER", accent: SN.amber, autoFadeSeconds: 4.0)
            }
        default:
            kittBar.setMode(isVoiceOn ? .listening : .idle)
        }
    }
}

enum HudApp {
    @MainActor
    static func run(configPath: String?) {
        let app = NSApplication.shared
        let controller = HudController(configPath: configPath)
        app.delegate = controller
        app.run()
    }
}
