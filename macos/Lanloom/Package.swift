// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "Lanloom",
    platforms: [.macOS(.v13)],
    targets: [
        .executableTarget(name: "Lanloom", path: "Sources/Lanloom"),
        .testTarget(name: "LanloomTests", dependencies: ["Lanloom"], path: "Tests/LanloomTests", exclude: ["Contract"]),
    ]
)
