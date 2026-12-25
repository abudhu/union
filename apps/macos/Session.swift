import CryptoKit
import Darwin
import Foundation

enum Access: String {
    case view = "connect_view"
    case control = "connect_control"
}

// Snapshot for one confirmation only. Never part of Peer, presets or preferences.
struct SessionRequest {
    enum Clipboard: String {
        case toMac = "to-mac", toWindows = "to-windows", both

        var direction: String {
            switch self {
            case .toMac: "Windows → Mac"
            case .toWindows: "Mac → Windows"
            case .both: "Mac ↔ Windows"
            }
        }
    }

    let access: Access
    let clipboard: Clipboard?
    let files: Clipboard?
    let images: Clipboard?
    let playbackAudio: Bool

    init(_ access: Access, toMac: Bool = false, toWindows: Bool = false,
         filesToMac: Bool = false, filesToWindows: Bool = false,
         imagesToMac: Bool = false, imagesToWindows: Bool = false, playbackAudio: Bool = false) {
        self.access = access
        func selected(_ mac: Bool, _ windows: Bool) -> Clipboard? {
            switch (access, mac, windows) {
            case (.control, true, true): .both
            case (.control, true, false): .toMac
            case (.control, false, true): .toWindows
            default: nil
            }
        }
        self.clipboard = selected(toMac, toWindows)
        self.files = selected(filesToMac, filesToWindows)
        self.images = selected(imagesToMac, imagesToWindows)
        self.playbackAudio = access == .control && playbackAudio
    }

    func confirmation(for build: LauncherBuild) -> String {
        guard access == .control else {
            return "View only sends no keyboard or mouse input and shares no clipboard or audio. Windows must be listening in view-only mode."
        }
        var lines = ["Keyboard and mouse input can reach the entire Windows desktop, including the foreground app. Wait for green in the viewer before typing."]
        if let clipboard {
            lines.append("Plain text: \(clipboard.direction), if Windows allows it. Newly copied plain text (up to 32 KiB) from any app, including passwords, can replace the receiving clipboard.")
        } else {
            lines.append("Plain text off.")
        }
        if let images {
            lines.append("Images: \(images.direction), if Windows allows it. New supported images from any app, including screenshots, can replace the receiving clipboard.")
        }
        if let files {
            lines.append("File clipboard: \(files.direction), if Windows allows it. Files are never shared automatically. Accept copies into Union Received Files before putting them on your clipboard.")
        }
        if playbackAudio {
            lines.append("Playback audio: hear the Windows default output if Windows allows it, including calls and notifications. No microphones are shared. Desktop loss or disconnect ends audio.")
        }
        lines.append("Control–Option–Escape pauses input and clipboard sharing. Leaving the picture does not pause sharing.\(build.reconnectNotice)")
        return lines.joined(separator: "\n\n")
    }

    func admitted(for build: LauncherBuild) -> String {
        guard access == .control else {
            return "Windows admitted this session. Keyboard and mouse input stay on this Mac. Clipboard and playback off."
        }
        var input = "Wait for green in the viewer. It means Windows granted control, not that an app received input. If an elevated app blocks input, press Control–Escape for Start, then select a regular window."
        if build == .desktop {
            input += "\nRed border: Windows pointer position is unconfirmed. Input is still sent. Stop typing. Try Control–Escape, then check the Surface."
        }
        if let clipboard { input += "\nPlain text requested: \(clipboard.direction), even outside the picture." }
        else { input += "\nPlain text off." }
        if let images { input += "\nImages requested: \(images.direction), if Windows also allows it." }
        if let files { input += "\nFile clipboard requested: \(files.direction). Use the File Clipboard panel to approve copies." }
        if playbackAudio { input += "\nWindows playback requested. Mute and volume only affect Union on this Mac." }
        return input + " Control–Option–Escape pauses input and clipboard sharing." + build.reconnectNotice
    }
}

enum Placement: String {
    case left = "left-half"
    case right = "right-half"
}

struct ValidationError: Error {
    let message: String
    init(_ message: String) { self.message = message }
}

// Only public pairing details. A saved peer never grants control or starts a session.
struct Peer: Equatable {
    let host: String
    let port: String
    let local: String
    let certificate: String
    let pin: String
    var placement: Placement

    init(host: String, port: String, local: String, certificate: String, pin: String,
         placement: Placement) throws(ValidationError) {
        func address(_ value: String, _ label: String) throws(ValidationError) -> String {
            let text = value.trimmingCharacters(in: .whitespacesAndNewlines)
            let parts = text.split(separator: ".", omittingEmptySubsequences: false)
            let bytes = parts.compactMap { UInt8($0) }
            guard parts.count == 4, bytes.count == 4,
                  zip(parts, bytes).allSatisfy({ $0 == String($1) }),
                  bytes[0] == 10 || (bytes[0] == 172 && (16...31).contains(bytes[1]))
                    || (bytes[0] == 192 && bytes[1] == 168) else {
                throw ValidationError("Enter a private IPv4 address for \(label).")
            }
            return text
        }
        self.host = try address(host, "Windows")
        self.local = try address(local, "this Mac")
        guard self.host != self.local else {
            throw ValidationError("Windows and this Mac need different addresses.")
        }
        let digits = port.trimmingCharacters(in: .whitespacesAndNewlines)
        guard digits.utf8.allSatisfy({ (48...57).contains($0) }),
              let number = UInt16(digits), number > 0 else {
            throw ValidationError("Enter the Windows port, from 1 to 65535.")
        }
        self.port = String(number)
        guard certificate.hasPrefix("/"), certificate.utf8.count < PATH_MAX,
              certificate.rangeOfCharacter(from: .controlCharacters) == nil else {
            throw ValidationError("Choose the Windows public certificate file.")
        }
        self.certificate = certificate
        let digest = pin.trimmingCharacters(in: .whitespacesAndNewlines)
        guard digest.utf8.count == 64, digest.allSatisfy({ $0.isASCII && $0.isHexDigit }) else {
            throw ValidationError("Enter all 64 hexadecimal digits of the SHA-256 fingerprint shown on Windows.")
        }
        self.pin = digest.lowercased()
        self.placement = placement
    }

    func sameConnection(as other: Peer) -> Bool {
        host == other.host && port == other.port && local == other.local &&
            certificate == other.certificate && pin == other.pin
    }

    var preferences: [String: String] {
        ["host": host, "port": port, "local": local, "certificate": certificate,
         "pin": pin, "placement": placement.rawValue]
    }

    static func restore(_ value: Any?) -> Peer? {
        guard let fields = value as? [String: String],
              let placement = Placement(rawValue: fields["placement"] ?? "") else { return nil }
        return try? Peer(host: fields["host"] ?? "", port: fields["port"] ?? "",
                         local: fields["local"] ?? "", certificate: fields["certificate"] ?? "",
                         pin: fields["pin"] ?? "", placement: placement)
    }

    func arguments(for request: SessionRequest) -> [String] {
        var arguments = [request.access == .control ? "--connect-control" : "--connect-view",
                         local, "\(host):\(port)", certificate, pin, "--placement", placement.rawValue]
        if let clipboard = request.clipboard {
            arguments += ["--clipboard", clipboard.rawValue]
        }
        if let files = request.files { arguments += ["--file-clipboard", files.rawValue] }
        if let images = request.images { arguments += ["--image-clipboard", images.rawValue] }
        if request.playbackAudio { arguments.append("--playback-audio") }
        arguments.append("--json")
        return arguments
    }
}

enum LauncherBuild {
    case standard, trial, desktop

    var recordsResults: Bool { self != .standard }
    var supportsReconnect: Bool { self != .trial }

    var reconnectNotice: String {
        supportsReconnect
            ? "\n\nReconnect requires fresh approval and starts with all clipboard formats and playback audio off. Windows must still be sharing."
            : ""
    }
}

// A packaged peer never falls back to a remembered host, even if malformed.
// A desktop can remember a new network route to the same pinned host. Scope
// the edit to this exact packaged pair so a replacement bundle wins.
struct LauncherPreset {
    let build: LauncherBuild
    private let packaged: Peer?

    init(info: [String: Any]) {
        let trial = info["UnionInteractiveTestPeer"]
        packaged = Peer.restore(trial)
        build = trial == nil ? .standard : info["UnionInteractiveDesktop"] as? Bool == true ? .desktop : .trial
    }

    var preferenceKey: String? {
        switch build {
        case .standard: "PairedWindowsHost"
        case .trial: nil
        case .desktop: "InteractiveDesktopPlacement"
        }
    }

    func accepts(_ peer: Peer) -> Bool {
        build != .desktop || peer.pin == packaged?.pin
    }

    func restore(_ saved: Any?) -> Peer? {
        if build == .standard { return Peer.restore(saved) }
        guard var peer = packaged else { return nil }
        guard build == .desktop else { return peer }
        if let fields = saved as? [String: Any], Peer.restore(fields["preset"]) == peer,
           let selection = Peer.restore(fields["selection"]), accepts(selection) {
            return selection
        }
        if let value = saved as? String, let placement = Placement(rawValue: value) {
            peer.placement = placement
        }
        return peer
    }

    func preference(afterAdmission peer: Peer, remember: Bool) -> Any? {
        switch build {
        case .standard: return remember ? peer.preferences : nil
        case .trial: return nil
        case .desktop:
            guard remember, let packaged, accepts(peer) else { return nil }
            if !peer.sameConnection(as: packaged) {
                return ["preset": packaged.preferences, "selection": peer.preferences]
            }
            return peer.placement.rawValue
        }
    }

    func access(for selection: Peer) -> Access {
        guard var peer = packaged else { return .view }
        if build == .desktop { peer.placement = selection.placement }
        return selection == peer ? .control : .view
    }
}

// The selected peer may be a draft. Only admission makes it a reconnect
// target and produces a value for the launcher's preferences domain.
struct PairingSelection {
    private let preset: LauncherPreset
    private(set) var peer: Peer?
    private(set) var remember: Bool
    private var previous: Peer?

    init(_ preset: LauncherPreset, saved: Any?) {
        self.preset = preset
        peer = preset.restore(saved)
        remember = preset.build != .trial
        if preset.build == .standard { previous = peer }
    }

    var access: Access { peer.map(preset.access(for:)) ?? .view }

    var reconnectPeer: Peer? {
        guard let previous, let peer, peer.sameConnection(as: previous) else { return nil }
        return peer
    }

    var isReconnect: Bool { reconnectPeer != nil }

    @discardableResult
    mutating func change(to peer: Peer, remember: Bool) -> Bool {
        guard preset.accepts(peer) else { return false }
        if self.peer?.sameConnection(as: peer) != true { previous = nil }
        self.peer = peer
        self.remember = remember && preset.build != .trial
        return true
    }

    mutating func admitted(_ peer: Peer) -> Any? {
        guard self.peer?.sameConnection(as: peer) == true else { return nil }
        self.peer = peer
        previous = peer
        return preset.preference(afterAdmission: peer, remember: remember)
    }

    mutating func forget() {
        self = PairingSelection(preset, saved: nil)
    }
}

func bundledViewer() throws -> URL {
    let bundle = Bundle.main
    if let executable = bundle.executableURL,
       let expected = bundle.infoDictionary?["UnionViewerSHA256"] as? String {
        let url = executable.deletingLastPathComponent().appendingPathComponent("union-client-macos")
        if let attributes = try? FileManager.default.attributesOfItem(atPath: url.path),
           attributes[.type] as? FileAttributeType == .typeRegular,
           let binary = try? Data(contentsOf: url, options: .mappedIfSafe),
           SHA256.hash(data: binary).map({ String(format: "%02x", $0) }).joined() == expected {
            return url
        }
    }
    throw ValidationError("The bundled viewer is missing or has changed. Rebuild Union from the verified client.")
}

enum SessionEnd: Equatable {
    case completed(String?), disconnected(String?), closed(String?), interrupted(String?)
    case failed(String, partial: String? = nil)

    var summary: String? {
        switch self {
        case .completed(let text), .disconnected(let text), .closed(let text), .interrupted(let text), .failed(_, let text): text
        }
    }

    func notice(for build: LauncherBuild) -> String {
        switch self {
        case .completed:
            switch build {
            case .trial: "Trial completed."
            case .desktop: "Session finished."
            case .standard: "Session finished. Start the Windows host again before reconnecting."
            }
        case .disconnected where build.supportsReconnect:
            "Clipboard off. Reconnect after Windows is waiting again."
        case .interrupted:
            "The network connection was lost. Reconnect with fresh approval when Windows is waiting again."
        case .disconnected, .closed:
            build == .trial ? "Trial incomplete · Disconnected before the session finished."
                            : "The viewer closed. Check Windows before reconnecting."
        case .failed(let reason, _):
            reason
        }
    }
}

// One user request, one clean child exit and one new confirmation. The token
// prevents a canceled delay from presenting a later session's confirmation.
enum Reconnect: Equatable {
    case idle, available, stopping, waiting(UUID, TimeInterval)

    var pending: Bool {
        switch self {
        case .idle, .available: false
        case .stopping, .waiting: true
        }
    }

    mutating func admitted(_ access: Access, build: LauncherBuild) {
        self = build.supportsReconnect && access == .control ? .available : .idle
    }

    mutating func stop(reconnect: Bool) {
        self = reconnect && self == .available ? .stopping : .idle
    }

    mutating func ended(_ outcome: SessionEnd, now: TimeInterval) -> (token: UUID, delay: TimeInterval)? {
        let delay: TimeInterval
        switch (self, outcome) {
        case (.stopping, .disconnected): delay = 1
        case (.available, .interrupted): delay = 2
        default:
            self = .idle
            return nil
        }
        let token = UUID()
        self = .waiting(token, now + delay)
        return (token, delay)
    }

    mutating func confirmation(_ token: UUID, now: TimeInterval) -> SessionRequest? {
        guard case .waiting(let current, let notBefore) = self, current == token, now >= notBefore else { return nil }
        self = .idle
        return SessionRequest(.control)
    }
}

// Use the same selectable, sanitized text in the window and on disk. Never
// load a prior file into the UI or persist the viewer's receipt or error.
struct TrialResult {
    let text: String
    private let endedUnixMS: Int64

    init?(_ end: SessionEnd, build: LauncherBuild, endedAt: Date = .now) {
        guard build.recordsResults else { return nil }
        var status = end.notice(for: build)
        if build == .trial, case .failed = end { status = "Trial failed · " + status }
        text = status + "\n" + (end.summary ?? "No validated frame timings available.")
        endedUnixMS = Int64(endedAt.timeIntervalSince1970 * 1000)
    }

    var fileText: String { text + "\nended_unix_ms=\(endedUnixMS)\n" }

    static func location(in support: URL? = nil) throws -> URL {
        let root = try support ?? FileManager.default.url(for: .applicationSupportDirectory,
                                                          in: .userDomainMask, appropriateFor: nil, create: false)
        return root.appendingPathComponent("Union", isDirectory: true)
                   .appendingPathComponent("Last Trial.txt", isDirectory: false)
    }

    func save(in support: URL? = nil, previous: TrialResult? = nil) throws -> URL {
        let url = try Self.location(in: support)
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        // Use only the prior sanitized result from this launch. Never read
        // back an existing file or copy arbitrary content from disk.
        if let previous {
            let prior = url.deletingLastPathComponent().appendingPathComponent("Previous Trial.txt")
            try previous.fileText.write(to: prior, atomically: true, encoding: .utf8)
        }
        try fileText.write(to: url, atomically: true, encoding: .utf8)
        return url
    }
}

// Supplemental fields may be absent or malformed independently. They must
// never invalidate the strict admission / completion envelope.
private struct Supplemental<Value: Decodable>: Decodable {
    let value: Value?
    init(from decoder: Decoder) { value = try? Value(from: decoder) }
}

private func videoCodec(_ name: String?) -> String? {
    switch name {
    case "h264": "H.264"
    case "hevc": "HEVC Main"
    default: nil
    }
}

private func ms(_ us: UInt64) -> String {
    us > 0 && us < 100 ? "<0.1" : String(format: "%.1f", Double(us) / 1000)
}

private struct ViewerTiming: Decodable {
    struct Intervals: Decodable {
        let samples: UInt64?
        let mean_us: UInt64?
        let max_us: UInt64?

        func milliseconds(for count: UInt64) -> String? {
            guard samples == count, let mean_us, let max_us, mean_us <= max_us else { return nil }
            return "\(ms(mean_us))/\(ms(max_us))"
        }
    }

    struct Mode: Decodable {
        let enqueued: UInt64?
        let receive_to_enqueue: Supplemental<Intervals>?
        let receive_to_observation: Supplemental<Intervals>?
        let decode_to_enqueue: Supplemental<Intervals>?
        let receive_to_enqueue_over_33ms: Supplemental<UInt64>?
        let receive_to_enqueue_p95_upper_ms: Supplemental<UInt64>?

        func line(_ name: String) -> String? {
            guard let count = enqueued, count > 0 else { return nil }
            let receipt = receive_to_enqueue?.value?.milliseconds(for: count)
            let decode = decode_to_enqueue?.value?.milliseconds(for: count)
            guard receipt != nil || decode != nil else { return nil }
            var text = "\(name) · \(count) \(count == 1 ? "frame" : "frames")"
            if let receipt {
                text += " · receipt \(receipt)"
                if let upper = receive_to_enqueue_p95_upper_ms?.value, upper > 0 {
                    text += " · p95 ≤\(upper) ms"
                }
            }
            if let decode { text += " · decode \(decode)" }
            if let seen = receive_to_observation?.value, let n = seen.samples, n > 0, n <= count,
               let observed = seen.milliseconds(for: n) {
                text += " · seen \(n) \(observed)"
            }
            if receipt != nil, let slow = receive_to_enqueue_over_33ms?.value, slow <= count {
                text += " · \(slow) slow"
            }
            return text
        }
    }

    struct Modes: Decodable {
        let fit: Supplemental<Mode>?
        let pixel_perfect: Supplemental<Mode>?
        let sharper_fit: Supplemental<Mode>?
    }
    let final_quic_rtt_us: Supplemental<UInt64>?
    let inter_enqueue: Supplemental<Intervals>?
    let inter_enqueue_over_250ms: Supplemental<UInt64>?
    let since_last_enqueue_us: Supplemental<UInt64>?
    let drawable_misses: Supplemental<UInt64>?
    let by_display_mode: Supplemental<Modes>?

    var summary: String? {
        guard let modes = by_display_mode?.value else { return nil }
        let lines = [modes.fit?.value?.line("Fit"), modes.pixel_perfect?.value?.line("Pixel Perfect"),
                     modes.sharper_fit?.value?.line("Sharper Fit")].compactMap { $0 }
        guard !lines.isEmpty else { return nil }
        return "Avg/peak ms · to enqueue from receipt/decode · seen: count and receipt to observation\n" + lines.joined(separator: "\n")
    }
}

// A reset and a verified generation notice are independent observations.
// Neither a hover wait nor the notice proves the new lane delivered a frame.
private struct VideoRecovery: Decodable {
    let retired_generation: UInt64
    let retired_codec: Supplemental<String>?
    let retired_decoded_idrs: Supplemental<UInt64>?
    let verified_successor_generation: UInt64?
    let retired_reset_observed: Bool
    let retired_decoder_quiescent: Bool
    let renderer_flushed: Bool
    let successor_lane_accepted: Bool
    let successor_first_enqueued: Bool

    func progress(from generation: UInt64) -> String? {
        let verified = verified_successor_generation == generation + 1
        guard retired_generation == generation,
              verified || (verified_successor_generation == nil && retired_reset_observed),
              !successor_lane_accepted || (verified && retired_decoder_quiescent && renderer_flushed),
              !successor_first_enqueued || successor_lane_accepted else { return nil }
        var parts = ["Video restart \(generation)→\(generation + 1)",
                retired_reset_observed ? "Reset seen" : "No reset seen",
                verified ? "Notice verified" : "No verified notice",
                retired_decoder_quiescent ? "Decoder retired" : "Retirement unconfirmed",
                renderer_flushed ? "Renderer flushed" : "Flush unconfirmed",
                successor_lane_accepted ? "Lane accepted" : "No new lane accepted",
                successor_first_enqueued ? "First frame enqueued" : "No first enqueue"]
        if let codec = videoCodec(retired_codec?.value) { parts.append(codec) }
        if let count = retired_decoded_idrs?.value { parts.append("Retired IDRs \(count)") }
        return parts.joined(separator: " · ")
    }
}

private struct ClipboardStats: Decodable {
    let paired: Bool
    let failed: Bool
    let sent: UInt64
    let received: UInt64
    let rejected: UInt64

    var summary: String {
        var state = paired ? "paired" : "not paired"
        if failed { state += ", failed" }
        return "Clipboard · \(state) · \(sent) sent · \(received) received · \(rejected) rejected"
    }
}

// Desktop stdout is a single admission notification followed by a final JSON receipt.
// Early failures can have only a receipt. Never display arbitrary subprocess output.
struct Transcript {
    private struct Message: Decodable {
        let event: String?
        let mode: String?
        let ok: Bool?
        let error: String?
        let failure_stage: Supplemental<String>?
        let codec: Supplemental<String>?
        let clipboard: Supplemental<ClipboardStats>?
        let viewer_timing: Supplemental<ViewerTiming>?
        let video_restarts: Supplemental<UInt32>?
        let video_recovery: Supplemental<VideoRecovery>?
        let second_video_recovery: Supplemental<VideoRecovery>?
        let leases_acquired: Supplemental<UInt64>?
        let hover_resume_requests: Supplemental<UInt32>?
        let restart_hover_waits: Supplemental<UInt32>?
        let restart_hover_resumes: Supplemental<UInt32>?
        let desktop_pauses: Supplemental<UInt32>?
        let return_requests: Supplemental<UInt32>?
        let return_grants: Supplemental<UInt32>?
        let return_written: Supplemental<UInt64>?
        let desktop_reveals: Supplemental<UInt32>?
        let max_reveal_wait_ms: Supplemental<UInt64>?
        let hover_wait_vetoes: Supplemental<UInt32>?
        let acquire_timeouts: Supplemental<UInt32>?
        let key_window_losses: Supplemental<UInt32>?
        let picture_waits: Supplemental<UInt32>?
        let host_releases: Supplemental<UInt32>?
        let picture_refusals: Supplemental<UInt32>?
        let hover_resume_grants: Supplemental<UInt32>?
        let admitted_session_elapsed_ms: Supplemental<UInt64>?
        let window_enqueued: Supplemental<UInt64>?
        let transport_timeout: Supplemental<Bool>?
        let decoder_joined: Supplemental<Bool>?
        let window_disposed: Supplemental<Bool>?
        let shutdown_quiescent: Supplemental<Bool>?
        let local_endpoint_idle: Supplemental<Bool>?

        var desktopTeardown: Bool {
            (window_enqueued?.value ?? 0) > 0 && decoder_joined?.value == true
                && window_disposed?.value == true && shutdown_quiescent?.value == true
                && local_endpoint_idle?.value == true
        }
        let decoded_idrs: Supplemental<UInt64>?
        let renderer_backpressure: Supplemental<UInt64>?

        func summary(for request: SessionRequest, testBuild: Bool, foreground: Bool) -> String? {
            let sharing: String? = request.clipboard == nil ? nil
                : clipboard?.value?.summary ?? "Clipboard · No validated statistics"
            guard testBuild else { return sharing }
            var session = [String]()
            if let label = videoCodec(codec?.value) { session.append(label) }
            if let elapsed = admitted_session_elapsed_ms?.value {
                session.append(String(format: "%.1f s", Double(elapsed) / 1000))
            }
            if let count = window_enqueued?.value {
                session.append("\(count) enqueued")
                if let gaps = viewer_timing?.value?.inter_enqueue_over_250ms?.value, gaps < count {
                    session.append("\(gaps) gaps over 250 ms")
                }
                if count > 1, let gap = viewer_timing?.value?.inter_enqueue?.value,
                   gap.samples == count - 1, let peak = gap.max_us, (gap.mean_us ?? 0) <= peak {
                    session.append("Max gap \(ms(peak)) ms")
                }
            }
            var focus = [String]()
            var renewal = [String]()
            var video = [String]()
            var hover = [String]()
            var pauses = [String]()
            var returned = ""
            if let n = video_restarts?.value { video.append("Video restarts \(n)") }
            if let n = decoded_idrs?.value { video.append("Current stream IDRs \(n)") }
            if let us = viewer_timing?.value?.final_quic_rtt_us?.value {
                video.append("Final QUIC RTT \(ms(us)) ms")
            }
            if mode == Access.control.rawValue {
                if let n = leases_acquired?.value { video.append("Leases acquired \(n)") }
                if let n = hover_resume_requests?.value { hover.append("Hover resume requests \(n) total") }
                if let n = restart_hover_resumes?.value { hover.append("Post-restart resumes requested \(n)") }
                if let n = restart_hover_waits?.value { hover.append("Restart waits \(n)") }
                if let n = desktop_pauses?.value { pauses.append("Desktop pauses \(n)") }
                if let n = desktop_pauses?.value, n > 0,
                   let shown = desktop_reveals?.value, shown <= n,
                   let wait = max_reveal_wait_ms?.value {
                    pauses.append("Reveals \(shown)")
                    if shown > 0 { pauses.append("Max reveal wait \(wait) ms") }
                }
                if let n = desktop_pauses?.value, n > 0,
                   let requests = return_requests?.value, let grants = return_grants?.value, grants <= requests,
                   let writes = return_written?.value {
                    returned = "After last desktop pause · Requests \(requests) · Grants \(grants) · Input frames sent \(writes)"
                }
                if let n = hover_wait_vetoes?.value { pauses.append("Hover waits canceled \(n)") }
                if let n = acquire_timeouts?.value { pauses.append("Grant timeouts \(n)") }
                if let n = key_window_losses?.value { focus.append("Focus losses \(n)") }
                if let n = picture_waits?.value { focus.append("Picture waits \(n)") }
                if let n = host_releases?.value { renewal.append("Host releases \(n)") }
                if let n = picture_refusals?.value { renewal.append("Picture refusals \(n)") }
                if let n = hover_resume_grants?.value { renewal.append("Resume grants \(n)") }
            }
            if let n = renderer_backpressure?.value { focus.append("Busy polls \(n)") }
            if let n = viewer_timing?.value?.drawable_misses?.value { focus.append("Drawable misses \(n)") }
            var teardown = ""
            var tail = ""
            if foreground && request.access == .control {
                func evidence(_ value: Supplemental<Bool>?) -> String {
                    value?.value.map { $0 ? "yes" : "no" } ?? "unreported"
                }
                teardown = "Viewer shutdown · Decoder joined \(evidence(decoder_joined)) · Window disposed \(evidence(window_disposed)) · Decoder quiescent \(evidence(shutdown_quiescent)) · Endpoint idle \(evidence(local_endpoint_idle))"
                if (window_enqueued?.value ?? 0) > 0, let us = viewer_timing?.value?.since_last_enqueue_us?.value {
                    tail = "Enqueue tail \(ms(us)) ms"
                }
            }
            let lines = [sharing ?? "", session.joined(separator: " · "), video.joined(separator: " · "),
                         teardown, tail,
                         ok == false ? video_recovery?.value?.progress(from: 1) ?? "" : "",
                         ok == false ? second_video_recovery?.value?.progress(from: 2) ?? "" : "",
                         hover.joined(separator: " · "), pauses.joined(separator: " · "),
                         returned,
                         renewal.joined(separator: " · "), focus.joined(separator: " · "),
                         viewer_timing?.value?.summary ?? ""].filter { !$0.isEmpty }
            return lines.isEmpty ? nil : lines.joined(separator: "\n")
        }
    }

    private let request: SessionRequest
    private var line = Data()
    private var receipt: Message?
    private var admitted = false
    private(set) var invalid = false

    init(_ request: SessionRequest) { self.request = request }

    mutating func consume(_ bytes: Data, onAdmission: () -> Void) {
        guard !invalid else { return }
        for byte in bytes {
            if byte != 10 {
                guard line.count < 16_384 else { invalid = true; return }
                line.append(byte)
                continue
            }
            guard receipt == nil, let message = try? JSONDecoder().decode(Message.self, from: line) else {
                invalid = true
                return
            }
            line.removeAll(keepingCapacity: true)
            if message.event == "admitted", !admitted, message.ok == nil, message.error == nil {
                admitted = true
                onAdmission()
            } else if message.event == nil, let ok = message.ok,
                      (message.mode == request.access.rawValue || (!ok && message.mode == nil)),
                      ok ? admitted && message.error == nil : message.error != nil {
                receipt = message
            } else {
                invalid = true
                return
            }
        }
    }

    mutating func readFailed() { invalid = true }

    func end(status: Int32, signal: Bool, forced: Bool, build: LauncherBuild) -> SessionEnd {
        if forced { return .failed("The viewer did not respond to Disconnect. Check Windows before reconnecting.") }
        if signal { return .failed("The viewer stopped unexpectedly (signal \(status)).") }
        let consistent = !invalid && line.isEmpty && receipt?.ok == (status == 0)
        let foreground = build.supportsReconnect && request.access == .control
        let summary = consistent && admitted && receipt?.mode == request.access.rawValue
            ? receipt?.summary(for: request, testBuild: build.recordsResults, foreground: foreground) : nil
        if status == 124 {
            return .failed("The viewer timed out. Session cleanup could not be confirmed.", partial: summary)
        }
        guard consistent, let receipt else {
            return .failed("The viewer exited without a consistent final report (exit \(status)).")
        }
        guard let error = receipt.error else { return .completed(summary) }
        if status == 1, admitted, receipt.mode == request.access.rawValue {
            if foreground && receipt.transport_timeout?.value == true
                && receipt.desktopTeardown && receipt.desktop_pauses?.value == 0 {
                return .interrupted(summary)
            }
            if error == "desktop disconnect requested" {
                // Admission can precede the first published picture. Windows
                // cannot verify a desktop disconnect or rearm in that case.
                if request.access == .control && (receipt.window_enqueued?.value ?? 0) == 0 {
                    return .failed("Disconnected before a picture was confirmed. Check Windows before reconnecting.",
                                   partial: summary)
                }
                if foreground && (!receipt.desktopTeardown || receipt.desktop_pauses?.value != 0) {
                    return .failed("Viewer teardown was not confirmed. Check Windows before reconnecting.", partial: summary)
                }
                return .disconnected(summary)
            }
            if error == "view window closed or no longer visible; trial incomplete" { return .closed(summary) }
        }
        let stage = build.recordsResults && admitted ? receipt.failure_stage?.value : nil
        return .failed(failureReason(error, stage: stage), partial: summary)
    }

    private func failureReason(_ error: String, stage: String?) -> String {
        switch stage {
        case "input": return "Input handling failed."
        case "control": return "The control channel failed."
        case "video": return "The video stream failed."
        case "restart_reset": return "The video lane reset without an eligible restart."
        case "restart_notice": return "The viewer could not apply the video restart notice."
        case "restart_retirement": return "The previous video lane did not retire cleanly."
        case "restart_flush": return "The renderer could not flush the previous video lane."
        case "restart_accept": return "The viewer could not accept the next video lane."
        case "restart_handoff": return "The viewer could not hand the next video lane to the decoder."
        case "restart_decoder": return "The decoder stopped while starting the next video lane."
        case "restart_no_picture": return "The next video lane ended before its first frame was enqueued."
        case "restart_timeout": return "The video restart timed out."
        case "decoder": return "Video decoding failed."
        case "renderer": return "Video rendering failed."
        case "timeout": return "The session timed out."
        case "shutdown": return "Session cleanup failed. Check Windows before reconnecting."
        case "window":
            // Rust appends secondary playback failures after the primary.
            // Match only fixed local reasons; never print the appended text.
            switch error.components(separatedBy: "; cleanup: ")[0] {
            case "AppKit title bar geometry unusable":
                return "Title bar change left the window style or size unusable."
            case "AppKit title bar content view not restored":
                return "Title bar change failed to restore the content or keyboard view."
            case "AppKit title bar video layer binding failed":
                return "Title bar change failed to reconnect the video layer."
            case "AppKit title bar exception":
                return "AppKit raised an exception during the title bar change."
            case "AppKit Sharper Fit Metal surface attachment failed":
                return "Sharper Fit could not attach the Metal surface."
            case "AppKit picture fitting failed":
                return "AppKit could not fit the picture to the window."
            case "AppKit event pump failed":
                return "AppKit could not process window events."
            default: return "The viewer window failed."
            }
        case "other": return "The viewer reported an unclassified session failure."
        default: break
        }
        if error.hasPrefix("load pinned host certificate:") {
            return "Check the Windows public certificate file and independently verify its SHA-256 fingerprint."
        }
        if error.hasPrefix("load existing client identity:") {
            return "Union could not load this Mac’s paired identity. Check pairing and Keychain access."
        }
        switch error {
        case "paired admission: handshake_timeout":
            return "QUIC handshake timed out. Check Local Network access for Union and that Windows is listening."
        case "paired admission: handshake_failed":
            return "QUIC handshake failed. Check the pairing and that both sides selected the same access mode."
        case "paired admission: local_socket":
            return "Could not open the Mac network socket. Check this Mac’s IPv4 address and network access."
        case "paired admission: welcome_timeout":
            return "QUIC connected, but Windows did not confirm the session in time."
        case "paired admission: session_rejected":
            return "Session rejected. Check the paired identities, access mode and whether Windows is already in use."
        case "paired admission: control_closed":
            return "The connection closed before Windows confirmed the session. Check the Windows report."
        default: break
        }
        if error.hasPrefix("paired admission:") || error.contains("before admission") {
            return "Could not join Windows. Check both addresses, pairing and the matching host access mode."
        }
        if error.contains("cleanup:") || error.contains("teardown") {
            return "Session cleanup could not be confirmed. Check the Windows host before reconnecting."
        }
        if error.contains("deadline") || error.contains("timed out") {
            return "The session timed out. Check the network and Windows host before reconnecting."
        }
        return admitted ? "The session was interrupted. Check the Windows host and network before reconnecting."
                        : "The viewer could not start the session. Check the pairing and Windows host."
    }
}

@MainActor
final class Viewer {
    enum Event { case admitted, reportError, ended(SessionEnd) }
    private let process = Process()
    private let input = Pipe()
    private(set) var stopping = false
    let playbackAudio: Bool
    private var forced = false

    init(executable: URL, peer: Peer, request: SessionRequest, build: LauncherBuild,
         notify: @escaping @MainActor (Event) -> Void) throws {
        let output = Pipe()
        playbackAudio = request.playbackAudio
        if playbackAudio {
            let fd = input.fileHandleForWriting.fileDescriptor
            guard fcntl(fd, F_SETNOSIGPIPE, 1) != -1, fcntl(fd, F_SETFL, O_NONBLOCK) != -1 else {
                throw ValidationError("Could not initialize playback controls.")
            }
        }
        process.executableURL = executable
        process.arguments = peer.arguments(for: request)
        var environment = ["UNION_DESKTOP": "1"]
        if build == .trial { environment["UNION_EPHEMERAL_DISPLAY"] = "1" }
        process.environment = environment
        process.standardInput = input
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        try process.run()

        // Drain before waiting so even a full pipe cannot deadlock termination. Deliver events
        // on one FIFO, including a receipt written just before process exit.
        let reader = output.fileHandleForReading
        DispatchQueue.global(qos: .userInitiated).async { [self, process] in
            var transcript = Transcript(request)
            var buffer = Data(count: 4096)
            while !transcript.invalid {
                let count = buffer.withUnsafeMutableBytes { bytes in
                    Darwin.read(reader.fileDescriptor, bytes.baseAddress, bytes.count)
                }
                if count == 0 { break }
                if count < 0 {
                    if errno == EINTR { continue }
                    transcript.readFailed()
                    break
                }
                transcript.consume(buffer.prefix(count)) {
                    DispatchQueue.main.async { if !self.stopping { notify(.admitted) } }
                }
            }
            if transcript.invalid {
                DispatchQueue.main.async {
                    self.stop()
                    notify(.reportError)
                }
            }
            try? reader.close()
            process.waitUntilExit()
            let result = transcript
            DispatchQueue.main.async {
                notify(.ended(result.end(status: process.terminationStatus,
                                         signal: process.terminationReason == .uncaughtSignal,
                                         forced: self.forced, build: build)))
            }
        }
    }

    func playbackControl(_ command: UInt8) {
        guard playbackAudio && !stopping && process.isRunning else { return }
        var byte = command
        _ = Darwin.write(input.fileHandleForWriting.fileDescriptor, &byte, 1)
    }

    func stop() {
        guard !stopping else { return }
        stopping = true
        // EOF also requests shutdown if the launcher itself exits unexpectedly.
        try? input.fileHandleForWriting.close()
        DispatchQueue.main.asyncAfter(deadline: .now() + 6) { [weak self] in
            guard let self, self.process.isRunning else { return }
            self.forced = true
            self.process.terminate()
        }
    }
}
