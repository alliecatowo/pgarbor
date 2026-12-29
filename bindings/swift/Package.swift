// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "PGArbor",
    platforms: [
        .macOS(.v13),
    ],
    products: [
        .library(
            name: "PGArbor",
            targets: ["PGArbor"]
        ),
    ],
    targets: [
        .target(
            name: "PGArbor",
            dependencies: []
        ),
    ]
)
