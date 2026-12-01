#!/usr/bin/env bash
# Generate NekoTerm.icns from the "Cursor Cat" 64-unit vector geometry
# (matching docs/img/nekoterm-logo.svg and scripts/windows/make-icon.ps1).
# Uses macOS built-in Swift (CoreGraphics/ImageIO) and writes a standard Apple
# ICNS container (PNG entries icp4..ic14) directly — no downloads, no XPC.
#
# Usage:
#   scripts/macos/make-icon.sh [--out <path/to/NekoTerm.icns>]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out)
      [ "$#" -ge 2 ] || { echo "make-icon.sh: --out requires a path" >&2; exit 2; }
      OUT=$2
      shift 2
      ;;
    -h|--help)
      echo "usage: $0 [--out <path/to/NekoTerm.icns>]"
      exit 0
      ;;
    *)
      echo "make-icon.sh: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [ -z "$OUT" ]; then
  OUT="$ROOT/target/macos/NekoTerm.icns"
fi

command -v swift >/dev/null 2>&1 || { echo "make-icon.sh: swift not found (install Xcode Command Line Tools)" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-icon.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

SWIFT_SRC="$WORK/render_icon.swift"
cat >"$SWIFT_SRC" <<'SWIFT'
import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers

guard CommandLine.arguments.count == 2 else {
    fputs("usage: render_icon.swift <out.icns>\n", stderr)
    exit(2)
}
let outUrl = URL(fileURLWithPath: CommandLine.arguments[1])
let srgb = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()

func color(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1.0) -> CGColor {
    CGColor(colorSpace: srgb, components: [r/255.0, g/255.0, b/255.0, a])!
}

let dark1 = color(0x2a, 0x25, 0x40)
let dark2 = color(0x15, 0x13, 0x1d)
let dark16 = color(0x1f, 0x1b, 0x2c)
let mint = color(0x7e, 0xe8, 0xc4)

func makeContext(size: Int) -> CGContext {
    let info = CGImageAlphaInfo.premultipliedLast.rawValue
    guard let ctx = CGContext(
        data: nil,
        width: size,
        height: size,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: srgb,
        bitmapInfo: info
    ) else {
        fputs("failed to create CGContext(\(size))\n", stderr)
        exit(1)
    }
    // Flip to top-left origin so SVG 64-unit coordinates map directly.
    ctx.translateBy(x: 0, y: CGFloat(size))
    ctx.scaleBy(x: 1, y: -1)
    return ctx
}

func drawIcon16(_ ctx: CGContext) {
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    let tile = CGPath(roundedRect: CGRect(x: 0, y: 0, width: 16, height: 16), cornerWidth: 3.5, cornerHeight: 3.5, transform: nil)
    ctx.addPath(tile)
    ctx.setFillColor(dark16)
    ctx.fillPath()

    ctx.setShouldAntialias(false)
    let cat = CGMutablePath()
    cat.addLines(between: [
        CGPoint(x: 4, y: 13), CGPoint(x: 4, y: 3), CGPoint(x: 5, y: 3), CGPoint(x: 5, y: 4),
        CGPoint(x: 6, y: 4), CGPoint(x: 6, y: 5), CGPoint(x: 10, y: 5), CGPoint(x: 10, y: 4),
        CGPoint(x: 11, y: 4), CGPoint(x: 11, y: 3), CGPoint(x: 12, y: 3), CGPoint(x: 12, y: 13),
    ])
    cat.closeSubpath()
    ctx.addPath(cat)
    ctx.setFillColor(mint)
    ctx.fillPath()

    ctx.setFillColor(dark2)
    ctx.fill(CGRect(x: 5, y: 7, width: 2, height: 2))
    ctx.fill(CGRect(x: 9, y: 7, width: 2, height: 2))
}

func drawIcon(_ ctx: CGContext, size: Int) {
    if size == 16 {
        drawIcon16(ctx)
        return
    }
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    let k = CGFloat(size) / 64.0
    ctx.scaleBy(x: k, y: k)

    // Rounded tile (2,2,60,60) rx=14 with vertical gradient #2a2540 -> #15131d.
    let tile = CGPath(roundedRect: CGRect(x: 2, y: 2, width: 60, height: 60), cornerWidth: 14, cornerHeight: 14, transform: nil)
    ctx.saveGState()
    ctx.addPath(tile)
    ctx.clip()
    let grad = CGGradient(
        colorsSpace: srgb,
        colors: [dark1, dark2] as CFArray,
        locations: [0.0, 1.0]
    )!
    ctx.drawLinearGradient(grad, start: CGPoint(x: 0, y: 2), end: CGPoint(x: 0, y: 62), options: [])
    ctx.restoreGState()

    // Cursor block with ears: M19 50V13l10 9h6l10-9v37z, fill + 3-unit round-join stroke.
    let cat = CGMutablePath()
    cat.addLines(between: [
        CGPoint(x: 19, y: 50),
        CGPoint(x: 19, y: 13),
        CGPoint(x: 29, y: 22),
        CGPoint(x: 35, y: 22),
        CGPoint(x: 45, y: 13),
        CGPoint(x: 45, y: 50),
    ])
    cat.closeSubpath()
    ctx.addPath(cat)
    ctx.setFillColor(mint)
    ctx.fillPath()

    ctx.addPath(cat)
    ctx.setStrokeColor(mint)
    ctx.setLineWidth(3.0)
    ctx.setLineJoin(.round)
    ctx.strokePath()

    // Eyes: circles (26.5, 34) and (37.5, 34), r=3.4.
    var r: CGFloat = 3.4
    var eyeXs: [CGFloat] = [26.5, 37.5]
    var eyeY: CGFloat = 34.0
    if size <= 24 {
        r = max(r, 0.75 / k)
        eyeXs = eyeXs.map { (round($0 * k - 0.5) + 0.5) / k }
        eyeY = (round(34.0 * k - 0.5) + 0.5) / k
    }
    ctx.setFillColor(dark2)
    for x in eyeXs {
        ctx.fillEllipse(in: CGRect(x: x - r, y: eyeY - r, width: 2 * r, height: 2 * r))
    }
}

func renderPng(size: Int) -> Data {
    let ctx = makeContext(size: size)
    drawIcon(ctx, size: size)
    guard let img = ctx.makeImage() else {
        fputs("failed to make CGImage(\(size))\n", stderr)
        exit(1)
    }
    let data = NSMutableData()
    guard let dest = CGImageDestinationCreateWithData(data as CFMutableData, UTType.png.identifier as CFString, 1, nil) else {
        fputs("failed to create PNG destination for size \(size)\n", stderr)
        exit(1)
    }
    CGImageDestinationAddImage(dest, img, nil)
    if !CGImageDestinationFinalize(dest) {
        fputs("failed to encode PNG for size \(size)\n", stderr)
        exit(1)
    }
    return data as Data
}

// Render each distinct pixel size once, then pack all standard 1x and @2x ICNS PNG chunks.
var cache: [Int: Data] = [:]
for size in [16, 32, 64, 128, 256, 512, 1024] {
    cache[size] = renderPng(size: size)
}

let chunks: [(String, Int)] = [
    ("icp4", 16),   // 16x16
    ("ic11", 32),   // 16x16@2x
    ("icp5", 32),   // 32x32
    ("ic12", 64),   // 32x32@2x
    ("icp6", 64),   // 64x64
    ("ic07", 128),  // 128x128
    ("ic13", 256),  // 128x128@2x
    ("ic08", 256),  // 256x256
    ("ic14", 512),  // 256x256@2x
    ("ic09", 512),  // 512x512
    ("ic10", 1024), // 512x512@2x
]

func appendU32BE(_ data: inout Data, _ value: UInt32) {
    var be = value.bigEndian
    withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
}

var body = Data()
for (ostype, size) in chunks {
    let png = cache[size]!
    body.append(ostype.data(using: .ascii)!)
    appendU32BE(&body, UInt32(8 + png.count))
    body.append(png)
}

var icns = Data()
icns.append("icns".data(using: .ascii)!)
appendU32BE(&icns, UInt32(8 + body.count))
icns.append(body)

try FileManager.default.createDirectory(at: outUrl.deletingLastPathComponent(), withIntermediateDirectories: true)
try icns.write(to: outUrl, options: .atomic)
SWIFT

mkdir -p "$WORK/module-cache"
CLANG_MODULE_CACHE_PATH="$WORK/module-cache" \
  SWIFT_MODULECACHE_PATH="$WORK/module-cache" \
  swift -module-cache-path "$WORK/module-cache" "$SWIFT_SRC" "$OUT"

SIZE=$(stat -f '%z' "$OUT")
echo "wrote $OUT ($SIZE bytes)"
