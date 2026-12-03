// swift-tools-version:5.3
import PackageDescription

let package = Package(
    name: "tauri-plugin-device-permissions",
    platforms: [.iOS(.v13), .macOS(.v10_13)],
    products: [.library(name: "tauri-plugin-device-permissions", type: .static, targets: ["DevicePermissions"])],
    dependencies: [.package(name: "Tauri", path: "../.tauri/tauri-api")],
    targets: [.target(name: "DevicePermissions", dependencies: [.byName(name: "Tauri")], path: "Sources")]
)
