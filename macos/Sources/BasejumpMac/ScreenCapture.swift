import AppKit
import CoreGraphics
import CoreMedia
import CoreVideo
import Darwin
import Foundation
@preconcurrency import ScreenCaptureKit

private func captureMonotonicSeconds() -> TimeInterval {
    Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1_000_000_000.0
}

struct CapturedDisplayFrame: Sendable {
    let pixels: Data
    let rawWidth: UInt32
    let rawHeight: UInt32
    let displayFrame: CGRect
    let redactRects: [NormalizedRect]
    let focus: AxFocusSummaryPayload?
}

enum ScreenCaptureError: LocalizedError {
    case noDisplay
    case pixelExtractionFailed

    var errorDescription: String? {
        switch self {
        case .noDisplay: return "No captureable display found"
        case .pixelExtractionFailed: return "Failed to extract BGRA pixel buffer from CGImage"
        }
    }
}

/// Persistent low-FPS GPU ScreenCaptureKit stream that keeps the latest display frame warm
/// in memory (<2 ms grab latency, eliminating ~300 ms cold `SCScreenshotManager` startup per step).
/// Automatically tears down on display sleep/wake, disconnect, resolution change, or stream error,
/// and uses a generation counter so a fast turn finish can never leak an active capture stream.
final class LiveScreenBuffer: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    static let shared = LiveScreenBuffer()

    private struct BufferedFrame {
        let pixels: Data
        let rawWidth: UInt32
        let rawHeight: UInt32
        let displayID: CGDirectDisplayID
        let displayFrame: CGRect
        let capturedAt: TimeInterval
    }

    private let lock = NSLock()
    private var stream: SCStream?
    private var displayID: CGDirectDisplayID = 0
    private var displayFrame: CGRect = .zero
    private var excludedKey: String = ""
    private var latest: BufferedFrame?
    private var starting: Bool = false
    private var generation: UInt64 = 0
    private var observers: [NSObjectProtocol] = []
    private let sampleQueue = DispatchQueue(label: "basejump.scstream", qos: .userInitiated)

    private override init() {
        super.init()
        installDisplayObservers()
    }

    deinit {
        for obs in observers {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
            NotificationCenter.default.removeObserver(obs)
        }
    }

    private func installDisplayObservers() {
        let ws = NSWorkspace.shared.notificationCenter
        let wsNames: [Notification.Name] = [
            NSWorkspace.willSleepNotification,
            NSWorkspace.screensDidSleepNotification,
            NSWorkspace.didWakeNotification,
            NSWorkspace.screensDidWakeNotification,
        ]
        for name in wsNames {
            let obs = ws.addObserver(forName: name, object: nil, queue: nil) { [weak self] _ in
                self?.stop()
            }
            observers.append(obs)
        }

        let screenObs = NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.stop()
        }
        observers.append(screenObs)
    }

    /// Starts (or switches) the persistent 4 fps GPU capture stream for the active display.
    func ensureRunning(excludedApps: [String]) {
        guard CGPreflightScreenCaptureAccess() else { return }
        let targetDisplayID = ScreenCapture.activeDisplayID()
        let targetBounds = CGDisplayBounds(targetDisplayID)
        guard targetDisplayID != 0, targetBounds.width > 0, targetBounds.height > 0 else { return }

        let key = excludedApps.map { $0.lowercased() }.sorted().joined(separator: "|")

        lock.lock()
        let startGen: UInt64?
        if starting {
            startGen = nil
        } else if stream != nil,
                  displayID == targetDisplayID,
                  displayFrame == targetBounds,
                  excludedKey == key
        {
            startGen = nil
        } else {
            generation &+= 1
            starting = true
            startGen = generation
        }
        lock.unlock()

        guard let gen = startGen else { return }

        Task.detached(priority: .userInitiated) { [weak self] in
            guard let self else { return }
            await self.startStream(excludedApps: excludedApps, excludedKey: key, generation: gen)
        }
    }

    /// Stops any active or in-flight stream when a turn finishes or display topology changes so
    /// macOS never shows a persistent "Screen Sharing" indicator while Basejump is idle.
    func stop() {
        lock.lock()
        generation &+= 1
        let oldStream = stream
        stream = nil
        latest = nil
        displayID = 0
        displayFrame = .zero
        starting = false
        lock.unlock()

        if let oldStream {
            Task.detached {
                try? await oldStream.stopCapture()
            }
        }
    }

    /// Returns a warm GPU-buffered frame in <2 ms if fresh and matching the active display's live bounds.
    /// Does NOT start a persistent stream on its own — streams are strictly scoped to active turns.
    func tryGetFreshFrame(excludedApps: [String], maxAge: TimeInterval = 0.75) -> CapturedDisplayFrame? {
        let targetDisplayID = ScreenCapture.activeDisplayID()
        let key = excludedApps.map { $0.lowercased() }.sorted().joined(separator: "|")
        let now = captureMonotonicSeconds()

        lock.lock()
        let buffered: BufferedFrame?
        if stream != nil,
           excludedKey == key,
           let cur = latest,
           (targetDisplayID == 0 || cur.displayID == targetDisplayID),
           (now - cur.capturedAt) <= maxAge
        {
            buffered = cur
        } else {
            buffered = nil
        }
        lock.unlock()

        guard let frame = buffered else { return nil }
        // Invalidate immediately if display disconnected or changed resolution/origin mid-turn.
        let liveBounds = CGDisplayBounds(frame.displayID)
        guard liveBounds.width > 0, liveBounds.height > 0, liveBounds == frame.displayFrame else {
            stop()
            return nil
        }

        let (focus, redactRects) = AccessibilityHelper.captureFocusAndRedactions(
            displayFrame: frame.displayFrame
        )
        return CapturedDisplayFrame(
            pixels: frame.pixels,
            rawWidth: frame.rawWidth,
            rawHeight: frame.rawHeight,
            displayFrame: frame.displayFrame,
            redactRects: redactRects,
            focus: focus
        )
    }

    private func startStream(excludedApps: [String], excludedKey: String, generation gen: UInt64) async {
        defer {
            clearStartingIfGeneration(gen)
        }
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                false,
                onScreenWindowsOnly: true
            )
            guard isCurrentGeneration(gen),
                  let display = ScreenCapture.pickActiveDisplay(from: content)
            else {
                return
            }

            let bounds = display.frame
            guard bounds.width > 0, bounds.height > 0 else { return }

            let excludedLower = Set(excludedApps.map { $0.lowercased() })
            let excludedRunning = content.applications.filter { app in
                excludedLower.contains(app.bundleIdentifier.lowercased())
                    || excludedLower.contains(app.applicationName.lowercased())
            }

            let filter = SCContentFilter(
                display: display,
                excludingApplications: excludedRunning,
                exceptingWindows: []
            )

            let cfg = SCStreamConfiguration()
            cfg.width = max(1, Int(bounds.width))
            cfg.height = max(1, Int(bounds.height))
            cfg.minimumFrameInterval = CMTime(value: 1, timescale: 4) // 4 fps warm buffer
            cfg.pixelFormat = kCVPixelFormatType_32BGRA
            cfg.queueDepth = 3
            cfg.showsCursor = true
            cfg.capturesAudio = false

            if let oldStream = swapOutStreamIfGeneration(gen) {
                try? await oldStream.stopCapture()
            }
            guard isCurrentGeneration(gen) else { return }

            let newStream = SCStream(filter: filter, configuration: cfg, delegate: self)
            try newStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: sampleQueue)
            try await newStream.startCapture()

            let installed = installStreamIfGeneration(
                newStream,
                displayID: display.displayID,
                displayFrame: bounds,
                excludedKey: excludedKey,
                generation: gen
            )
            if !installed {
                // `stop()` or a newer `ensureRunning()` won while we were starting; stop immediately so
                // macOS never leaks a background Screen Sharing session.
                try? await newStream.stopCapture()
            }
        } catch {
            fputs("[capture] live SCStream startup failed (will use one-shot fallback): \(error.localizedDescription)\n", stderr)
        }
    }

    private func isCurrentGeneration(_ gen: UInt64) -> Bool {
        lock.withLock { generation == gen }
    }

    private func clearStartingIfGeneration(_ gen: UInt64) {
        lock.withLock {
            if generation == gen {
                starting = false
            }
        }
    }

    private func swapOutStreamIfGeneration(_ gen: UInt64) -> SCStream? {
        lock.withLock {
            guard generation == gen else { return nil }
            let prev = stream
            stream = nil
            latest = nil
            return prev
        }
    }

    private func installStreamIfGeneration(
        _ newStream: SCStream,
        displayID: CGDirectDisplayID,
        displayFrame: CGRect,
        excludedKey: String,
        generation gen: UInt64
    ) -> Bool {
        lock.withLock {
            guard generation == gen else { return false }
            self.stream = newStream
            self.displayID = displayID
            self.displayFrame = displayFrame
            self.excludedKey = excludedKey
            return true
        }
    }

    func stream(_ incomingStream: SCStream, didStopWithError error: any Error) {
        let matched: Bool = lock.withLock {
            guard self.stream === incomingStream else { return false }
            self.stream = nil
            self.latest = nil
            self.displayID = 0
            self.displayFrame = .zero
            return true
        }
        if matched {
            fputs("[capture] live SCStream stopped by system (\(error.localizedDescription)); cleared for clean recovery\n", stderr)
        }
    }

    func stream(
        _ incomingStream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard type == .screen,
              CMSampleBufferIsValid(sampleBuffer),
              let attachments = CMSampleBufferGetSampleAttachmentsArray(
                  sampleBuffer,
                  createIfNecessary: false
              ) as? [[SCStreamFrameInfo: Any]],
              let statusRaw = attachments.first?[.status] as? Int,
              let frameStatus = SCFrameStatus(rawValue: statusRaw),
              frameStatus == .complete,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer)
        else {
            return
        }

        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }

        guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else { return }
        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)
        let tightRowBytes = width * 4
        guard width > 0, height > 0, bytesPerRow >= tightRowBytes else { return }

        var data = Data(count: height * tightRowBytes)
        data.withUnsafeMutableBytes { dstBuf in
            guard let dst = dstBuf.baseAddress else { return }
            if bytesPerRow == tightRowBytes {
                memcpy(dst, base, height * tightRowBytes)
            } else {
                for row in 0..<height {
                    memcpy(
                        dst.advanced(by: row * tightRowBytes),
                        base.advanced(by: row * bytesPerRow),
                        tightRowBytes
                    )
                }
            }
        }

        let now = captureMonotonicSeconds()
        lock.lock()
        if self.stream === incomingStream {
            self.latest = BufferedFrame(
                pixels: data,
                rawWidth: UInt32(width),
                rawHeight: UInt32(height),
                displayID: self.displayID,
                displayFrame: self.displayFrame,
                capturedAt: now
            )
        }
        lock.unlock()
    }
}

/// GPU-accelerated ScreenCaptureKit capture backed by `LiveScreenBuffer` (<2 ms warm path)
/// with automatic fallback to one-shot `SCScreenshotManager`.
enum ScreenCapture {
    static func hasPermission() -> Bool {
        CGPreflightScreenCaptureAccess()
    }

    static func captureActiveDisplay(excludedApps: [String]) async throws -> CapturedDisplayFrame {
        if let warm = LiveScreenBuffer.shared.tryGetFreshFrame(excludedApps: excludedApps) {
            return warm
        }

        let content = try await SCShareableContent.excludingDesktopWindows(
            false,
            onScreenWindowsOnly: true
        )

        guard let display = pickActiveDisplay(from: content),
              display.frame.width > 0,
              display.frame.height > 0
        else {
            throw ScreenCaptureError.noDisplay
        }

        let excludedLower = Set(excludedApps.map { $0.lowercased() })
        let excludedRunning = content.applications.filter { app in
            excludedLower.contains(app.bundleIdentifier.lowercased())
                || excludedLower.contains(app.applicationName.lowercased())
        }

        let filter = SCContentFilter(
            display: display,
            excludingApplications: excludedRunning,
            exceptingWindows: []
        )

        let config = SCStreamConfiguration()
        let displayBounds = display.frame
        config.width = max(1, Int(displayBounds.width))
        config.height = max(1, Int(displayBounds.height))
        config.showsCursor = true
        config.capturesAudio = false

        let cgImage = try await SCScreenshotManager.captureImage(
            contentFilter: filter,
            configuration: config
        )

        let width = cgImage.width
        let height = cgImage.height
        guard width > 0, height > 0 else {
            throw ScreenCaptureError.pixelExtractionFailed
        }
        let bytesPerRow = width * 4
        var buffer = Data(count: height * bytesPerRow)

        let ok = buffer.withUnsafeMutableBytes { rawBuf -> Bool in
            guard let base = rawBuf.baseAddress else { return false }
            let colorSpace = CGColorSpaceCreateDeviceRGB()
            let bitmapInfo = CGBitmapInfo.byteOrder32Little.rawValue
                | CGImageAlphaInfo.premultipliedFirst.rawValue
            guard let ctx = CGContext(
                data: base,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: bytesPerRow,
                space: colorSpace,
                bitmapInfo: bitmapInfo
            ) else {
                return false
            }
            ctx.draw(cgImage, in: CGRect(x: 0, y: 0, width: width, height: height))
            return true
        }

        guard ok else {
            throw ScreenCaptureError.pixelExtractionFailed
        }

        let (focus, redactRects) = AccessibilityHelper.captureFocusAndRedactions(
            displayFrame: displayBounds
        )

        return CapturedDisplayFrame(
            pixels: buffer,
            rawWidth: UInt32(width),
            rawHeight: UInt32(height),
            displayFrame: displayBounds,
            redactRects: redactRects,
            focus: focus
        )
    }

    /// Single source of truth for the active display ID used by both `LiveScreenBuffer` and
    /// `ScreenCapture.pickActiveDisplay(from:)`: prefers the display containing the frontmost
    /// application's on-screen window, falling back to the main display.
    static func activeDisplayID() -> CGDirectDisplayID {
        if let frontPid = NSWorkspace.shared.frontmostApplication?.processIdentifier,
           let infoList = CGWindowListCopyWindowInfo(
               [.optionOnScreenOnly, .excludeDesktopElements],
               kCGNullWindowID
           ) as? [[String: Any]]
        {
            for info in infoList {
                guard let ownerPid = (info[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value,
                      ownerPid == frontPid
                else {
                    continue
                }
                let layer = (info[kCGWindowLayer as String] as? NSNumber)?.intValue ?? 0
                guard layer == 0,
                      let boundsDict = info[kCGWindowBounds as String] as? NSDictionary
                else {
                    continue
                }
                var rect = CGRect.zero
                guard CGRectMakeWithDictionaryRepresentation(boundsDict, &rect),
                      rect.width > 50,
                      rect.height > 50
                else {
                    continue
                }
                let center = CGPoint(x: rect.midX, y: rect.midY)
                var dispID: CGDirectDisplayID = 0
                var count: UInt32 = 0
                if CGGetDisplaysWithPoint(center, 1, &dispID, &count) == .success, count > 0 {
                    return dispID
                }
                if CGGetDisplaysWithRect(rect, 1, &dispID, &count) == .success, count > 0 {
                    return dispID
                }
            }
        }
        return CGMainDisplayID()
    }

    static func pickActiveDisplay(from content: SCShareableContent) -> SCDisplay? {
        guard !content.displays.isEmpty else { return nil }
        if content.displays.count == 1 {
            return content.displays[0]
        }

        let targetID = activeDisplayID()
        if let match = content.displays.first(where: { $0.displayID == targetID }) {
            return match
        }
        return content.displays.first
    }
}
