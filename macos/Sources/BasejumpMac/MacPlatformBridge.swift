import CBasejumpCore
import Foundation
import os

private final class FrameLease {
    let pixelBuffer: UnsafeMutableBufferPointer<UInt8>
    let redactJson: UnsafeMutablePointer<CChar>?
    let focusJson: UnsafeMutablePointer<CChar>?

    init(frame: CapturedDisplayFrame) {
        let count = frame.pixels.count
        let ptr = UnsafeMutablePointer<UInt8>.allocate(capacity: max(1, count))
        frame.pixels.copyBytes(to: ptr, count: count)
        self.pixelBuffer = UnsafeMutableBufferPointer(start: ptr, count: count)

        let encoder = JSONEncoder()
        if !frame.redactRects.isEmpty,
           let data = try? encoder.encode(frame.redactRects),
           let s = String(data: data, encoding: .utf8)
        {
            self.redactJson = strdup(s)
        } else {
            self.redactJson = nil
        }

        if let focus = frame.focus,
           let data = try? encoder.encode(focus),
           let s = String(data: data, encoding: .utf8)
        {
            self.focusJson = strdup(s)
        } else {
            self.focusJson = nil
        }
    }

    deinit {
        pixelBuffer.baseAddress?.deallocate()
        if let p = redactJson { free(p) }
        if let p = focusJson { free(p) }
    }
}

private struct ConfirmPayload: Decodable {
    let action_summary: String
    let reason: String
    let target_label: String?
}

/// Bridges the narrow C-ABI vtable in `basejump-ffi` to native macOS frameworks.
final class MacPlatformBridge: @unchecked Sendable {
    private struct Callbacks {
        var onHudChange: (@Sendable (String) -> Void)?
        var onConfirm: (@Sendable (String, String, String?) -> Bool)?
        var onBackgroundDone: (@Sendable (String, String) -> Void)?
        var onAbort: (@Sendable () -> Void)?
    }

    let killSwitch = KillSwitch()
    let audioEngine = AudioEngine()
    private let callbacks = OSAllocatedUnfairLock(initialState: Callbacks())
    private let activeCaptureWaiters = OSAllocatedUnfairLock<[UUID: DispatchSemaphore]>(initialState: [:])

    var onHudChange: (@Sendable (String) -> Void)? {
        get { callbacks.withLock { $0.onHudChange } }
        set { callbacks.withLock { $0.onHudChange = newValue } }
    }

    var onConfirm: (@Sendable (String, String, String?) -> Bool)? {
        get { callbacks.withLock { $0.onConfirm } }
        set { callbacks.withLock { $0.onConfirm = newValue } }
    }

    var onBackgroundDone: (@Sendable (String, String) -> Void)? {
        get { callbacks.withLock { $0.onBackgroundDone } }
        set { callbacks.withLock { $0.onBackgroundDone = newValue } }
    }

    var onAbort: (@Sendable () -> Void)? {
        get { callbacks.withLock { $0.onAbort } }
        set { callbacks.withLock { $0.onAbort = newValue } }
    }

    init() {
        killSwitch.onAbort = { [weak self] in
            guard let self else { return }
            self.cancelActiveCapture()
            self.onAbort?()
        }
    }

    /// Wakes any blocked `handleCapture` call immediately on abort or app shutdown.
    func cancelActiveCapture() {
        let waiters = activeCaptureWaiters.withLock { map -> [DispatchSemaphore] in
            let list = Array(map.values)
            map.removeAll()
            return list
        }
        for sema in waiters {
            sema.signal()
        }
    }

    func makeVTable() -> BasejumpPlatformVTable {
        let userData = Unmanaged.passUnretained(self).toOpaque()
        return BasejumpPlatformVTable(
            user_data: userData,
            capture: { ud, excludedPtr, outFramePtr, errOut in
                guard let ud, let outFramePtr else { return 1 }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                return bridge.handleCapture(
                    excludedPtr: excludedPtr,
                    outFramePtr: outFramePtr,
                    errOut: errOut
                )
            },
            free_frame: { _, framePtr in
                guard let framePtr, let ctx = framePtr.pointee.frame_ctx else { return }
                Unmanaged<FrameLease>.fromOpaque(ctx).release()
                framePtr.pointee.frame_ctx = nil
            },
            inspect_point: { _, lx, ly in
                guard let elem = AccessibilityHelper.inspectPoint(x: lx, y: ly),
                      let data = try? JSONEncoder().encode(elem),
                      let str = String(data: data, encoding: .utf8)
                else {
                    return nil
                }
                return strdup(str)
            },
            query_ui_elements: { _, queryPtr, _ in
                let query: UiQueryPayload
                if let queryPtr,
                   let data = String(cString: queryPtr).data(using: .utf8),
                   let parsed = try? JSONDecoder().decode(UiQueryPayload.self, from: data)
                {
                    query = parsed
                } else {
                    query = UiQueryPayload(role: nil, query: nil, limit: nil)
                }
                let elements = AccessibilityHelper.queryUiElements(query)
                guard let data = try? JSONEncoder().encode(elements),
                      let str = String(data: data, encoding: .utf8)
                else {
                    return strdup("[]")
                }
                return strdup(str)
            },
            act_ui_elements: { ud, idsPtr, actionPtr, outCode, errOut in
                guard let ud, let idsPtr else {
                    outCode?.pointee = 1
                    errOut?.pointee = strdup("invalid act_ui_elements arguments")
                    return nil
                }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                let ids: [String]
                if let data = String(cString: idsPtr).data(using: .utf8),
                   let parsed = try? JSONDecoder().decode([String].self, from: data)
                {
                    ids = parsed
                } else {
                    outCode?.pointee = 1
                    errOut?.pointee = strdup("failed to decode ui_act ids JSON")
                    return nil
                }
                let action = actionPtr.map { String(cString: $0) } ?? "press"
                do {
                    let results = try AccessibilityHelper.actUiElements(
                        ids: ids,
                        action: action,
                        killSwitch: bridge.killSwitch
                    )
                    outCode?.pointee = 0
                    if let data = try? JSONEncoder().encode(results),
                       let str = String(data: data, encoding: .utf8)
                    {
                        return strdup(str)
                    }
                    return strdup("[]")
                } catch InputError.aborted {
                    outCode?.pointee = 2
                    return nil
                } catch InputError.takeover {
                    outCode?.pointee = 3
                    return nil
                } catch {
                    outCode?.pointee = 1
                    errOut?.pointee = strdup(error.localizedDescription)
                    return nil
                }
            },
            execute: { ud, actionPtr, errOut in
                guard let ud, let actionPtr else { return 1 }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                return bridge.handleExecute(actionPtr: actionPtr, errOut: errOut)
            },
            is_aborted: { ud in
                guard let ud else { return false }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                return bridge.killSwitch.isAborted
            },
            clear_abort: { ud in
                guard let ud else { return }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                bridge.killSwitch.clearAbort()
            },
            is_takeover_paused: { ud in
                guard let ud else { return false }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                return bridge.killSwitch.isTakeoverPaused
            },
            clear_takeover: { ud in
                guard let ud else { return }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                bridge.killSwitch.clearTakeover()
            },
            set_hud: { ud, hudPtr in
                guard let hudPtr else { return }
                let s = String(cString: hudPtr)
                if let ud {
                    let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                    if let handler = bridge.onHudChange {
                        handler(s)
                        return
                    }
                }
                fputs("[hud] \(s)\n", stderr)
            },
            confirm: { ud, confirmPtr in
                guard let confirmPtr else { return false }
                let raw = String(cString: confirmPtr)
                let decoded: ConfirmPayload? = raw.data(using: .utf8).flatMap {
                    try? JSONDecoder().decode(ConfirmPayload.self, from: $0)
                }
                if let ud {
                    let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                    if let handler = bridge.onConfirm {
                        if let p = decoded {
                            return handler(p.action_summary, p.reason, p.target_label)
                        } else {
                            return handler(raw, "Confirmation required", nil)
                        }
                    }
                }
                if let payload = decoded {
                    let target = payload.target_label.map { " [target: \($0)]" } ?? ""
                    fputs(
                        "\n[CONFIRM] \(payload.action_summary) (\(payload.reason))\(target)\nAllow? [y/N]: ",
                        stderr
                    )
                } else {
                    fputs("\n[CONFIRM] \(raw)\nAllow? [y/N]: ", stderr)
                }
                fflush(stderr)
                guard let line = readLine()?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else {
                    return false
                }
                return line == "y" || line == "yes"
            },
            play_wav: { ud, ptr, len in
                guard let ud, let ptr, len > 0 else { return }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                let data = Data(bytes: ptr, count: len)
                bridge.audioEngine.playWav(data)
            },
            stop_playback: { ud in
                guard let ud else { return }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                bridge.audioEngine.stopPlayback()
            },
            on_background_done: { ud, titlePtr, resultPtr in
                guard let ud, let titlePtr, let resultPtr else { return }
                let bridge = Unmanaged<MacPlatformBridge>.fromOpaque(ud).takeUnretainedValue()
                let title = String(cString: titlePtr)
                let result = String(cString: resultPtr)
                bridge.onBackgroundDone?(title, result)
            },
            free_string: { _, ptr in
                if let ptr { free(ptr) }
            }
        )
    }

    private func handleCapture(
        excludedPtr: UnsafePointer<CChar>?,
        outFramePtr: UnsafeMutablePointer<BasejumpRawFrame>,
        errOut: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
    ) -> Int32 {
        if killSwitch.isAborted { return 2 }

        var excluded: [String] = []
        if let excludedPtr,
           let data = String(cString: excludedPtr).data(using: .utf8),
           let parsed = try? JSONDecoder().decode([String].self, from: data)
        {
            excluded = parsed
        }

        // Keep the warm 4 fps buffer scoped to the authoritative `excluded_apps` from Rust config.
        LiveScreenBuffer.shared.ensureRunning(excludedApps: excluded)

        let sema = DispatchSemaphore(value: 0)
        let waiterToken = UUID()
        activeCaptureWaiters.withLock { $0[waiterToken] = sema }
        defer {
            activeCaptureWaiters.withLock { _ = $0.removeValue(forKey: waiterToken) }
        }
        if killSwitch.isAborted { return 2 }

        let resultBox = OSAllocatedUnfairLock<Result<CapturedDisplayFrame, Error>?>(initialState: nil)

        let captureTask = Task.detached(priority: .userInitiated) {
            let outcome: Result<CapturedDisplayFrame, Error>
            do {
                let frame = try await ScreenCapture.captureActiveDisplay(excludedApps: excluded)
                outcome = .success(frame)
            } catch {
                outcome = .failure(error)
            }
            resultBox.withLock { $0 = outcome }
            sema.signal()
        }
        defer { captureTask.cancel() }

        let waitStatus = sema.wait(timeout: .now() + 10.0)
        if killSwitch.isAborted { return 2 }

        let result: Result<CapturedDisplayFrame, Error>? = (waitStatus == .success)
            ? resultBox.withLock { $0 }
            : nil

        switch result {
        case .success(let frame):
            let lease = FrameLease(frame: frame)
            let ctx = Unmanaged.passRetained(lease).toOpaque()
            outFramePtr.pointee = BasejumpRawFrame(
                pixels: UnsafePointer(lease.pixelBuffer.baseAddress),
                pixels_len: lease.pixelBuffer.count,
                raw_width: frame.rawWidth,
                raw_height: frame.rawHeight,
                pixel_format: BASEJUMP_PIXEL_FORMAT_BGRA8.rawValue,
                display_origin_x: Double(frame.displayFrame.origin.x),
                display_origin_y: Double(frame.displayFrame.origin.y),
                logical_width: Double(frame.displayFrame.width),
                logical_height: Double(frame.displayFrame.height),
                redact_rects_json: UnsafePointer(lease.redactJson),
                focus_json: UnsafePointer(lease.focusJson),
                frame_ctx: ctx
            )
            return 0
        case .failure(let err):
            if let errOut {
                errOut.pointee = strdup(err.localizedDescription)
            }
            return 1
        case .none:
            if let errOut {
                errOut.pointee = strdup("capture timed out")
            }
            return 1
        }
    }

    private func handleExecute(
        actionPtr: UnsafePointer<CChar>,
        errOut: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
    ) -> Int32 {
        if killSwitch.isAborted { return 2 }
        let jsonStr = String(cString: actionPtr)
        guard let data = jsonStr.data(using: .utf8),
              let action = try? JSONDecoder().decode(ActionPayload.self, from: data)
        else {
            if let errOut { errOut.pointee = strdup("failed to decode action JSON") }
            return 1
        }

        // Arm mouse/keyboard touch-pause ONLY for real GUI input actions (not open_app or visual annotations),
        // so normal user mouse/keyboard use while thinking or clicking Confirm never aborts turns.
        let isGuiAction = action.type != "open_app"
            && action.type != "annotate"
            && action.type != "clear_annotations"
        if isGuiAction {
            killSwitch.setGuiActuating(true)
        }
        defer {
            if isGuiAction {
                killSwitch.setGuiActuating(false)
            }
        }

        do {
            try InputExecutor.execute(action, killSwitch: killSwitch)
            return 0
        } catch InputError.aborted {
            return 2
        } catch InputError.takeover {
            return 3
        } catch {
            if let errOut { errOut.pointee = strdup(error.localizedDescription) }
            return 1
        }
    }
}
