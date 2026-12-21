import AppKit

/// Sovereign Nocturnal palette — exact RGB tokens from the brand specification.
/// Zero off-palette colors: obsidian/raised/border/chrome + ash/slate + sodium amber + electric cyan.
enum SN {
    // Surfaces & structure
    static let obsidian = hex(0x060709)    // #060709 canvas / panel void
    static let raised   = hex(0x0C0E12)    // #0C0E12 header bar / code surface
    static let border   = hex(0x1A1D24)    // #1A1D24 1px hairline frames
    static let chrome   = hex(0x22262E)    // #22262E dividers, inactive LEDs

    // Typography neutrals
    static let ash      = hex(0xD4D8E0)    // #D4D8E0 readable body copy
    static let slate    = hex(0x7A8291)    // #7A8291 metadata, muted states

    // Accents (locked meaning: amber = act/active/alert; cyan = data/telemetry)
    static let amber      = hex(0xF59E0B)  // #F59E0B wordmark, active state, alerts
    static let amberDeep  = hex(0xE88B28)  // #E88B28 phosphor glow & trails
    static let cyan       = hex(0x38BDF8)  // #38BDF8 data, list markers, timestamps, code
    static let cyanBright = hex(0x22D3EE)  // #22D3EE live telemetry peak

    static func hex(_ value: UInt32, alpha: CGFloat = 1.0) -> NSColor {
        let r = CGFloat((value >> 16) & 0xFF) / 255.0
        let g = CGFloat((value >> 8) & 0xFF) / 255.0
        let b = CGFloat(value & 0xFF) / 255.0
        return NSColor(srgbRed: r, green: g, blue: b, alpha: alpha)
    }

    static func mono(size: CGFloat, weight: NSFont.Weight = .regular) -> NSFont {
        let preferred = weight.rawValue >= NSFont.Weight.semibold.rawValue
            ? "SpaceMono-Bold"
            : "SpaceMono-Regular"
        if let f = NSFont(name: preferred, size: size) {
            return f
        }
        return NSFont.monospacedSystemFont(ofSize: size, weight: weight)
    }

    static func body(size: CGFloat, weight: NSFont.Weight = .regular) -> NSFont {
        let preferred: String = switch weight {
        case .bold, .heavy: "Inter-Bold"
        case .semibold: "Inter-SemiBold"
        case .medium: "Inter-Medium"
        default: "Inter-Regular"
        }
        if let f = NSFont(name: preferred, size: size) {
            return f
        }
        return NSFont.systemFont(ofSize: size, weight: weight)
    }
}
