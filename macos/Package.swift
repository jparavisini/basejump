// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "BasejumpMac",
    platforms: [
        .macOS(.v14),
    ],
    products: [
        .executable(name: "basejump", targets: ["BasejumpMac"]),
    ],
    targets: [
        .systemLibrary(
            name: "CBasejumpCore",
            path: "Sources/CBasejumpCore"
        ),
        .executableTarget(
            name: "BasejumpMac",
            dependencies: ["CBasejumpCore"],
            path: "Sources/BasejumpMac",
            linkerSettings: [
                .linkedLibrary("basejump_ffi"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("ApplicationServices"),
                .linkedFramework("AppKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Security"),
            ]
        ),
    ]
)
