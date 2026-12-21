import AppKit
import Foundation

/// Sovereign Nocturnal K.I.T.T. Larson scanner / voice-reactive LED bar.
/// Palette locked strictly to Sovereign Nocturnal tokens:
/// - `idle`: quiet chrome track with faint sodium-amber center ember (0% CPU).
/// - `listening`: center-out electric-cyan (`#38BDF8`/`#22D3EE`) live telemetry VU bars.
/// - `thinking` / `acting`: classic sweeping sodium-amber (`#F59E0B`/`#E88B28`) Larson scanner.
/// - `confirm` / `paused` / `error`: sodium-amber alert pulse.
@MainActor
final class KittScannerView: NSView {
    enum Mode: Equatable {
        case idle
        case listening
        case thinking
        case acting
        case confirm
        case paused
        case error
    }

    private let segmentCount: Int
    private var intensities: [CGFloat]
    private var scanPos: CGFloat
    private var scanDir: CGFloat = 1.0
    private var pulsePhase: CGFloat = 0.0
    private var micLevel: CGFloat = 0.0
    nonisolated(unsafe) private var timer: Timer?

    private(set) var mode: Mode = .idle

    init(frame frameRect: NSRect, segments: Int = 15) {
        self.segmentCount = max(5, segments)
        self.intensities = Array(repeating: 0.0, count: max(5, segments))
        self.scanPos = CGFloat(max(5, segments) - 1) / 2.0
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.cornerRadius = 2.0
        layer?.backgroundColor = SN.obsidian.cgColor
        layer?.borderWidth = 1.0
        layer?.borderColor = SN.border.cgColor
        setIdleGlow()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    deinit {
        timer?.invalidate()
        timer = nil
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        if newWindow == nil {
            stopTimer()
        } else {
            switch mode {
            case .thinking, .acting, .confirm, .paused:
                startTimer()
            default:
                break
            }
        }
    }

    func setMode(_ newMode: Mode) {
        guard mode != newMode else { return }
        mode = newMode
        switch newMode {
        case .idle:
            stopTimer()
            setIdleGlow()
            needsDisplay = true
        case .listening:
            stopTimer()
            updateListeningBars(level: micLevel)
            needsDisplay = true
        case .thinking, .acting, .confirm, .paused:
            startTimer()
        case .error:
            stopTimer()
            intensities = Array(repeating: 0.85, count: segmentCount)
            needsDisplay = true
        }
    }

    func updateMicLevel(_ rmsNormalized: CGFloat) {
        let clamped = max(0, min(1, rmsNormalized))
        let prev = micLevel
        var next = clamped > prev ? (prev * 0.3 + clamped * 0.7) : (prev * 0.75 + clamped * 0.25)
        if next < 0.005 {
            next = 0
        }
        micLevel = next
        guard mode == .listening else { return }
        if abs(next - prev) >= 0.008 || (prev > 0 && next == 0) || (prev == 0 && next > 0) {
            updateListeningBars(level: next)
            needsDisplay = true
        }
    }

    private func setIdleGlow() {
        let mid = CGFloat(segmentCount - 1) / 2.0
        for i in 0..<segmentCount {
            let dist = abs(CGFloat(i) - mid)
            intensities[i] = max(0.05, 0.20 - dist * 0.04)
        }
    }

    private func updateListeningBars(level: CGFloat) {
        let mid = CGFloat(segmentCount - 1) / 2.0
        let spread = 0.55 + level * (mid + 0.85)
        for i in 0..<segmentCount {
            let dist = abs(CGFloat(i) - mid)
            if dist <= spread {
                let falloff = max(0.28, 1.0 - (dist / (spread + 0.5)) * 0.62)
                intensities[i] = min(1.0, falloff * (0.35 + level * 0.85))
            } else {
                intensities[i] = 0.08
            }
        }
    }

    private func startTimer() {
        if timer != nil { return }
        let t = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] timer in
            let keepGoing = MainActor.assumeIsolated { () -> Bool in
                guard let self else { return false }
                self.tick()
                return true
            }
            if !keepGoing {
                timer.invalidate()
            }
        }
        t.tolerance = 0.005
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    private func stopTimer() {
        timer?.invalidate()
        timer = nil
    }

    private func tick() {
        switch mode {
        case .thinking, .acting:
            let speed: CGFloat = (mode == .acting) ? 0.62 : 0.40
            let decay: CGFloat = (mode == .acting) ? 0.72 : 0.78
            scanPos += scanDir * speed
            let maxIdx = CGFloat(segmentCount - 1)
            if scanPos >= maxIdx {
                scanPos = maxIdx
                scanDir = -1.0
            } else if scanPos <= 0 {
                scanPos = 0
                scanDir = 1.0
            }
            for i in 0..<segmentCount {
                intensities[i] *= decay
                let dist = abs(CGFloat(i) - scanPos)
                if dist < 1.35 {
                    let hit = 1.0 - (dist / 1.35) * 0.55
                    intensities[i] = max(intensities[i], hit)
                }
            }
        case .confirm, .paused:
            pulsePhase += 0.14
            let wave = 0.25 + 0.65 * (0.5 + 0.5 * sin(pulsePhase))
            let mid = CGFloat(segmentCount - 1) / 2.0
            for i in 0..<segmentCount {
                let dist = abs(CGFloat(i) - mid) / mid
                intensities[i] = wave * (1.0 - dist * 0.45)
            }
        default:
            stopTimer()
        }
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let ctx = NSGraphicsContext.current?.cgContext else { return }

        let insetX: CGFloat = bounds.width < 80 ? 2.5 : 4
        let insetY: CGFloat = bounds.height < 12 ? 2.0 : 2.5
        let gap: CGFloat = bounds.width < 80 ? 1.8 : 3
        let usableW = bounds.width - insetX * 2 - gap * CGFloat(segmentCount - 1)
        let segW = max(2, usableW / CGFloat(segmentCount))
        let segH = max(2, bounds.height - insetY * 2)

        let activeColor: NSColor = switch mode {
        case .listening: SN.cyan
        case .acting, .confirm, .paused, .error: SN.amber
        case .thinking: SN.amberDeep
        case .idle: SN.chrome
        }

        let peakColor: NSColor = switch mode {
        case .listening: SN.cyanBright
        default: SN.amber
        }

        for i in 0..<segmentCount {
            let x = insetX + CGFloat(i) * (segW + gap)
            let rect = CGRect(x: x, y: insetY, width: segW, height: segH)
            let path = CGPath(roundedRect: rect, cornerWidth: 1.0, cornerHeight: 1.0, transform: nil)
            let level = intensities[i]

            ctx.saveGState()
            if level > 0.30 && mode != .idle {
                ctx.setShadow(
                    offset: .zero,
                    blur: 4.5 * level,
                    color: activeColor.withAlphaComponent(min(0.85, level * 0.75)).cgColor
                )
            }

            let fill: NSColor
            if level <= 0.12 {
                fill = SN.chrome.withAlphaComponent(0.65)
            } else if level > 0.72 {
                fill = peakColor.withAlphaComponent(0.35 + 0.65 * level)
            } else {
                fill = activeColor.withAlphaComponent(0.25 + 0.75 * level)
            }

            ctx.setFillColor(fill.cgColor)
            ctx.addPath(path)
            ctx.fillPath()
            ctx.restoreGState()
        }
    }
}
