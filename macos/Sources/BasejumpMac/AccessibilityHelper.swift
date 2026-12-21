import AppKit
import ApplicationServices
import CoreGraphics
import Darwin
import Foundation

struct NormalizedRect: Codable {
    let x: Double
    let y: Double
    let width: Double
    let height: Double
}

struct AxFocusSummaryPayload: Codable {
    let app_name: String
    let app_id: String
    let window_title: String
    let focused_role: String?
    let focused_title: String?
    let url: String?
}

struct AxElementPayload: Codable {
    let role: String
    let title: String
    let description: String
}

struct UiQueryPayload: Decodable {
    let role: String?
    let query: String?
    let limit: Int?
}

struct UiElementPayload: Codable {
    let id: String
    let role: String
    let label: String
    let value: String?
    let state: String?
    let x: Double
    let y: Double
    let width: Double
    let height: Double
}

struct UiActItemResultPayload: Codable {
    let id: String
    let ok: Bool
    let method: String
    let value_after: String?
    let error: String?
}

private struct CachedAxNode {
    let element: AXUIElement
    let role: String
    let center: CGPoint
}

private final class AxSnapshotStore: @unchecked Sendable {
    let lock = NSLock()
    var enhancedPids: Set<pid_t> = []
    var nodes: [String: CachedAxNode] = [:]
}

/// Fast Accessibility helpers: O(1) focus/point queries on the capture hot path, plus
/// bounded on-demand WCAG/ARIA tree snapshots (`ui_elements`) and batch actuation (`ui_act`).
enum AccessibilityHelper {
    private static let store = AxSnapshotStore()

    private static let chromiumBundlePrefixes = [
        "com.google.Chrome",
        "com.brave.Browser",
        "company.thebrowser.Browser",
        "com.microsoft.edgemac",
        "org.chromium.Chromium",
        "com.vivaldi.Vivaldi",
        "com.operasoftware.Opera",
    ]

    private static let genericControlLabels: Set<String> = [
        "",
        "select",
        "select conversation",
        "select message",
        "select email",
        "select row",
        "select item",
        "checkbox",
        "toggle",
    ]

    static func isTrusted() -> Bool {
        AXIsProcessTrusted()
    }

    /// Releases cached AXUIElement references between turns or on macOS sleep.
    static func clearSnapshot() {
        store.lock.lock()
        store.nodes.removeAll()
        store.lock.unlock()
    }

    /// Reads frontmost app, active window title, focused element summary, and any focused
    /// AXSecureTextField bounding rect normalized to the given display frame.
    static func captureFocusAndRedactions(displayFrame: CGRect) -> (AxFocusSummaryPayload?, [NormalizedRect]) {
        guard let frontApp = NSWorkspace.shared.frontmostApplication else {
            return (nil, [])
        }
        let appName = frontApp.localizedName ?? ""
        let bundleId = frontApp.bundleIdentifier ?? ""

        var windowTitle = ""
        var focusedRole: String?
        var focusedTitle: String?
        var redactRects: [NormalizedRect] = []

        if AXIsProcessTrusted() {
            let appElem = AXUIElementCreateApplication(frontApp.processIdentifier)
            AXUIElementSetMessagingTimeout(appElem, 0.35)
            if let win = copyElementAttr(appElem, kAXFocusedWindowAttribute as CFString) {
                AXUIElementSetMessagingTimeout(win, 0.35)
                windowTitle = copyStringAttr(win, kAXTitleAttribute as CFString) ?? ""
            }

            if let focused = copyElementAttr(appElem, kAXFocusedUIElementAttribute as CFString) {
                AXUIElementSetMessagingTimeout(focused, 0.35)
                let role = copyStringAttr(focused, kAXRoleAttribute as CFString)
                let subrole = copyStringAttr(focused, kAXSubroleAttribute as CFString)
                focusedRole = subrole ?? role
                focusedTitle = copyStringAttr(focused, kAXTitleAttribute as CFString)
                    ?? copyStringAttr(focused, kAXDescriptionAttribute as CFString)

                if isSecureField(focused) {
                    if let frame = copyRectAttr(focused),
                       let norm = normalizeRect(frame, in: displayFrame)
                    {
                        redactRects.append(norm)
                    } else if let win = copyElementAttr(appElem, kAXFocusedWindowAttribute as CFString) {
                        AXUIElementSetMessagingTimeout(win, 0.35)
                        if let winFrame = copyRectAttr(win),
                           let norm = normalizeRect(winFrame, in: displayFrame)
                        {
                            // Fail-closed: if secure field bounds are unavailable, redact the active window.
                            redactRects.append(norm)
                        }
                    }
                }
            }
        }

        let summary = AxFocusSummaryPayload(
            app_name: appName,
            app_id: bundleId,
            window_title: windowTitle,
            focused_role: focusedRole,
            focused_title: focusedTitle,
            url: nil
        )
        return (summary, redactRects)
    }

    /// 1ms pre-click Accessibility inspection at a global Quartz logical coordinate.
    static func inspectPoint(x: Double, y: Double) -> AxElementPayload? {
        guard AXIsProcessTrusted() else { return nil }
        if let frontApp = NSWorkspace.shared.frontmostApplication {
            let pid = frontApp.processIdentifier
            let appElem = AXUIElementCreateApplication(pid)
            AXUIElementSetMessagingTimeout(appElem, 0.35)
            ensureBrowserAccessibilityEnabled(
                appElem: appElem,
                pid: pid,
                bundleId: frontApp.bundleIdentifier ?? ""
            )
        }
        let systemWide = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(systemWide, 0.35)
        var elemRef: AXUIElement?
        let err = AXUIElementCopyElementAtPosition(systemWide, Float(x), Float(y), &elemRef)
        guard err == .success, let elem = elemRef else { return nil }
        AXUIElementSetMessagingTimeout(elem, 0.35)

        let role = copyStringAttr(elem, kAXRoleAttribute as CFString) ?? ""
        let title = copyStringAttr(elem, kAXTitleAttribute as CFString) ?? ""
        let desc = copyStringAttr(elem, kAXDescriptionAttribute as CFString)
            ?? copyStringAttr(elem, kAXHelpAttribute as CFString)
            ?? ""
        if role.isEmpty && title.isEmpty && desc.isEmpty {
            return nil
        }
        return AxElementPayload(role: role, title: title, description: desc)
    }

    /// Walks the frontmost window's Accessibility/WCAG tree (waking Chrome/Electron's lazy
    /// `AXEnhancedUserInterface` on demand) and caches live `AXUIElement` handles by short ID.
    static func queryUiElements(_ query: UiQueryPayload, includeOffscreen: Bool = false) -> [UiElementPayload] {
        guard AXIsProcessTrusted(),
              let frontApp = NSWorkspace.shared.frontmostApplication
        else {
            return []
        }

        let pid = frontApp.processIdentifier
        let bundleId = frontApp.bundleIdentifier ?? ""
        let appElem = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(appElem, 0.35)

        ensureBrowserAccessibilityEnabled(appElem: appElem, pid: pid, bundleId: bundleId)

        guard let rootWin = copyElementAttr(appElem, kAXFocusedWindowAttribute as CFString)
            ?? copyElementArrayAttr(appElem, kAXWindowsAttribute as CFString).first
        else {
            return []
        }

        let winFrame = copyRectAttr(rootWin)
        let paddedWinFrame = includeOffscreen ? nil : winFrame?.insetBy(dx: -40, dy: -40)

        let roleFilter = query.role?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let includeRows = roleFilter == "row"
        let tokens: [String] = (query.query ?? "")
            .lowercased()
            .split(whereSeparator: { $0.isWhitespace })
            .map(String.init)
        let maxResults = max(1, min(includeOffscreen ? 400 : 200, query.limit ?? 80))

        // Bounded DFS keeps tree inspection under ~250ms even on massive web apps.
        let deadline = CFAbsoluteTimeGetCurrent() + (includeOffscreen ? 2.5 : 0.30)
        let maxNodesVisited = includeOffscreen ? 20_000 : 3200
        let maxDepth = 26

        struct RawMatch {
            let element: AXUIElement
            let role: String
            let label: String
            let value: String?
            let state: String?
            let frame: CGRect
        }

        var stack: [(AXUIElement, Int, AXUIElement?)] = [(rootWin, 0, nil)]
        var matches: [RawMatch] = []
        var visited = 0

        while let (node, depth, enclosingRow) = stack.popLast() {
            visited += 1
            if visited > maxNodesVisited || CFAbsoluteTimeGetCurrent() > deadline {
                break
            }

            let axRole = copyStringAttr(node, kAXRoleAttribute as CFString) ?? ""
            let axSubrole = copyStringAttr(node, kAXSubroleAttribute as CFString) ?? ""

            // Security fence: never read or descend into secure/password fields.
            if axRole == "AXSecureTextField" || axSubrole == "AXSecureTextField" {
                continue
            }

            if copyBoolAttr(node, "AXHidden" as CFString) == true {
                continue
            }

            let nodeFrame = copyRectAttr(node)
            if let clip = paddedWinFrame,
               let f = nodeFrame,
               f.width > 1,
               f.height > 1,
               !f.intersects(clip)
            {
                // Skip off-screen scrolled containers and their descendants.
                continue
            }

            let nextRow: AXUIElement?
            if axRole == "AXRow" || (axRole == "AXGroup" && (nodeFrame?.height ?? 999) <= 140 && (nodeFrame?.width ?? 0) >= 200) {
                nextRow = node
            } else {
                nextRow = enclosingRow
            }

            if let wcagRole = normalizeWcagRole(axRole: axRole, axSubrole: axSubrole, includeRows: includeRows),
               let f = nodeFrame,
               f.width >= 4,
               f.height >= 4
            {
                let roleOk = roleFilter == nil || roleFilter == wcagRole
                if roleOk {
                    var label = extractAccessibleLabel(
                        node: node,
                        wcagRole: wcagRole,
                        enclosingRow: enclosingRow
                    )
                    if label.count > 140 {
                        label = String(label.prefix(137)) + "..."
                    }
                    let val = extractValue(node: node, wcagRole: wcagRole)
                    let st = extractState(node: node)

                    let queryOk: Bool
                    if tokens.isEmpty {
                        queryOk = true
                    } else {
                        let hay = "\(wcagRole) \(label) \(val ?? "") \(st ?? "")".lowercased()
                        queryOk = tokens.allSatisfy { hay.contains($0) }
                    }

                    // Skip completely unnamed non-input controls unless explicitly filtered by role
                    if queryOk && (!label.isEmpty || wcagRole == "textbox" || wcagRole == "checkbox") {
                        matches.append(RawMatch(
                            element: node,
                            role: wcagRole,
                            label: label,
                            value: val,
                            state: st,
                            frame: f
                        ))
                        if matches.count >= maxResults * 2 {
                            break
                        }
                    }
                }
            }

            if depth < maxDepth {
                let children = copyElementArrayAttr(node, kAXChildrenAttribute as CFString)
                if !children.isEmpty {
                    // Push in reverse so DFS visits top-to-bottom / left-to-right document order.
                    for child in children.reversed() {
                        stack.append((child, depth + 1, nextRow))
                    }
                }
            }
        }

        // Deduplicate near-identical overlapping controls and assign short IDs (`e1`, `e2`, ...).
        var payloads: [UiElementPayload] = []
        var newCache: [String: CachedAxNode] = [:]
        var seenKeys: Set<String> = []

        for m in matches {
            let cx = Double(m.frame.midX)
            let cy = Double(m.frame.midY)
            let dedupKey = "\(m.role)|\(Int(cx / 6))|\(Int(cy / 6))|\(m.label)"
            if seenKeys.contains(dedupKey) {
                continue
            }
            seenKeys.insert(dedupKey)

            let id = "e\(payloads.count + 1)"
            newCache[id] = CachedAxNode(
                element: m.element,
                role: m.role,
                center: CGPoint(x: cx, y: cy)
            )
            payloads.append(UiElementPayload(
                id: id,
                role: m.role,
                label: m.label,
                value: m.value,
                state: m.state,
                x: cx,
                y: cy,
                width: Double(m.frame.width),
                height: Double(m.frame.height)
            ))
            if payloads.count >= maxResults {
                break
            }
        }

        store.lock.lock()
        store.nodes = newCache
        store.lock.unlock()

        return payloads
    }

    /// Executes a batch of WCAG/AX element actions (`press`, `click`, `focus`) against the latest
    /// `queryUiElements` snapshot. For `press`, attempts zero-cursor `AXPress` first and
    /// automatically falls back to an exact-center `CGEvent` click if `AXPress` fails or does not
    /// flip a checkbox/switch/radio's state.
    static func actUiElements(
        ids: [String],
        action: String,
        killSwitch: KillSwitch
    ) throws -> [UiActItemResultPayload] {
        var results: [UiActItemResultPayload] = []

        for (index, id) in ids.enumerated() {
            if killSwitch.isAborted {
                throw InputError.aborted
            }

            store.lock.lock()
            let cached = store.nodes[id]
            store.lock.unlock()

            guard let cached else {
                results.append(UiActItemResultPayload(
                    id: id,
                    ok: false,
                    method: "error",
                    value_after: nil,
                    error: "unknown element id '\(id)' (call ui_elements first)"
                ))
                continue
            }

            let isToggle = cached.role == "checkbox" || cached.role == "switch" || cached.role == "radio"
            let valueBefore = isToggle ? extractValue(node: cached.element, wcagRole: cached.role) : nil
            let liveCenter = copyRectAttr(cached.element).map { CGPoint(x: $0.midX, y: $0.midY) } ?? cached.center

            switch action {
            case "click":
                try performCenterClick(at: liveCenter, killSwitch: killSwitch)
                usleep(25_000)
                let after = isToggle ? extractValue(node: cached.element, wcagRole: cached.role) : nil
                results.append(UiActItemResultPayload(
                    id: id,
                    ok: true,
                    method: "click",
                    value_after: after,
                    error: nil
                ))

            case "focus":
                let err = AXUIElementSetAttributeValue(
                    cached.element,
                    kAXFocusedAttribute as CFString,
                    kCFBooleanTrue
                )
                if err == .success {
                    results.append(UiActItemResultPayload(
                        id: id,
                        ok: true,
                        method: "ax_focus",
                        value_after: nil,
                        error: nil
                    ))
                } else {
                    try performCenterClick(at: liveCenter, killSwitch: killSwitch)
                    results.append(UiActItemResultPayload(
                        id: id,
                        ok: true,
                        method: "click_fallback",
                        value_after: nil,
                        error: nil
                    ))
                }

            default: // "press"
                let err = AXUIElementPerformAction(cached.element, kAXPressAction as CFString)
                if err == .success {
                    if isToggle {
                        usleep(18_000)
                        let after = extractValue(node: cached.element, wcagRole: cached.role)
                        if after != valueBefore {
                            results.append(UiActItemResultPayload(
                                id: id,
                                ok: true,
                                method: "ax_press",
                                value_after: after,
                                error: nil
                            ))
                        } else {
                            // Custom React/web checkbox ignored AXPress -> fall back to exact center click.
                            try performCenterClick(at: liveCenter, killSwitch: killSwitch)
                            usleep(25_000)
                            let afterClick = extractValue(node: cached.element, wcagRole: cached.role)
                            results.append(UiActItemResultPayload(
                                id: id,
                                ok: true,
                                method: "click_fallback",
                                value_after: afterClick,
                                error: nil
                            ))
                        }
                    } else {
                        results.append(UiActItemResultPayload(
                            id: id,
                            ok: true,
                            method: "ax_press",
                            value_after: nil,
                            error: nil
                        ))
                    }
                } else {
                    try performCenterClick(at: liveCenter, killSwitch: killSwitch)
                    usleep(25_000)
                    let afterClick = isToggle ? extractValue(node: cached.element, wcagRole: cached.role) : nil
                    results.append(UiActItemResultPayload(
                        id: id,
                        ok: true,
                        method: "click_fallback",
                        value_after: afterClick,
                        error: nil
                    ))
                }
            }

            if index + 1 < ids.count {
                usleep(20_000)
            }
        }

        return results
    }

    private static func performCenterClick(at pt: CGPoint, killSwitch: KillSwitch) throws {
        killSwitch.setGuiActuating(true)
        defer { killSwitch.setGuiActuating(false) }
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                AnnotationOverlay.shared.flashClickReticle(quartzPoint: pt)
            }
        }
        try InputExecutor.performClick(at: pt, button: "left", count: 1, killSwitch: killSwitch)
    }

    private static func ensureBrowserAccessibilityEnabled(
        appElem: AXUIElement,
        pid: pid_t,
        bundleId: String
    ) {
        let lower = bundleId.lowercased()
        let isChromiumOrElectron = chromiumBundlePrefixes.contains(where: { bundleId.hasPrefix($0) })
            || lower.contains("electron")
            || lower.contains("vscode")
            || lower.contains("slack")
            || lower.contains("linear")
            || lower.contains("discord")
            || lower.contains("notion")
        guard isChromiumOrElectron else { return }

        store.lock.lock()
        if store.enhancedPids.count > 32 {
            store.enhancedPids = store.enhancedPids.filter { existingPid in
                kill(existingPid, 0) == 0 || errno != ESRCH
            }
        }
        let alreadyEnabled = store.enhancedPids.contains(pid)
        if !alreadyEnabled {
            store.enhancedPids.insert(pid)
        }
        store.lock.unlock()

        _ = AXUIElementSetAttributeValue(
            appElem,
            "AXEnhancedUserInterface" as CFString,
            kCFBooleanTrue
        )
        _ = AXUIElementSetAttributeValue(
            appElem,
            "AXManualAccessibility" as CFString,
            kCFBooleanTrue
        )
        if !alreadyEnabled {
            // Give Chromium/Electron one beat on first activation to materialize AXWebArea.
            usleep(120_000)
        }
    }

    private static func normalizeWcagRole(
        axRole: String,
        axSubrole: String,
        includeRows: Bool
    ) -> String? {
        switch axRole {
        case "AXCheckBox":
            if axSubrole == "AXSwitch" || axSubrole == "AXToggle" {
                return "switch"
            }
            return "checkbox"
        case "AXButton", "AXPopUpButton", "AXMenuButton":
            return "button"
        case "AXRadioButton":
            if axSubrole == "AXTabButton" {
                return "tab"
            }
            return "radio"
        case "AXTab":
            return "tab"
        case "AXLink":
            return "link"
        case "AXTextField", "AXTextArea", "AXSearchField":
            return "textbox"
        case "AXComboBox":
            return "combobox"
        case "AXMenuItem":
            return "menuitem"
        case "AXRow":
            return includeRows ? "row" : nil
        default:
            return nil
        }
    }

    private static func extractAccessibleLabel(
        node: AXUIElement,
        wcagRole: String,
        enclosingRow: AXUIElement?
    ) -> String {
        let direct = firstNonEmpty([
            copyStringAttr(node, kAXTitleAttribute as CFString),
            copyStringAttr(node, kAXDescriptionAttribute as CFString),
            copyStringAttr(node, kAXHelpAttribute as CFString),
            copyStringAttr(node, "AXPlaceholderValue" as CFString),
        ])

        var label = direct
        if label.isEmpty && (wcagRole == "button" || wcagRole == "link" || wcagRole == "tab" || wcagRole == "menuitem" || wcagRole == "row") {
            label = collectInlineText(from: node, maxChars: 100)
        }

        // In Gmail / Proton Mail, row checkboxes often have empty or generic "Select" labels
        // while sender + subject sit in sibling AXStaticText inside the enclosing row/group.
        let lowered = label.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if genericControlLabels.contains(lowered),
           (wcagRole == "checkbox" || wcagRole == "switch" || wcagRole == "radio" || wcagRole == "button"),
           let row = enclosingRow
        {
            let rowContext = collectInlineText(from: row, maxChars: 110)
            if !rowContext.isEmpty {
                if label.isEmpty {
                    label = rowContext
                } else {
                    label = "\(label) — \(rowContext)"
                }
            }
        }

        return label
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\\s+", with: " ", options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func collectInlineText(from root: AXUIElement, maxChars: Int) -> String {
        var snippets: [String] = []
        var totalLen = 0
        var queue: [(AXUIElement, Int)] = [(root, 0)]
        var visited = 0

        while !queue.isEmpty && visited < 48 && totalLen < maxChars {
            let (cur, depth) = queue.removeFirst()
            visited += 1

            let role = copyStringAttr(cur, kAXRoleAttribute as CFString) ?? ""
            if role == "AXSecureTextField" { continue }

            if role == "AXStaticText" || role == "AXLink" || role == "AXHeading" {
                let txt = firstNonEmpty([
                    copyStringAttr(cur, kAXValueAttribute as CFString),
                    copyStringAttr(cur, kAXTitleAttribute as CFString),
                    copyStringAttr(cur, kAXDescriptionAttribute as CFString),
                ])
                if !txt.isEmpty && !snippets.contains(txt) {
                    snippets.append(txt)
                    totalLen += txt.count + 3
                }
            }

            if depth < 5 {
                let kids = copyElementArrayAttr(cur, kAXChildrenAttribute as CFString)
                for k in kids.prefix(12) {
                    queue.append((k, depth + 1))
                }
            }
        }

        let joined = snippets.joined(separator: " · ")
        if joined.count > maxChars {
            return String(joined.prefix(maxChars - 3)) + "..."
        }
        return joined
    }

    private static func extractValue(node: AXUIElement, wcagRole: String) -> String? {
        switch wcagRole {
        case "checkbox", "switch", "radio":
            var val: CFTypeRef?
            guard AXUIElementCopyAttributeValue(node, kAXValueAttribute as CFString, &val) == .success,
                  let val
            else {
                return nil
            }
            if let num = val as? NSNumber {
                switch num.intValue {
                case 0: return "unchecked"
                case 1: return "checked"
                case 2: return "mixed"
                default: return num.stringValue
                }
            }
            if let str = val as? String, !str.isEmpty {
                return str
            }
            return nil
        case "textbox", "combobox":
            if let s = copyStringAttr(node, kAXValueAttribute as CFString), !s.isEmpty {
                return s.count > 80 ? String(s.prefix(77)) + "..." : s
            }
            return nil
        default:
            return nil
        }
    }

    private static func extractState(node: AXUIElement) -> String? {
        var flags: [String] = []
        if copyBoolAttr(node, kAXEnabledAttribute as CFString) == false {
            flags.append("disabled")
        }
        if copyBoolAttr(node, kAXSelectedAttribute as CFString) == true {
            flags.append("selected")
        }
        if copyBoolAttr(node, kAXExpandedAttribute as CFString) == true {
            flags.append("expanded")
        }
        if copyBoolAttr(node, kAXFocusedAttribute as CFString) == true {
            flags.append("focused")
        }
        return flags.isEmpty ? nil : flags.joined(separator: ",")
    }

    private static func firstNonEmpty(_ candidates: [String?]) -> String {
        for c in candidates {
            if let s = c?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty {
                return s
            }
        }
        return ""
    }

    private static func copyBoolAttr(_ elem: AXUIElement, _ attr: CFString) -> Bool? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(elem, attr, &val) == .success, let val else {
            return nil
        }
        return (val as? NSNumber)?.boolValue
    }

    private static func copyElementArrayAttr(_ elem: AXUIElement, _ attr: CFString) -> [AXUIElement] {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(elem, attr, &val) == .success, let val else {
            return []
        }
        guard let arr = val as? [AnyObject] else { return [] }
        return arr.compactMap { obj in
            CFGetTypeID(obj) == AXUIElementGetTypeID()
                ? unsafeDowncast(obj, to: AXUIElement.self)
                : nil
        }
    }

    private static func isSecureField(_ elem: AXUIElement) -> Bool {
        let role = copyStringAttr(elem, kAXRoleAttribute as CFString) ?? ""
        let subrole = copyStringAttr(elem, kAXSubroleAttribute as CFString) ?? ""
        if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
            return true
        }
        if let parent = copyElementAttr(elem, kAXParentAttribute as CFString) {
            let pRole = copyStringAttr(parent, kAXRoleAttribute as CFString) ?? ""
            let pSub = copyStringAttr(parent, kAXSubroleAttribute as CFString) ?? ""
            if pRole == "AXSecureTextField" || pSub == "AXSecureTextField" {
                return true
            }
        }
        return false
    }

    private static func copyElementAttr(_ elem: AXUIElement, _ attr: CFString) -> AXUIElement? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(elem, attr, &val) == .success, let val else {
            return nil
        }
        guard CFGetTypeID(val) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(val, to: AXUIElement.self)
    }

    private static func copyStringAttr(_ elem: AXUIElement, _ attr: CFString) -> String? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(elem, attr, &val) == .success, let val else {
            return nil
        }
        return val as? String
    }

    private static func copyRectAttr(_ elem: AXUIElement) -> CGRect? {
        var posRef: CFTypeRef?
        var sizeRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(elem, kAXPositionAttribute as CFString, &posRef) == .success,
              AXUIElementCopyAttributeValue(elem, kAXSizeAttribute as CFString, &sizeRef) == .success,
              let posVal = posRef, let sizeVal = sizeRef,
              CFGetTypeID(posVal) == AXValueGetTypeID(),
              CFGetTypeID(sizeVal) == AXValueGetTypeID()
        else {
            return nil
        }
        var pt = CGPoint.zero
        var sz = CGSize.zero
        let ok1 = AXValueGetValue(unsafeDowncast(posVal, to: AXValue.self), .cgPoint, &pt)
        let ok2 = AXValueGetValue(unsafeDowncast(sizeVal, to: AXValue.self), .cgSize, &sz)
        guard ok1 && ok2 && sz.width > 0 && sz.height > 0 else { return nil }
        return CGRect(origin: pt, size: sz)
    }

    private static func normalizeRect(_ rect: CGRect, in display: CGRect) -> NormalizedRect? {
        guard display.width > 0 && display.height > 0 else { return nil }
        let x1 = max(0.0, min(1.0, (rect.minX - display.minX) / display.width))
        let y1 = max(0.0, min(1.0, (rect.minY - display.minY) / display.height))
        let x2 = max(0.0, min(1.0, (rect.maxX - display.minX) / display.width))
        let y2 = max(0.0, min(1.0, (rect.maxY - display.minY) / display.height))
        guard x2 > x1 && y2 > y1 else { return nil }
        return NormalizedRect(x: x1, y: y1, width: x2 - x1, height: y2 - y1)
    }
}
