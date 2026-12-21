import AppKit
import CoreGraphics
import Darwin
import Foundation

private func annotationMonotonicSeconds() -> TimeInterval {
    Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1_000_000_000.0
}

private struct ReticlePulse {
    let id = UUID()
    let point: CGPoint // AppKit coordinates relative to overlay view
    let createdAt: TimeInterval
    let duration: TimeInterval = 0.55
}

private enum AnnotationShape: String {
    case box
    case circle
    case arrow
    case note
}

private struct ScreenAnnotation {
    let id = UUID()
    let shape: AnnotationShape
    let rect: CGRect?
    let point: CGPoint
    let toPoint: CGPoint?
    let label: String
    let expiresAt: TimeInterval
    var dismissRect: CGRect = .zero
}

private final class AnnotationCanvasView: NSView {
    var pulses: [ReticlePulse] = []
    var annotations: [ScreenAnnotation] = []
    var agentCursor: CGPoint?
    var hoveredDismissId: UUID?
    var onDismissAnnotation: ((UUID) -> Void)?

    override var isOpaque: Bool { false }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
        true
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        recomputeDismissRects()
    }

    override func mouseDown(with event: NSEvent) {
        let pt = convert(event.locationInWindow, from: nil)
        for ann in annotations.reversed() where ann.dismissRect.contains(pt) {
            onDismissAnnotation?(ann.id)
            return
        }
    }

    func recomputeDismissRects() {
        for idx in annotations.indices {
            annotations[idx].dismissRect = computeDismissRect(for: annotations[idx])
        }
    }

    private func tagAnchor(for ann: ScreenAnnotation) -> CGPoint {
        switch ann.shape {
        case .box:
            if let r = ann.rect {
                return CGPoint(x: r.minX, y: r.maxY + 6)
            }
            return CGPoint(x: ann.point.x + 16, y: ann.point.y - 10)
        case .circle:
            let r = ann.rect ?? CGRect(x: ann.point.x - 22, y: ann.point.y - 22, width: 44, height: 44)
            return CGPoint(x: r.minX, y: r.maxY + 6)
        case .arrow:
            return CGPoint(x: ann.point.x - 6, y: ann.point.y + 8)
        case .note:
            return ann.point
        }
    }

    private struct CalloutLayout {
        let box: CGRect
        let textRect: CGRect
        let closeRect: CGRect
        let dismissRect: CGRect
        let attrs: [NSAttributedString.Key: Any]
    }

    private func calloutLayout(label: String, origin: CGPoint, isNote: Bool) -> CalloutLayout {
        let para = NSMutableParagraphStyle()
        para.lineBreakMode = .byWordWrapping
        para.lineSpacing = 2.5

        let attrs: [NSAttributedString.Key: Any] = [
            .font: isNote ? SN.body(size: 13.0, weight: .medium) : SN.mono(size: 11.5, weight: .bold),
            .foregroundColor: isNote ? SN.ash : SN.cyan,
            .paragraphStyle: para,
        ]
        let ns = label as NSString
        let maxTextW: CGFloat = isNote ? 320 : 280
        let measured = ns.boundingRect(
            with: NSSize(width: maxTextW, height: 220),
            options: [.usesLineFragmentOrigin, .usesFontLeading],
            attributes: attrs
        )

        let padLeft: CGFloat = 10
        let padRight: CGFloat = 24 // space for hover-dismiss `×`
        let padY: CGFloat = isNote ? 7 : 5
        let boxW = ceil(measured.width) + padLeft + padRight
        let boxH = ceil(measured.height) + padY * 2

        let clampedX = max(8, min(bounds.width - boxW - 8, origin.x))
        let clampedY = max(8, min(bounds.height - boxH - 8, origin.y))
        let box = CGRect(x: clampedX, y: clampedY, width: boxW, height: boxH)

        let textRect = CGRect(
            x: box.minX + padLeft,
            y: box.minY + padY,
            width: ceil(measured.width) + 2,
            height: ceil(measured.height) + 2
        )
        let closeRect = CGRect(x: box.maxX - 20, y: box.midY - 9, width: 16, height: 18)
        return CalloutLayout(
            box: box,
            textRect: textRect,
            closeRect: closeRect,
            dismissRect: closeRect.insetBy(dx: -4, dy: -4),
            attrs: attrs
        )
    }

    private func computeDismissRect(for ann: ScreenAnnotation) -> CGRect {
        guard !ann.label.isEmpty else { return .zero }
        let origin = tagAnchor(for: ann)
        return calloutLayout(label: ann.label, origin: origin, isNote: ann.shape == .note).dismissRect
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let ctx = NSGraphicsContext.current?.cgContext else { return }
        let now = annotationMonotonicSeconds()

        // 1. Live gliding agent cursor halo (subtle sodium-amber ring + crosshair)
        if let cur = agentCursor {
            ctx.saveGState()
            let r: CGFloat = 13
            ctx.setFillColor(SN.amber.withAlphaComponent(0.14).cgColor)
            ctx.fillEllipse(in: CGRect(x: cur.x - r, y: cur.y - r, width: r * 2, height: r * 2))
            ctx.setStrokeColor(SN.amber.withAlphaComponent(0.92).cgColor)
            ctx.setLineWidth(1.5)
            ctx.strokeEllipse(in: CGRect(x: cur.x - r, y: cur.y - r, width: r * 2, height: r * 2))
            ctx.setFillColor(SN.cyanBright.cgColor)
            ctx.fillEllipse(in: CGRect(x: cur.x - 2.5, y: cur.y - 2.5, width: 5, height: 5))
            ctx.restoreGState()
        }

        // 2. Click target reticles (expanding sodium amber ring + crisp crosshair)
        for pulse in pulses {
            let t = CGFloat(max(0, min(1, (now - pulse.createdAt) / pulse.duration)))
            let alpha = 1.0 - t
            let radius: CGFloat = 8 + t * 22

            ctx.saveGState()
            let amber = SN.amber.withAlphaComponent(alpha * 0.92).cgColor
            ctx.setStrokeColor(amber)
            ctx.setLineWidth(1.5)
            ctx.strokeEllipse(in: CGRect(
                x: pulse.point.x - radius,
                y: pulse.point.y - radius,
                width: radius * 2,
                height: radius * 2
            ))

            let arm: CGFloat = 7
            let gap: CGFloat = 2.5
            ctx.move(to: CGPoint(x: pulse.point.x - arm, y: pulse.point.y))
            ctx.addLine(to: CGPoint(x: pulse.point.x - gap, y: pulse.point.y))
            ctx.move(to: CGPoint(x: pulse.point.x + gap, y: pulse.point.y))
            ctx.addLine(to: CGPoint(x: pulse.point.x + arm, y: pulse.point.y))
            ctx.move(to: CGPoint(x: pulse.point.x, y: pulse.point.y - arm))
            ctx.addLine(to: CGPoint(x: pulse.point.x, y: pulse.point.y - gap))
            ctx.move(to: CGPoint(x: pulse.point.x, y: pulse.point.y + gap))
            ctx.addLine(to: CGPoint(x: pulse.point.x, y: pulse.point.y + arm))
            ctx.strokePath()
            ctx.restoreGState()
        }

        // 3. Persistent annotations (box / circle / arrow / pinned note + hover-dismiss `×`)
        for ann in annotations {
            ctx.saveGState()

            switch ann.shape {
            case .box:
                if let r = ann.rect {
                    ctx.setFillColor(SN.amber.withAlphaComponent(0.08).cgColor)
                    ctx.fill(r)
                    ctx.setStrokeColor(SN.amber.cgColor)
                    ctx.setLineWidth(1.5)
                    ctx.stroke(r)
                    drawCornerBrackets(ctx: ctx, rect: r, len: min(10, min(r.width, r.height) * 0.3))
                } else {
                    drawPointRing(ctx: ctx, center: ann.point, radius: 13)
                }

            case .circle:
                let r: CGRect
                if let box = ann.rect {
                    r = box
                } else {
                    r = CGRect(x: ann.point.x - 22, y: ann.point.y - 22, width: 44, height: 44)
                }
                ctx.setFillColor(SN.amber.withAlphaComponent(0.10).cgColor)
                ctx.fillEllipse(in: r)
                ctx.setStrokeColor(SN.amber.cgColor)
                ctx.setLineWidth(2.0)
                ctx.strokeEllipse(in: r)

            case .arrow:
                let start = ann.point
                let tip = ann.toPoint ?? CGPoint(x: start.x + 64, y: start.y - 44)
                drawArrow(ctx: ctx, from: start, to: tip)

            case .note:
                break
            }

            if !ann.label.isEmpty {
                drawCalloutCard(
                    ctx: ctx,
                    label: ann.label,
                    origin: tagAnchor(for: ann),
                    isNote: ann.shape == .note,
                    isHovered: hoveredDismissId == ann.id
                )
            }
            ctx.restoreGState()
        }
    }

    private func drawPointRing(ctx: CGContext, center: CGPoint, radius: CGFloat) {
        ctx.setStrokeColor(SN.amber.cgColor)
        ctx.setLineWidth(1.5)
        ctx.strokeEllipse(in: CGRect(
            x: center.x - radius,
            y: center.y - radius,
            width: radius * 2,
            height: radius * 2
        ))
        ctx.setFillColor(SN.amber.cgColor)
        ctx.fillEllipse(in: CGRect(x: center.x - 2.5, y: center.y - 2.5, width: 5, height: 5))
    }

    private func drawArrow(ctx: CGContext, from start: CGPoint, to tip: CGPoint) {
        let dx = tip.x - start.x
        let dy = tip.y - start.y
        let angle = atan2(dy, dx)
        let headLen: CGFloat = 13
        let headAngle: CGFloat = .pi / 6.5

        ctx.setStrokeColor(SN.amber.cgColor)
        ctx.setLineWidth(2.4)
        ctx.setLineCap(.round)
        ctx.move(to: start)
        ctx.addLine(to: tip)
        ctx.strokePath()

        let p1 = CGPoint(
            x: tip.x - headLen * cos(angle - headAngle),
            y: tip.y - headLen * sin(angle - headAngle)
        )
        let p2 = CGPoint(
            x: tip.x - headLen * cos(angle + headAngle),
            y: tip.y - headLen * sin(angle + headAngle)
        )
        ctx.setFillColor(SN.cyanBright.cgColor)
        ctx.move(to: tip)
        ctx.addLine(to: p1)
        ctx.addLine(to: p2)
        ctx.closePath()
        ctx.fillPath()
    }

    private func drawCornerBrackets(ctx: CGContext, rect: CGRect, len: CGFloat) {
        guard len >= 3 else { return }
        ctx.setStrokeColor(SN.cyanBright.cgColor)
        ctx.setLineWidth(2.0)
        let corners: [(CGPoint, CGPoint, CGPoint)] = [
            (CGPoint(x: rect.minX, y: rect.minY + len), CGPoint(x: rect.minX, y: rect.minY), CGPoint(x: rect.minX + len, y: rect.minY)),
            (CGPoint(x: rect.maxX - len, y: rect.minY), CGPoint(x: rect.maxX, y: rect.minY), CGPoint(x: rect.maxX, y: rect.minY + len)),
            (CGPoint(x: rect.minX, y: rect.maxY - len), CGPoint(x: rect.minX, y: rect.maxY), CGPoint(x: rect.minX + len, y: rect.maxY)),
            (CGPoint(x: rect.maxX - len, y: rect.maxY), CGPoint(x: rect.maxX, y: rect.maxY), CGPoint(x: rect.maxX, y: rect.maxY - len)),
        ]
        for (a, b, c) in corners {
            ctx.move(to: a)
            ctx.addLine(to: b)
            ctx.addLine(to: c)
        }
        ctx.strokePath()
    }

    private func drawCalloutCard(
        ctx: CGContext,
        label: String,
        origin: CGPoint,
        isNote: Bool,
        isHovered: Bool
    ) {
        let layout = calloutLayout(label: label, origin: origin, isNote: isNote)
        let box = layout.box

        let path = CGPath(roundedRect: box, cornerWidth: 3, cornerHeight: 3, transform: nil)
        ctx.setFillColor(SN.obsidian.withAlphaComponent(0.95).cgColor)
        ctx.addPath(path)
        ctx.fillPath()
        ctx.setStrokeColor(SN.border.cgColor)
        ctx.setLineWidth(1.0)
        ctx.addPath(path)
        ctx.strokePath()

        // Left amber accent stripe
        ctx.setFillColor(SN.amber.cgColor)
        ctx.fill(CGRect(x: box.minX, y: box.minY, width: 2.5, height: box.height))

        (label as NSString).draw(
            with: layout.textRect,
            options: [.usesLineFragmentOrigin, .usesFontLeading],
            attributes: layout.attrs
        )

        // Subtle `×` dismiss pill on the right edge (brightens on hover)
        let closeAttrs: [NSAttributedString.Key: Any] = [
            .font: SN.mono(size: 11, weight: .bold),
            .foregroundColor: isHovered ? SN.amber : SN.slate,
        ]
        ("×" as NSString).draw(
            at: CGPoint(x: layout.closeRect.minX + 3, y: layout.closeRect.minY + 1),
            withAttributes: closeAttrs
        )
    }
}

/// Full-desktop transparent Sovereign Nocturnal overlay for gliding agent cursor, click reticles,
/// and rich `annotate(...)` highlights (box, circle, arrow, pinned note) with hover-to-dismiss `×`.
/// Stays 100% click-through except when the pointer hovers directly over an annotation's `×` pill.
@MainActor
final class AnnotationOverlay {
    static let shared = AnnotationOverlay()

    private var window: PassiveOverlayPanel?
    private var canvas: AnnotationCanvasView?
    private var animationTimer: Timer?
    private var expiryTimer: Timer?
    private var globalMouseMonitor: Any?
    private var localMouseMonitor: Any?
    private var observersInstalled = false

    private init() {
        installObservers()
    }

    private func installObservers() {
        guard !observersInstalled else { return }
        observersInstalled = true
        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.willSleepNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.clearAll()
            }
        }
        NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                // Screen geometry changed: drop stale-coordinate annotations and resize cleanly.
                self?.clearAll()
                self?.resizeWindowToCurrentScreens()
            }
        }
    }

    private static func desktopUnionFrame() -> NSRect {
        let unionFrame = NSScreen.screens.reduce(NSRect.null) { $0.union($1.frame) }
        return (unionFrame.isNull || unionFrame.isEmpty)
            ? NSRect(x: 0, y: 0, width: 1440, height: 900)
            : unionFrame
    }

    private func resizeWindowToCurrentScreens() {
        guard let w = window else { return }
        let frame = Self.desktopUnionFrame()
        if w.frame != frame {
            w.setFrame(frame, display: false)
            canvas?.frame = NSRect(origin: .zero, size: frame.size)
            canvas?.recomputeDismissRects()
        }
    }

    func updateAgentCursor(quartzPoint: CGPoint) {
        ensureWindow()
        guard let canvas, let window else { return }
        canvas.agentCursor = quartzToCanvasPoint(quartzPoint, windowFrame: window.frame)
        window.orderFrontRegardless()
        canvas.needsDisplay = true
        updateScheduling()
    }

    func hideAgentCursor() {
        guard let canvas else { return }
        if canvas.agentCursor != nil {
            canvas.agentCursor = nil
            canvas.needsDisplay = true
            updateScheduling()
        }
    }

    func flashClickReticle(quartzPoint: CGPoint) {
        ensureWindow()
        guard let canvas, let window else { return }
        let localPt = quartzToCanvasPoint(quartzPoint, windowFrame: window.frame)
        canvas.pulses.append(ReticlePulse(point: localPt, createdAt: annotationMonotonicSeconds()))
        window.orderFrontRegardless()
        canvas.needsDisplay = true
        updateScheduling()
    }

    func addAnnotation(
        quartzX: Double,
        quartzY: Double,
        width: Double?,
        height: Double?,
        label: String,
        shape: String = "box",
        toQuartzX: Double? = nil,
        toQuartzY: Double? = nil
    ) {
        ensureWindow()
        guard let canvas, let window else { return }
        let centerAppKit = quartzToCanvasPoint(CGPoint(x: quartzX, y: quartzY), windowFrame: window.frame)
        let parsedShape = AnnotationShape(rawValue: shape.lowercased()) ?? .box
        let box: CGRect? = if let w = width, let h = height, w > 4, h > 4 {
            CGRect(
                x: centerAppKit.x - w / 2,
                y: centerAppKit.y - h / 2,
                width: w,
                height: h
            )
        } else {
            nil
        }
        let toAppKit: CGPoint? = if let tx = toQuartzX, let ty = toQuartzY {
            quartzToCanvasPoint(CGPoint(x: tx, y: ty), windowFrame: window.frame)
        } else {
            nil
        }
        let ttl: TimeInterval = (parsedShape == .note) ? 24.0 : 18.0
        let ann = ScreenAnnotation(
            shape: parsedShape,
            rect: box,
            point: centerAppKit,
            toPoint: toAppKit,
            label: label,
            expiresAt: annotationMonotonicSeconds() + ttl
        )
        canvas.annotations.append(ann)
        canvas.recomputeDismissRects()
        updateHoverState()
        window.orderFrontRegardless()
        canvas.needsDisplay = true
        updateScheduling()
    }

    func clearAll() {
        canvas?.annotations.removeAll()
        canvas?.pulses.removeAll()
        canvas?.agentCursor = nil
        canvas?.hoveredDismissId = nil
        window?.ignoresMouseEvents = true
        canvas?.needsDisplay = true
        updateScheduling()
    }

    private func ensureWindow() {
        let frame = Self.desktopUnionFrame()

        if let w = window {
            if w.frame != frame {
                w.setFrame(frame, display: false)
                canvas?.frame = NSRect(origin: .zero, size: frame.size)
                canvas?.recomputeDismissRects()
            }
            return
        }

        let p = PassiveOverlayPanel(
            contentRect: frame,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        p.isFloatingPanel = true
        p.hidesOnDeactivate = false
        p.level = .screenSaver
        p.ignoresMouseEvents = true
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary]
        p.backgroundColor = .clear
        p.isOpaque = false
        p.hasShadow = false

        let view = AnnotationCanvasView(frame: NSRect(origin: .zero, size: frame.size))
        view.onDismissAnnotation = { [weak self] id in
            MainActor.assumeIsolated {
                self?.dismissAnnotation(id: id)
            }
        }
        p.contentView = view
        self.window = p
        self.canvas = view
    }

    private func dismissAnnotation(id: UUID) {
        canvas?.annotations.removeAll { $0.id == id }
        canvas?.hoveredDismissId = nil
        window?.ignoresMouseEvents = true
        updateHoverState()
        canvas?.needsDisplay = true
        updateScheduling()
    }

    private func quartzToCanvasPoint(_ q: CGPoint, windowFrame: NSRect) -> CGPoint {
        let primaryScreen = NSScreen.screens.first(where: { $0.frame.origin == .zero }) ?? NSScreen.screens.first
        let primaryH = primaryScreen?.frame.height ?? 900
        let appKitX = q.x
        let appKitY = primaryH - q.y
        return CGPoint(x: appKitX - windowFrame.origin.x, y: appKitY - windowFrame.origin.y)
    }

    /// Runs the 30 Hz animation timer ONLY while click reticles are pulsing; uses an event-driven
    /// mouse monitor + one-shot expiry timer for static annotations (0% idle polling).
    private func updateScheduling() {
        guard let canvas else { return }

        if !canvas.pulses.isEmpty {
            if animationTimer == nil {
                let t = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] timer in
                    let keepGoing = MainActor.assumeIsolated { () -> Bool in
                        guard let self else { return false }
                        self.animationTick()
                        return true
                    }
                    if !keepGoing {
                        timer.invalidate()
                    }
                }
                t.tolerance = 0.005
                RunLoop.main.add(t, forMode: .common)
                animationTimer = t
            }
        } else {
            animationTimer?.invalidate()
            animationTimer = nil
        }

        expiryTimer?.invalidate()
        expiryTimer = nil
        if let nextExpiry = canvas.annotations.map(\.expiresAt).min() {
            let delay = max(0.02, nextExpiry - annotationMonotonicSeconds())
            let t = Timer(timeInterval: delay, repeats: false) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.expiryTick()
                }
            }
            t.tolerance = 0.05
            RunLoop.main.add(t, forMode: .common)
            expiryTimer = t
            installMouseMonitorsIfNeeded()
        } else {
            removeMouseMonitors()
            canvas.hoveredDismissId = nil
            window?.ignoresMouseEvents = true
        }

        if canvas.pulses.isEmpty && canvas.annotations.isEmpty && canvas.agentCursor == nil {
            window?.ignoresMouseEvents = true
            window?.orderOut(nil)
        }
    }

    private func installMouseMonitorsIfNeeded() {
        if globalMouseMonitor == nil {
            globalMouseMonitor = NSEvent.addGlobalMonitorForEvents(matching: .mouseMoved) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.updateHoverState()
                }
            }
        }
        if localMouseMonitor == nil {
            localMouseMonitor = NSEvent.addLocalMonitorForEvents(matching: .mouseMoved) { [weak self] event in
                MainActor.assumeIsolated {
                    self?.updateHoverState()
                }
                return event
            }
        }
    }

    private func removeMouseMonitors() {
        if let mon = globalMouseMonitor {
            NSEvent.removeMonitor(mon)
            globalMouseMonitor = nil
        }
        if let mon = localMouseMonitor {
            NSEvent.removeMonitor(mon)
            localMouseMonitor = nil
        }
    }

    private func updateHoverState() {
        guard let canvas, let window else { return }
        let prevHovered = canvas.hoveredDismissId
        if !canvas.annotations.isEmpty {
            let mouseScreen = NSEvent.mouseLocation
            let localMouse = CGPoint(
                x: mouseScreen.x - window.frame.origin.x,
                y: mouseScreen.y - window.frame.origin.y
            )
            let hitId = canvas.annotations.last(where: { $0.dismissRect.contains(localMouse) })?.id
            canvas.hoveredDismissId = hitId
            window.ignoresMouseEvents = (hitId == nil)
        } else {
            canvas.hoveredDismissId = nil
            window.ignoresMouseEvents = true
        }
        if canvas.hoveredDismissId != prevHovered {
            canvas.needsDisplay = true
        }
    }

    private func animationTick() {
        guard let canvas else { return }
        let now = annotationMonotonicSeconds()
        let hadPulses = !canvas.pulses.isEmpty
        canvas.pulses.removeAll { now - $0.createdAt >= $0.duration }
        if hadPulses {
            canvas.needsDisplay = true
        }
        if canvas.pulses.isEmpty {
            updateScheduling()
        }
    }

    private func expiryTick() {
        guard let canvas else { return }
        let now = annotationMonotonicSeconds()
        let prevCount = canvas.annotations.count
        canvas.annotations.removeAll { now >= $0.expiresAt }
        if canvas.annotations.count != prevCount {
            updateHoverState()
            canvas.needsDisplay = true
        }
        updateScheduling()
    }
}
