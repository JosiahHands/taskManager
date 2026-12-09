// Renders the Task Manager app icon as a 1024x1024 PNG.
// Usage: swift make-icon.swift <output.png>
// Uses only AppKit/CoreGraphics, so it needs nothing beyond the Xcode command line tools.

import AppKit

let args = CommandLine.arguments
guard args.count == 2 else {
    FileHandle.standardError.write("usage: make-icon.swift <output.png>\n".data(using: .utf8)!)
    exit(2)
}
let outPath = args[1]
let size = 1024

guard let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size,
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
    let gctx = NSGraphicsContext(bitmapImageRep: rep)
else {
    FileHandle.standardError.write("failed to create bitmap context\n".data(using: .utf8)!)
    exit(1)
}

NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = gctx
let ctx = gctx.cgContext
let s = CGFloat(size)

// macOS icon grid: the rounded square sits inside a ~10% margin.
let inset = s * 0.1
let card = CGRect(x: inset, y: inset, width: s - 2 * inset, height: s - 2 * inset)
let radius = card.width * 0.225
let cardPath = CGPath(roundedRect: card, cornerWidth: radius, cornerHeight: radius, transform: nil)

// Drop shadow + dark gradient background.
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -s * 0.012), blur: s * 0.03,
              color: NSColor.black.withAlphaComponent(0.35).cgColor)
ctx.addPath(cardPath)
ctx.setFillColor(NSColor(calibratedRed: 0.09, green: 0.11, blue: 0.15, alpha: 1).cgColor)
ctx.fillPath()
ctx.restoreGState()

ctx.saveGState()
ctx.addPath(cardPath)
ctx.clip()
let colors = [
    NSColor(calibratedRed: 0.13, green: 0.16, blue: 0.22, alpha: 1).cgColor,
    NSColor(calibratedRed: 0.06, green: 0.07, blue: 0.10, alpha: 1).cgColor,
] as CFArray
if let grad = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors, locations: [0, 1]) {
    ctx.drawLinearGradient(grad, start: CGPoint(x: 0, y: card.maxY), end: CGPoint(x: 0, y: card.minY), options: [])
}

// Faint grid lines.
let plot = card.insetBy(dx: card.width * 0.12, dy: card.height * 0.16)
ctx.setStrokeColor(NSColor.white.withAlphaComponent(0.08).cgColor)
ctx.setLineWidth(s * 0.004)
for i in 0...4 {
    let y = plot.minY + plot.height * CGFloat(i) / 4
    ctx.move(to: CGPoint(x: plot.minX, y: y))
    ctx.addLine(to: CGPoint(x: plot.maxX, y: y))
}
for i in 0...5 {
    let x = plot.minX + plot.width * CGFloat(i) / 5
    ctx.move(to: CGPoint(x: x, y: plot.minY))
    ctx.addLine(to: CGPoint(x: x, y: plot.maxY))
}
ctx.strokePath()

// Activity graph line.
let samples: [CGFloat] = [0.30, 0.42, 0.35, 0.55, 0.48, 0.78, 0.62, 0.70, 0.45, 0.58, 0.85, 0.66]
let pts = samples.enumerated().map { i, v in
    CGPoint(x: plot.minX + plot.width * CGFloat(i) / CGFloat(samples.count - 1),
            y: plot.minY + plot.height * v)
}
let line = CGMutablePath()
line.move(to: pts[0])
for p in pts.dropFirst() { line.addLine(to: p) }

// Area under the line.
let area = line.mutableCopy()!
area.addLine(to: CGPoint(x: plot.maxX, y: plot.minY))
area.addLine(to: CGPoint(x: plot.minX, y: plot.minY))
area.closeSubpath()
ctx.saveGState()
ctx.addPath(area)
ctx.clip()
let fillColors = [
    NSColor(calibratedRed: 0.20, green: 0.85, blue: 0.55, alpha: 0.45).cgColor,
    NSColor(calibratedRed: 0.20, green: 0.85, blue: 0.55, alpha: 0.0).cgColor,
] as CFArray
if let grad = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: fillColors, locations: [0, 1]) {
    ctx.drawLinearGradient(grad, start: CGPoint(x: 0, y: plot.maxY), end: CGPoint(x: 0, y: plot.minY), options: [])
}
ctx.restoreGState()

ctx.addPath(line)
ctx.setStrokeColor(NSColor(calibratedRed: 0.30, green: 0.95, blue: 0.62, alpha: 1).cgColor)
ctx.setLineWidth(s * 0.028)
ctx.setLineJoin(.round)
ctx.setLineCap(.round)
ctx.strokePath()
ctx.restoreGState()

NSGraphicsContext.restoreGraphicsState()

guard let png = rep.representation(using: .png, properties: [:]) else {
    FileHandle.standardError.write("failed to encode PNG\n".data(using: .utf8)!)
    exit(1)
}
do {
    try png.write(to: URL(fileURLWithPath: outPath))
} catch {
    FileHandle.standardError.write("failed to write \(outPath): \(error)\n".data(using: .utf8)!)
    exit(1)
}
