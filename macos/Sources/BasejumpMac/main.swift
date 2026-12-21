import CBasejumpCore
import Foundation

func printUsage() {
    fputs(
        """
        Usage:
          basejump [--config <path>]              Launch floating HUD & Command Bar
          basejump [--config <path>] ui           Launch floating HUD & Command Bar
          basejump [--config <path>] check-config Validate config file
          basejump check-permissions              Check Screen Recording & Accessibility TCC
          basejump [--config <path>] run <prompt> Run one CUA turn from CLI

        """,
        stderr
    )
}

func takeRustString(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
    guard let ptr else { return nil }
    defer { basejump_free_string(ptr) }
    return String(cString: ptr)
}

// Filter out macOS LaunchServices `-psn_*` argument when opened as a `.app` bundle.
var args = Array(CommandLine.arguments.dropFirst()).filter { !$0.hasPrefix("-psn_") }
var configPath: String?

while args.count >= 2 && args[0] == "--config" {
    configPath = args[1]
    args.removeFirst(2)
}

guard let cmd = args.first else {
    MainActor.assumeIsolated {
        HudApp.run(configPath: configPath)
    }
    exit(0)
}
let rest = Array(args.dropFirst())

switch cmd {
case "ui":
    MainActor.assumeIsolated {
        HudApp.run(configPath: configPath)
    }
    exit(0)

case "-h", "--help", "help":
    printUsage()
    exit(0)

case "check-permissions":
    let screenOk = ScreenCapture.hasPermission()
    let axOk = AccessibilityHelper.isTrusted()
    let fdaOk = MainActor.assumeIsolated { HudController.hasFullDiskAccess() }
    print("Screen Recording: \(screenOk ? "OK" : "MISSING (System Settings -> Privacy & Security -> Screen Recording)")")
    print("Accessibility:    \(axOk ? "OK" : "MISSING (System Settings -> Privacy & Security -> Accessibility)")")
    print("Full Disk Access: \(fdaOk ? "OK" : "MISSING (System Settings -> Privacy & Security -> Full Disk Access)")")
    exit(screenOk && axOk ? 0 : 1)

case "debug-ui":
    let role = rest.first(where: { $0.hasPrefix("--role=") }).map { String($0.dropFirst(7)) }
    let q = rest.first(where: { $0.hasPrefix("--query=") }).map { String($0.dropFirst(8)) }
    let all = rest.contains("--all")
    let limit = all ? 300 : 80
    let elems = AccessibilityHelper.queryUiElements(
        UiQueryPayload(role: role, query: q, limit: limit),
        includeOffscreen: all
    )
    if let data = try? JSONEncoder().encode(elems),
       let s = String(data: data, encoding: .utf8)
    {
        print(s)
    }
    exit(0)

case "check-config":
    var errPtr: UnsafeMutablePointer<CChar>?
    let code: Int32 = if let cfg = configPath {
        cfg.withCString { basejump_check_config($0, &errPtr) }
    } else {
        basejump_check_config(nil, &errPtr)
    }
    if code == 0 {
        print("Config OK (\(configPath ?? "~/.config/basejump/config.toml"))")
        exit(0)
    } else {
        let msg = takeRustString(errPtr) ?? "unknown config error"
        fputs("Config error: \(msg)\n", stderr)
        exit(1)
    }

case "run":
    let prompt = rest.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
    if prompt.isEmpty {
        printUsage()
        exit(2)
    }

    let bridge = MacPlatformBridge()
    if !bridge.killSwitch.start() {
        fputs("[basejump] Warning: CGEventTap kill switch inactive (grant Accessibility permission)\n", stderr)
    }
    defer { bridge.killSwitch.stop() }

    let vtable = bridge.makeVTable()
    var errPtr: UnsafeMutablePointer<CChar>?
    let handle: OpaquePointer? = if let cfg = configPath {
        cfg.withCString { basejump_create($0, vtable, &errPtr) }
    } else {
        basejump_create(nil, vtable, &errPtr)
    }
    guard let handle else {
        let msg = takeRustString(errPtr) ?? "failed to initialize basejump core"
        fputs("Error: \(msg)\n", stderr)
        exit(1)
    }
    defer { basejump_destroy(handle) }

    let resultPtr = prompt.withCString { basejump_run_turn(handle, $0, &errPtr) }
    bridge.killSwitch.setGuiActuating(false)

    if let resultJson = takeRustString(resultPtr) {
        print(resultJson)
        exit(0)
    } else {
        let msg = takeRustString(errPtr) ?? "unknown run error"
        fputs("Error: \(msg)\n", stderr)
        exit(1)
    }

default:
    printUsage()
    exit(2)
}
