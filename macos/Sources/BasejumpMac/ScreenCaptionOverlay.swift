import AppKit
import Foundation

/// Sovereign Nocturnal monolithic floating caption card.
/// Flat `#060709` obsidian canvas, 1px `#1A1D24` border, Unix man-page header (`BASEJUMP(1)` + cyan
/// timestamp), and richly styled left-aligned multi-line Markdown output (cyan bullets, bold ash/amber
/// highlights, monospace inline code) with smooth typewriter reveal.
/// Click-through outside the card; hovering pauses auto-fade and enables zero-focus-theft
/// click-to-copy (`COPY` or card body) and `×` dismiss.
@MainActor
final class ScreenCaptionOverlay: NSObject {
    private static let timeFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateFormat = "HH:mm:ss"
        return df
    }()

    private static let inlineListRegex = try? NSRegularExpression(
        pattern: #"(?:,\s*(?:and\s+)?|:\s+|\s+)(?=\d+[\)\.]\s)"#
    )
    private static let trailingQuestionRegex = try? NSRegularExpression(
        pattern: #"\.\s+(?=(?:Want|Would|Should|Do you|Can I)[^?]+\?$)"#
    )
    private static let numberedPrefixRegex = try? NSRegularExpression(
        pattern: #"^(\d+[\)\.])\s+(.*)$"#
    )
    private static let inlineSpanRegex = try? NSRegularExpression(
        pattern: #"`([^`]+)`|\*\*([^*]+)\*\*"#
    )

    private let panel: PassiveOverlayPanel
    private let headerTitle: NSTextField
    private let headerMeta: NSTextField
    private let copyButton: NonActivatingButton
    private let dismissButton: NonActivatingButton
    private let bodyLabel: NSTextField
    private var anchorFrame: NSRect = .zero
    private var fullAttributed: NSAttributedString = NSAttributedString()
    private var currentRawText: String = ""
    private var lastReply: (text: String, tag: String, accent: NSColor, prefixName: Bool)?
    private var revealedCount: Int = 0
    private var typeTimer: Timer?
    private var hoverTimer: Timer?
    private var fadeWorkItem: DispatchWorkItem?
    private var copyResetWorkItem: DispatchWorkItem?
    private var fadePendingDelay: TimeInterval?
    private var fadeGeneration: UInt64 = 0
    private var writeGeneration: UInt64 = 0
    private var isPausedByHover: Bool = false
    var assistantName: String = "Basejump"

    private let maxWidth: CGFloat = 640
    private let headerHeight: CGFloat = 26
    private let padH: CGFloat = 20
    private let padV: CGFloat = 14

    override init() {
        let screenFrame = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let origin = NSPoint(x: screenFrame.midX - 280, y: screenFrame.maxY - 190)

        let p = PassiveOverlayPanel(
            contentRect: NSRect(origin: origin, size: NSSize(width: 560, height: 90)),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        p.isFloatingPanel = true
        p.hidesOnDeactivate = false
        p.level = .statusBar
        p.ignoresMouseEvents = true
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary]
        p.backgroundColor = .clear
        p.isOpaque = false
        p.hasShadow = false
        p.alphaValue = 0
        self.panel = p

        // Flat obsidian frame with crisp 1px Sovereign Nocturnal border (4px architectural radius)
        let card = ClickableCardView(frame: NSRect(x: 0, y: 0, width: 560, height: 90))
        card.wantsLayer = true
        card.layer?.backgroundColor = SN.obsidian.withAlphaComponent(0.95).cgColor
        card.layer?.cornerRadius = 4
        card.layer?.borderWidth = 1
        card.layer?.borderColor = SN.border.cgColor
        card.layer?.masksToBounds = true

        // Top Unix man-page micro-header bar (`--sn-raised` + 1px `--sn-border` divider)
        let header = NSView()
        header.wantsLayer = true
        header.layer?.backgroundColor = SN.raised.cgColor
        header.translatesAutoresizingMaskIntoConstraints = false

        let hTitle = NSTextField(labelWithString: "")
        hTitle.drawsBackground = false
        hTitle.isBezeled = false
        hTitle.isEditable = false
        hTitle.lineBreakMode = .byTruncatingTail
        hTitle.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        hTitle.translatesAutoresizingMaskIntoConstraints = false
        self.headerTitle = hTitle

        let hMeta = NSTextField(labelWithString: "")
        hMeta.alignment = .right
        hMeta.font = SN.mono(size: 10.5, weight: .regular)
        hMeta.textColor = SN.cyan
        hMeta.drawsBackground = false
        hMeta.isBezeled = false
        hMeta.isEditable = false
        hMeta.setContentCompressionResistancePriority(.required, for: .horizontal)
        hMeta.translatesAutoresizingMaskIntoConstraints = false
        self.headerMeta = hMeta

        let cBtn = NonActivatingButton(title: "COPY", target: nil, action: nil)
        cBtn.isBordered = false
        cBtn.font = SN.mono(size: 9.5, weight: .semibold)
        cBtn.contentTintColor = SN.slate
        cBtn.setContentCompressionResistancePriority(.required, for: .horizontal)
        cBtn.translatesAutoresizingMaskIntoConstraints = false
        self.copyButton = cBtn

        let xBtn = NonActivatingButton(title: "×", target: nil, action: nil)
        xBtn.isBordered = false
        xBtn.font = SN.mono(size: 13.0, weight: .semibold)
        xBtn.contentTintColor = SN.slate
        xBtn.translatesAutoresizingMaskIntoConstraints = false
        self.dismissButton = xBtn

        let divider = NSView()
        divider.wantsLayer = true
        divider.layer?.backgroundColor = SN.border.cgColor
        divider.translatesAutoresizingMaskIntoConstraints = false

        header.addSubview(hTitle)
        header.addSubview(cBtn)
        header.addSubview(hMeta)
        header.addSubview(xBtn)

        // Left-aligned wrapping body text
        let body = NSTextField(wrappingLabelWithString: "")
        body.alignment = .left
        body.maximumNumberOfLines = 0
        body.usesSingleLineMode = false
        body.lineBreakMode = .byWordWrapping
        body.cell?.wraps = true
        body.cell?.isScrollable = false
        body.preferredMaxLayoutWidth = maxWidth - padH * 2
        body.drawsBackground = false
        body.isBezeled = false
        body.isEditable = false
        body.isSelectable = false
        body.translatesAutoresizingMaskIntoConstraints = false
        self.bodyLabel = body

        card.addSubview(header)
        card.addSubview(divider)
        card.addSubview(body)
        card.interactiveButtons = [xBtn, cBtn]
        p.contentView = card

        NSLayoutConstraint.activate([
            header.leadingAnchor.constraint(equalTo: card.leadingAnchor),
            header.trailingAnchor.constraint(equalTo: card.trailingAnchor),
            header.topAnchor.constraint(equalTo: card.topAnchor),
            header.heightAnchor.constraint(equalToConstant: headerHeight),

            hTitle.leadingAnchor.constraint(equalTo: header.leadingAnchor, constant: 12),
            hTitle.trailingAnchor.constraint(lessThanOrEqualTo: cBtn.leadingAnchor, constant: -8),
            hTitle.centerYAnchor.constraint(equalTo: header.centerYAnchor),

            xBtn.trailingAnchor.constraint(equalTo: header.trailingAnchor, constant: -4),
            xBtn.centerYAnchor.constraint(equalTo: header.centerYAnchor),
            xBtn.widthAnchor.constraint(equalToConstant: 24),
            xBtn.heightAnchor.constraint(equalToConstant: 24),

            hMeta.trailingAnchor.constraint(equalTo: xBtn.leadingAnchor, constant: -4),
            hMeta.centerYAnchor.constraint(equalTo: header.centerYAnchor),

            cBtn.trailingAnchor.constraint(equalTo: hMeta.leadingAnchor, constant: -10),
            cBtn.centerYAnchor.constraint(equalTo: header.centerYAnchor),
            cBtn.heightAnchor.constraint(equalToConstant: 22),

            divider.leadingAnchor.constraint(equalTo: card.leadingAnchor),
            divider.trailingAnchor.constraint(equalTo: card.trailingAnchor),
            divider.topAnchor.constraint(equalTo: header.bottomAnchor),
            divider.heightAnchor.constraint(equalToConstant: 1),

            body.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: padH),
            body.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -padH),
            body.topAnchor.constraint(equalTo: divider.bottomAnchor, constant: padV),
            body.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -padV),
        ])

        super.init()
        self.copyButton.target = self
        self.copyButton.action = #selector(handleCopyClick)
        self.dismissButton.target = self
        self.dismissButton.action = #selector(handleDismissClick)
        card.onBodyClick = { [weak self] in
            self?.handleCopyClick()
        }
    }

    var isVisible: Bool {
        panel.isVisible && panel.alphaValue > 0.05
    }

    var hasLastReply: Bool {
        lastReply != nil
    }

    func replayLast() {
        guard let last = lastReply else { return }
        write(
            last.text,
            tag: last.tag,
            accent: last.accent,
            autoFadeSeconds: 12.0,
            prefixName: last.prefixName,
            rememberForReplay: true
        )
    }

    @objc private func handleCopyClick() {
        guard !currentRawText.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(currentRawText, forType: .string)
        copyButton.title = "COPIED"
        copyButton.contentTintColor = SN.cyan

        copyResetWorkItem?.cancel()
        let gen = writeGeneration
        let resetItem = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.writeGeneration == gen else { return }
                self.copyButton.title = "COPY"
                self.copyButton.contentTintColor = SN.slate
                self.copyResetWorkItem = nil
            }
        }
        copyResetWorkItem = resetItem
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.4, execute: resetItem)
    }

    @objc private func handleDismissClick() {
        hideImmediately()
    }

    func positionBelow(_ pillFrame: NSRect) {
        anchorFrame = pillFrame
        repositionPanel(width: panel.frame.width, height: panel.frame.height)
    }

    func write(
        _ text: String,
        tag: String = "REPLY",
        accent: NSColor = SN.amber,
        autoFadeSeconds: TimeInterval? = 8.0,
        prefixName: Bool = false,
        rememberForReplay: Bool = false
    ) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            hideImmediately()
            return
        }
        currentRawText = trimmed
        if rememberForReplay {
            lastReply = (trimmed, tag, accent, prefixName)
        }
        copyButton.isHidden = false
        copyButton.title = "COPY"
        copyButton.contentTintColor = SN.slate
        dismissButton.isHidden = false
        let withName = if prefixName && !trimmed.lowercased().hasPrefix("\(assistantName.lowercased()):") {
            "**\(assistantName):** \(trimmed)"
        } else {
            trimmed
        }
        let cleaned = normalizeInlineLists(withName)

        stopTimers()
        writeGeneration &+= 1
        let gen = writeGeneration

        // Populate man-page header: `<NAME>(1)  TAG` on left, cyan `HH:MM:SS` on right
        let hdr = NSMutableAttributedString()
        hdr.append(NSAttributedString(string: assistantName.uppercased(), attributes: [
            .font: SN.mono(size: 10.5, weight: .bold),
            .foregroundColor: accent,
        ]))
        hdr.append(NSAttributedString(string: "(1)  ", attributes: [
            .font: SN.mono(size: 10.5, weight: .regular),
            .foregroundColor: SN.slate,
        ]))
        hdr.append(NSAttributedString(string: tag, attributes: [
            .font: SN.mono(size: 10.0, weight: .regular),
            .foregroundColor: SN.slate,
        ]))
        headerTitle.attributedStringValue = hdr
        headerMeta.stringValue = Self.timeFormatter.string(from: Date())

        let styled = renderMarkdown(cleaned)
        fullAttributed = styled
        revealedCount = 0

        let (boxW, boxH) = measureBox(for: styled)
        bodyLabel.preferredMaxLayoutWidth = boxW - padH * 2
        repositionPanel(width: boxW, height: boxH)

        bodyLabel.attributedStringValue = NSAttributedString()
        snapAlpha(1.0)
        panel.ignoresMouseEvents = !panel.frame.contains(NSEvent.mouseLocation)
        panel.orderFrontRegardless()
        startHoverMonitor()

        let totalLen = styled.length
        let stepSize = max(2, totalLen / 38)

        let effectiveFade: TimeInterval? = autoFadeSeconds.map { base in
            let words = cleaned.split(whereSeparator: \.isWhitespace).count
            let readingTime = Double(words) * 0.34 + 5.0
            return max(base, min(20.0, readingTime))
        }

        let timer = Timer(timeInterval: 0.016, repeats: true) { [weak self] t in
            let keepGoing = MainActor.assumeIsolated { () -> Bool in
                guard let self, self.writeGeneration == gen else {
                    return false
                }
                let currentLen = self.fullAttributed.length
                self.revealedCount = min(currentLen, self.revealedCount + stepSize)
                let safeLen = max(0, min(self.revealedCount, currentLen))
                let slice = self.fullAttributed.attributedSubstring(
                    from: NSRange(location: 0, length: safeLen)
                )
                self.bodyLabel.attributedStringValue = slice
                if safeLen >= currentLen {
                    self.typeTimer = nil
                    if let delay = effectiveFade {
                        self.scheduleFade(after: delay)
                    }
                    return false
                }
                return true
            }
            if !keepGoing {
                t.invalidate()
            }
        }
        RunLoop.main.add(timer, forMode: .common)
        typeTimer = timer
    }

    func hideImmediately() {
        writeGeneration &+= 1
        stopTimers()
        panel.ignoresMouseEvents = true
        snapAlpha(0)
        panel.orderOut(nil)
    }

    /// Renders an instant, zero-focus-theft Sovereign Nocturnal confirmation card (`BASEJUMP(1) DECIDE`).
    /// Approved/denied via `Return` / `Esc` or voice `"yes"` / `"no"`.
    func showConfirm(summary: String, reason: String, target: String?) {
        writeGeneration &+= 1
        stopTimers()
        currentRawText = ""
        copyButton.isHidden = true
        dismissButton.isHidden = true
        panel.ignoresMouseEvents = true

        let hdr = NSMutableAttributedString()
        hdr.append(NSAttributedString(string: assistantName.uppercased(), attributes: [
            .font: SN.mono(size: 10.5, weight: .bold),
            .foregroundColor: SN.amber,
        ]))
        hdr.append(NSAttributedString(string: "(1)  ", attributes: [
            .font: SN.mono(size: 10.5, weight: .regular),
            .foregroundColor: SN.slate,
        ]))
        hdr.append(NSAttributedString(string: "DECIDE", attributes: [
            .font: SN.mono(size: 10.5, weight: .bold),
            .foregroundColor: SN.amber,
        ]))
        headerTitle.attributedStringValue = hdr
        headerMeta.stringValue = "30s"

        let out = NSMutableAttributedString()
        let para = NSMutableParagraphStyle()
        para.alignment = .left
        para.lineBreakMode = .byWordWrapping
        para.lineSpacing = 4.5
        para.paragraphSpacing = 7

        out.append(NSAttributedString(string: "\(summary)\n", attributes: [
            .font: SN.body(size: 16.5, weight: .semibold),
            .foregroundColor: SN.amber,
            .paragraphStyle: para,
        ]))
        out.append(NSAttributedString(string: "\(reason)\n", attributes: [
            .font: SN.body(size: 15.0, weight: .regular),
            .foregroundColor: SN.ash,
            .paragraphStyle: para,
        ]))
        if let target, !target.isEmpty {
            let trimmed = String(target.prefix(140))
            out.append(NSAttributedString(string: " \(trimmed) \n", attributes: [
                .font: SN.mono(size: 12.5, weight: .regular),
                .foregroundColor: SN.cyan,
                .backgroundColor: SN.raised,
                .paragraphStyle: para,
            ]))
        }

        let cuePara = NSMutableParagraphStyle()
        cuePara.alignment = .left
        cuePara.paragraphSpacingBefore = 4
        out.append(NSAttributedString(string: "Return", attributes: [
            .font: SN.mono(size: 12.5, weight: .bold),
            .foregroundColor: SN.amber,
            .paragraphStyle: cuePara,
        ]))
        out.append(NSAttributedString(string: " allow   ·   ", attributes: [
            .font: SN.mono(size: 12.0, weight: .regular),
            .foregroundColor: SN.slate,
            .paragraphStyle: cuePara,
        ]))
        out.append(NSAttributedString(string: "Esc", attributes: [
            .font: SN.mono(size: 12.5, weight: .bold),
            .foregroundColor: SN.amber,
            .paragraphStyle: cuePara,
        ]))
        out.append(NSAttributedString(string: " deny   ·   or say ", attributes: [
            .font: SN.mono(size: 12.0, weight: .regular),
            .foregroundColor: SN.slate,
            .paragraphStyle: cuePara,
        ]))
        out.append(NSAttributedString(string: "yes / no", attributes: [
            .font: SN.mono(size: 12.0, weight: .bold),
            .foregroundColor: SN.cyan,
            .paragraphStyle: cuePara,
        ]))

        let (boxW, boxH) = measureBox(for: out)
        bodyLabel.preferredMaxLayoutWidth = boxW - padH * 2
        repositionPanel(width: boxW, height: boxH)
        bodyLabel.attributedStringValue = out
        snapAlpha(1.0)
        panel.orderFrontRegardless()
    }

    /// If a model emits an inline numbered list like `"You have 3 tasks: 1) Foo, 2) Bar, 3) Baz."`
    /// without newlines, split it cleanly into separate lines so it reads like a real list.
    private func normalizeInlineLists(_ raw: String) -> String {
        if raw.contains("\n") {
            return raw
        }
        let hasInline12 = (raw.contains("1) ") && raw.contains("2) "))
            || (raw.contains(" 1. ") && raw.contains(" 2. "))
        guard hasInline12 else { return raw }

        var s = raw
        if let re = Self.inlineListRegex {
            let range = NSRange(s.startIndex..<s.endIndex, in: s)
            s = re.stringByReplacingMatches(in: s, range: range, withTemplate: "\n")
        }
        if let qRe = Self.trailingQuestionRegex {
            let range = NSRange(s.startIndex..<s.endIndex, in: s)
            s = qRe.stringByReplacingMatches(in: s, range: range, withTemplate: ".\n\n")
        }
        return s
    }

    /// Formats plain/Markdown text using Sovereign Nocturnal typography & color tokens.
    private func renderMarkdown(_ text: String) -> NSAttributedString {
        let out = NSMutableAttributedString()
        let lines = text.components(separatedBy: "\n")

        let bodyFont = SN.body(size: 16.0, weight: .regular)
        let boldFont = SN.body(size: 16.0, weight: .semibold)
        let monoFont = SN.mono(size: 14.5, weight: .regular)
        let markerFont = SN.mono(size: 14.5, weight: .bold)

        for (idx, rawLine) in lines.enumerated() {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            let isLast = (idx == lines.count - 1)

            if line.isEmpty {
                if !isLast {
                    out.append(NSAttributedString(string: "\n", attributes: [
                        .font: SN.body(size: 7.0),
                    ]))
                }
                continue
            }

            let para = NSMutableParagraphStyle()
            para.alignment = .left
            para.lineBreakMode = .byWordWrapping
            para.lineSpacing = 4.5
            para.paragraphSpacing = isLast ? 0 : 7

            // Detect list prefix (`- `, `• `, `* `, `1. `, `1) `)
            var marker: String?
            var content = line
            if line.hasPrefix("- ") || line.hasPrefix("• ") || line.hasPrefix("* ") {
                marker = "▸ "
                content = String(line.dropFirst(2))
            } else if let m = matchNumberedPrefix(line) {
                marker = m.prefix
                content = m.rest
            }

            if let m = marker {
                para.firstLineHeadIndent = 2
                para.headIndent = 24
                para.paragraphSpacing = isLast ? 0 : 5
                out.append(NSAttributedString(string: m, attributes: [
                    .font: markerFont,
                    .foregroundColor: SN.cyan,
                    .paragraphStyle: para,
                ]))
            }

            appendInlineFormatted(
                content,
                to: out,
                bodyFont: bodyFont,
                boldFont: boldFont,
                monoFont: monoFont,
                para: para
            )

            if !isLast {
                out.append(NSAttributedString(string: "\n", attributes: [
                    .font: bodyFont,
                    .paragraphStyle: para,
                ]))
            }
        }

        return out
    }

    private func matchNumberedPrefix(_ line: String) -> (prefix: String, rest: String)? {
        guard let re = Self.numberedPrefixRegex else { return nil }
        let ns = line as NSString
        guard let m = re.firstMatch(in: line, range: NSRange(location: 0, length: ns.length)) else {
            return nil
        }
        let num = ns.substring(with: m.range(at: 1))
        let rest = ns.substring(with: m.range(at: 2))
        return ("\(num) ", rest)
    }

    private func appendInlineFormatted(
        _ text: String,
        to out: NSMutableAttributedString,
        bodyFont: NSFont,
        boldFont: NSFont,
        monoFont: NSFont,
        para: NSParagraphStyle
    ) {
        guard let re = Self.inlineSpanRegex else {
            out.append(NSAttributedString(string: text, attributes: [
                .font: bodyFont,
                .foregroundColor: SN.ash,
                .paragraphStyle: para,
            ]))
            return
        }

        let ns = text as NSString
        let matches = re.matches(in: text, range: NSRange(location: 0, length: ns.length))
        var cursor = 0

        for m in matches {
            if m.range.location > cursor {
                let plain = ns.substring(with: NSRange(location: cursor, length: m.range.location - cursor))
                out.append(NSAttributedString(string: plain, attributes: [
                    .font: bodyFont,
                    .foregroundColor: SN.ash,
                    .paragraphStyle: para,
                ]))
            }
            if m.range(at: 1).location != NSNotFound {
                let code = ns.substring(with: m.range(at: 1))
                out.append(NSAttributedString(string: " \(code) ", attributes: [
                    .font: monoFont,
                    .foregroundColor: SN.cyan,
                    .backgroundColor: SN.raised,
                    .paragraphStyle: para,
                ]))
            } else if m.range(at: 2).location != NSNotFound {
                let bold = ns.substring(with: m.range(at: 2))
                out.append(NSAttributedString(string: bold, attributes: [
                    .font: boldFont,
                    .foregroundColor: SN.amber,
                    .paragraphStyle: para,
                ]))
            }
            cursor = m.range.location + m.range.length
        }

        if cursor < ns.length {
            let tail = ns.substring(from: cursor)
            out.append(NSAttributedString(string: tail, attributes: [
                .font: bodyFont,
                .foregroundColor: SN.ash,
                .paragraphStyle: para,
            ]))
        }
    }

    private func measureBox(for attributed: NSAttributedString) -> (CGFloat, CGFloat) {
        let screenH = NSScreen.main?.visibleFrame.height ?? 900
        let maxBoxH = screenH * 0.68
        let maxTextW = maxWidth - padH * 2

        let rect = attributed.boundingRect(
            with: NSSize(width: maxTextW, height: .greatestFiniteMagnitude),
            options: [.usesLineFragmentOrigin, .usesFontLeading]
        )
        let boxW = min(maxWidth, max(280, ceil(rect.width) + padH * 2 + 12))

        bodyLabel.attributedStringValue = attributed
        bodyLabel.preferredMaxLayoutWidth = boxW - padH * 2
        let cellSize = bodyLabel.cell?.cellSize(
            forBounds: NSRect(x: 0, y: 0, width: boxW - padH * 2, height: maxBoxH)
        ) ?? rect.size

        let contentH = ceil(max(rect.height, cellSize.height))
        let totalH = min(maxBoxH, max(68, headerHeight + 1 + padV * 2 + contentH + 6))
        return (boxW, totalH)
    }

    private func repositionPanel(width: CGFloat, height: CGFloat) {
        let targetScreen = NSScreen.screens.first(where: { $0.frame.contains(anchorFrame.origin) })
            ?? NSScreen.main
            ?? NSScreen.screens.first
        let visible = targetScreen?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)

        var origin: NSPoint
        if anchorFrame != .zero && visible.intersects(anchorFrame.insetBy(dx: -80, dy: -80)) {
            origin = NSPoint(
                x: anchorFrame.midX - width / 2,
                y: anchorFrame.minY - height - 10
            )
        } else {
            origin = NSPoint(
                x: visible.midX - width / 2,
                y: visible.maxY - height - 66
            )
        }

        let margin: CGFloat = 8
        let minX = visible.minX + margin
        let maxX = max(minX, visible.maxX - width - margin)
        let minY = visible.minY + margin
        let maxY = max(minY, visible.maxY - height - margin)
        origin.x = min(max(origin.x, minX), maxX)
        origin.y = min(max(origin.y, minY), maxY)

        panel.setFrame(NSRect(origin: origin, size: NSSize(width: width, height: height)), display: true)
    }

    private func snapAlpha(_ alpha: CGFloat) {
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = 0
            panel.animator().alphaValue = alpha
        }
        panel.alphaValue = alpha
    }

    private func startHoverMonitor() {
        hoverTimer?.invalidate()
        let gen = writeGeneration
        let t = Timer(timeInterval: 0.10, repeats: true) { [weak self] timer in
            let keepGoing = MainActor.assumeIsolated { () -> Bool in
                guard let self, self.writeGeneration == gen else {
                    return false
                }
                guard self.panel.isVisible else { return true }
                let mouse = NSEvent.mouseLocation
                let insideCard = self.panel.frame.contains(mouse)
                // Accept clicks anywhere inside the card (body -> copy, × -> dismiss) without stealing focus;
                // stay 100% click-through everywhere outside the card.
                self.panel.ignoresMouseEvents = !insideCard

                if insideCard {
                    if !self.isPausedByHover {
                        self.isPausedByHover = true
                        self.fadeGeneration &+= 1
                        self.fadeWorkItem?.cancel()
                        self.fadeWorkItem = nil
                        self.snapAlpha(1.0)
                    }
                } else if self.isPausedByHover {
                    self.isPausedByHover = false
                    if self.fadePendingDelay != nil && self.typeTimer == nil {
                        self.scheduleFade(after: 3.5)
                    }
                }
                return true
            }
            if !keepGoing {
                timer.invalidate()
            }
        }
        t.tolerance = 0.02
        RunLoop.main.add(t, forMode: .common)
        hoverTimer = t
    }

    private func scheduleFade(after delay: TimeInterval) {
        fadePendingDelay = delay
        if isPausedByHover {
            return
        }
        fadeWorkItem?.cancel()
        fadeGeneration &+= 1
        let gen = fadeGeneration
        let wGen = writeGeneration

        let item = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self,
                      self.writeGeneration == wGen,
                      self.fadeGeneration == gen,
                      !self.isPausedByHover
                else { return }
                NSAnimationContext.runAnimationGroup({ ctx in
                    ctx.duration = 0.65
                    self.panel.animator().alphaValue = 0
                }, completionHandler: { [weak self] in
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            guard let self,
                                  self.writeGeneration == wGen,
                                  self.fadeGeneration == gen,
                                  !self.isPausedByHover,
                                  self.panel.alphaValue < 0.05
                            else { return }
                            self.stopTimers()
                            self.panel.ignoresMouseEvents = true
                            self.panel.orderOut(nil)
                        }
                    }
                })
            }
        }
        fadeWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
    }

    private func stopTimers() {
        fadeGeneration &+= 1
        typeTimer?.invalidate()
        typeTimer = nil
        hoverTimer?.invalidate()
        hoverTimer = nil
        fadeWorkItem?.cancel()
        fadeWorkItem = nil
        copyResetWorkItem?.cancel()
        copyResetWorkItem = nil
        fadePendingDelay = nil
        isPausedByHover = false
    }
}

/// Non-activating overlay panel that never becomes key or main (zero focus theft).
final class PassiveOverlayPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

private final class NonActivatingButton: NSButton {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
        true
    }
}

private final class ClickableCardView: NSView {
    var onBodyClick: (() -> Void)?
    var interactiveButtons: [NSButton] = []

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
        true
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard bounds.contains(point) else { return nil }
        for btn in interactiveButtons where !btn.isHidden {
            let local = convert(point, to: btn)
            if btn.bounds.contains(local) {
                return btn
            }
        }
        return self
    }

    override func mouseDown(with event: NSEvent) {
        onBodyClick?()
    }
}
