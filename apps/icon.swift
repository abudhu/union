// Build both app icons from the same two interlocking displays.
import Foundation
import CoreGraphics
import ImageIO

let output = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
let set = output.appendingPathComponent("Union.iconset", isDirectory: true)
try FileManager.default.createDirectory(at: set, withIntermediateDirectories: true)
let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!

func icon(_ pixels: Int, inset: CGFloat) -> Data {
    let ctx = CGContext(data: nil, width: pixels, height: pixels, bitsPerComponent: 8,
                        bytesPerRow: 0, space: colorSpace, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    let scale = CGFloat(pixels) / (100 + 2 * inset)
    ctx.scaleBy(x: scale, y: scale)
    ctx.translateBy(x: inset, y: inset)
    func round(_ rect: CGRect, _ r: CGFloat) -> CGPath {
        CGPath(roundedRect: rect, cornerWidth: r, cornerHeight: r, transform: nil)
    }
    let shape = round(CGRect(x: 0, y: 0, width: 100, height: 100), 23)
    ctx.addPath(shape)
    ctx.clip()
    let gradient = CGGradient(colorSpace: colorSpace, colorComponents: [0.16,0.64,1,1, 0.17,0.27,0.9,1, 0.26,0.11,0.59,1], locations: [0, 0.6, 1], count: 3)!
    ctx.drawLinearGradient(gradient, start: CGPoint(x: 14,y: 100), end: CGPoint(x: 89,y: 0), options: [.drawsBeforeStartLocation,.drawsAfterEndLocation])
    ctx.setLineWidth(pixels <= 32 ? 8 : 6.5)
    ctx.setStrokeColor(red: 0.45,green: 1,blue: 0.94,alpha: 1)
    ctx.addPath(round(CGRect(x: 18,y: 42,width: 49,height: 34), 8))
    ctx.strokePath()
    ctx.setStrokeColor(red: 1,green: 1,blue: 1,alpha: 1)
    ctx.addPath(round(CGRect(x: 33,y: 24,width: 49,height: 34), 8))
    ctx.strokePath()
    let data = NSMutableData()
    let dst = CGImageDestinationCreateWithData(data, "public.png" as CFString, 1, nil)!
    CGImageDestinationAddImage(dst, ctx.makeImage()!, nil)
    precondition(CGImageDestinationFinalize(dst))
    return data as Data
}

for size in [16, 32, 128, 256, 512] {
    for factor in [1, 2] {
        let suffix = factor == 1 ? "" : "@2x"
        try icon(size * factor, inset: 12).write(to: set.appendingPathComponent("icon_\(size)x\(size)\(suffix).png"))
    }
}
let sizes = [16, 20, 24, 32, 48, 64, 128, 256]
var ico = Data([0, 0, 1, 0, UInt8(sizes.count), 0])
var payload = Data()
for size in sizes {
    let png = icon(size, inset: 2)
    let side = UInt8(truncatingIfNeeded: size)
    ico.append(contentsOf: [side, side, 0, 0, 1, 0, 32, 0])
    for value in [png.count, 6 + sizes.count * 16 + payload.count] {
        withUnsafeBytes(of: UInt32(value).littleEndian) { ico.append(contentsOf: $0) }
    }
    payload.append(png)
}
ico.append(payload)
try ico.write(to: output.appendingPathComponent("Union.ico"))
