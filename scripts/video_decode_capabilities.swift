#!/usr/bin/swift
// Run natively: swift scripts/video_decode_capabilities.swift
import CoreMedia
import Foundation
import VideoToolbox

#if os(macOS) && arch(arm64)
struct DecodeCapabilities: Encodable {
    let query = "VTIsHardwareDecodeSupported"
    let process_arch = "arm64"
    let scope = "Codec only. No decoder session, profile, bit depth, chroma, resolution, frame rate or current resource availability tested."
    let hardware_decode: [String: Bool]
}

let result = DecodeCapabilities(hardware_decode: [
    "H264": VTIsHardwareDecodeSupported(kCMVideoCodecType_H264),
    "HEVC": VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC),
])
let encoder = JSONEncoder()
encoder.outputFormatting = [.sortedKeys]
print(String(decoding: try encoder.encode(result), as: UTF8.self))
#else
print(#"{"error":"Native Apple Silicon macOS process required; no decoder query performed"}"#)
exit(2)
#endif
