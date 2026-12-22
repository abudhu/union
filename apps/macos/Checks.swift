import Darwin
import Foundation

// Standalone checks. AppKit launcher surfaces stay offscreen; no real preferences, Keychain or LAN access.
@main
@MainActor
struct Checks {
    static let fingerprint = String(repeating: "aB", count: 32)
    static let path = "/offline/host file;$(test).union-peer"
    static let admission = #"{"event":"admitted"}"# + "\n"
    static let both = SessionRequest(.control, toMac: true, toWindows: true)
    static let clipboard = #""clipboard":{"paired":true,"failed":false,"sent":3,"received":2,"rejected":1,"text":"private"}"#
    static let shared = "Clipboard · paired · 3 sent · 2 received · 1 rejected"
    static let teardown = #""decoder_joined":true,"window_disposed":true,"shutdown_quiescent":true,"local_endpoint_idle":true,"desktop_pauses":0"#
    static let disconnect = #"{"mode":"connect_control","ok":false,"error":"desktop disconnect requested","window_enqueued":1,\#(teardown)}"# + "\n"

    static func main() throws {
        let peer = try Peer(host: "192.168.1.2", port: "54321", local: "172.16.0.9",
                            certificate: path, pin: fingerprint, placement: .left)
        if CommandLine.arguments.count > 1 {
            // Send admission, then wait for the *actual* launcher's stdin EOF. Waiting for
            // a final report before delivering admission would deadlock this exchange.
            let trial = CommandLine.arguments.contains("--clipboard")
            let request = trial ? both : SessionRequest(.control)
            precondition(CommandLine.arguments.dropFirst().elementsEqual(peer.arguments(for: request)))
            precondition(ProcessInfo.processInfo.environment["UNION_DESKTOP"] == "1")
            precondition(ProcessInfo.processInfo.environment["UNION_EPHEMERAL_DISPLAY"] == (trial ? "1" : nil))
            try FileHandle.standardOutput.write(contentsOf: Data(admission.utf8))
            let byte = try FileHandle.standardInput.read(upToCount: 1)
            precondition(byte?.isEmpty != false)
            let stopped = #"{"mode":"connect_control","ok":false,"error":"desktop disconnect requested","window_enqueued":1,\#(clipboard),\#(teardown)}"# + "\n"
            try FileHandle.standardOutput.write(contentsOf: Data(stopped.utf8))
            exit(1)
        }

        precondition(Peer.restore(peer.preferences) == peer)
        var trial = peer.preferences
        trial["host"] = "10.0.0.1"
        trial["placement"] = "right-half"
        let preset = LauncherPreset(info: ["UnionInteractiveTestPeer": trial])
        let packaged = preset.restore(peer.preferences)!
        precondition(packaged.arguments(for: SessionRequest(preset.access(for: packaged))) ==
                     ["--connect-control", "172.16.0.9", "10.0.0.1:54321", path,
                      fingerprint.lowercased(), "--placement", "right-half", "--json"])
        precondition(preset.access(for: peer) == .view)
        precondition(preset.restore("left-half") == packaged)
        precondition(preset.preference(afterAdmission: packaged, remember: true) == nil)
        let standard = LauncherPreset(info: ["UnionViewerSHA256": fingerprint.lowercased()])
        precondition(standard.build == .standard && standard.restore(nil) == nil)
        precondition(standard.restore(trial) == packaged && standard.access(for: packaged) == .view)
        precondition(SessionRequest(.control).confirmation(for: .standard).contains("fresh approval"))
        precondition(!SessionRequest(.view).confirmation(for: .standard).contains("fresh approval"))
        precondition(standard.preference(afterAdmission: peer, remember: false) == nil)
        let desktop = LauncherPreset(info: ["UnionInteractiveTestPeer": trial, "UnionInteractiveDesktop": true])
        var placed = packaged
        placed.placement = .left
        let position = desktop.preference(afterAdmission: placed, remember: true)
        var privateSelection = PairingSelection(desktop, saved: nil)
        precondition(privateSelection.change(to: placed, remember: false))
        let optOut = privateSelection.admitted(placed)
        precondition(optOut == nil && desktop.restore(optOut) == packaged)
        checkSelection(peer, packaged: packaged, desktop: desktop, trial: preset)
        precondition(desktop.restore(position) == placed && desktop.access(for: placed) == .control)
        precondition(desktop.restore(peer.preferences) == packaged && desktop.access(for: peer) == .view)
        precondition(desktop.restore("invalid") == packaged)
        trial["pin"] = ""
        precondition(LauncherPreset(info: ["UnionInteractiveTestPeer": trial]).restore(peer.preferences) == nil)
        precondition(Set(peer.preferences.keys) == ["host", "port", "local", "certificate", "pin", "placement"])
        let view = SessionRequest(.view, toMac: true, toWindows: true, imagesToMac: true, imagesToWindows: true)
        precondition(peer.arguments(for: view) == ["--connect-view", "172.16.0.9", "192.168.1.2:54321",
                                                  path, fingerprint.lowercased(), "--placement", "left-half", "--json"])
        for (request, option, direction) in [
            (SessionRequest(.control, toMac: true), "to-mac", "Windows → Mac"),
            (SessionRequest(.control, toWindows: true), "to-windows", "Mac → Windows"),
            (both, "both", "Mac ↔ Windows")
        ] {
            precondition(peer.arguments(for: request) ==
                         ["--connect-control", "172.16.0.9", "192.168.1.2:54321", path, fingerprint.lowercased(),
                          "--placement", "left-half", "--clipboard", option, "--json"])
            let consent = request.confirmation(for: .desktop)
            let connected = request.admitted(for: .desktop)
            precondition(consent.contains(direction) && consent.contains("plain text"))
            precondition(connected.contains(direction) && connected.contains("requested"))
            precondition(connected.contains("unconfirmed") && connected.contains("still sent"))
            precondition(consent.contains("fresh approval") && connected.contains("fresh approval"))
        }
        let images = SessionRequest(.control, imagesToMac: true)
        precondition(Array(peer.arguments(for: images).suffix(3)) == ["--image-clipboard", "to-mac", "--json"])
        precondition(!peer.arguments(for: images).contains("--clipboard"))
        precondition(images.confirmation(for: .desktop).contains("Windows → Mac") && images.confirmation(for: .desktop).contains("screenshots"))
        precondition(images.admitted(for: .desktop).contains("Images requested"))
        let audio = SessionRequest(.control, playbackAudio: true)
        precondition(peer.arguments(for: audio).suffix(2) == ["--playback-audio", "--json"])
        precondition(audio.confirmation(for: .desktop).contains("No microphones"))
        precondition(!peer.arguments(for: SessionRequest(.view, playbackAudio: true)).contains("--playback-audio"))
        let mixed = SessionRequest(.control, toWindows: true, filesToMac: true,
                                   imagesToMac: true, imagesToWindows: true, playbackAudio: true)
        precondition(Array(peer.arguments(for: mixed).suffix(8)) == ["--clipboard", "to-windows", "--file-clipboard", "to-mac", "--image-clipboard", "both", "--playback-audio", "--json"])
        trial = packaged.preferences
        trial["clipboard"] = "both"
        trial["images"] = "both"
        let restored = LauncherPreset(info: ["UnionInteractiveTestPeer": trial])
        let reconnect = SessionRequest(restored.access(for: restored.restore(nil)!))
        precondition(!packaged.arguments(for: reconnect).contains("--clipboard"))
        precondition(reconnect.admitted(for: .trial).contains("Plain text off"))
        for flag in ["--file-clipboard", "--image-clipboard", "--playback-audio"] {
            precondition(!packaged.arguments(for: reconnect).contains(flag))
        }
        let files = SessionRequest(.control, filesToMac: true)
        precondition(peer.arguments(for: files).suffix(3) == ["--file-clipboard", "to-mac", "--json"])
        precondition(!peer.arguments(for: files).contains("--clipboard"))
        precondition(files.confirmation(for: .desktop).contains("Files are never shared automatically"))
        precondition(!peer.arguments(for: SessionRequest(.view, filesToWindows: true)).contains("--file-clipboard"))
        precondition(!reconnect.confirmation(for: .trial).contains("fresh approval"))
        for (key, value) in [("host", "172.32.0.1"), ("host", "172.16.0.9"), ("local", "127.0.0.1"),
                             ("host", "192.168.001.1"), ("port", "0"), ("port", "65536"), ("pin", "abcd"),
                             ("certificate", "--probe-input-window"), ("certificate", "/tmp/a\0b"),
                             ("placement", "--json")] {
            var saved = peer.preferences
            saved[key] = value
            precondition(Peer.restore(saved) == nil)
        }
        let success = #"{"mode":"connect_view","ok":true,"error":null}"# + "\n"
        func result(_ input: String, status: Int32 = 0, signal: Bool = false, forced: Bool = false,
                    build: LauncherBuild = .trial, access: Access = .view, request: SessionRequest? = nil) -> SessionEnd {
            var report = Transcript(request ?? SessionRequest(access))
            for byte in input.utf8 { report.consume(Data([byte])) {} }
            return report.end(status: status, signal: signal, forced: forced, build: build)
        }
        precondition(result(admission + success) == .completed(nil))
        let timeout = #"{"mode":"connect_control","ok":false,"error":"control stream failed","window_enqueued":1,"transport_timeout":true,"viewer_timing":{"since_last_enqueue_us":610000},\#(teardown)}"# + "\n"
        for build in [LauncherBuild.standard, .desktop] {
            let clean = result(admission + disconnect, status: 1, build: build, request: both)
            let interrupted = result(admission + timeout, status: 1, build: build, request: both)
            if build == .desktop {
                guard case .interrupted(let shutdownEvidence?) = interrupted else { fatalError("verified transport timeout did not offer reconnect") }
                precondition(shutdownEvidence.contains("Viewer shutdown · Decoder joined yes · Window disposed yes · Decoder quiescent yes · Endpoint idle yes"))
                precondition(shutdownEvidence.contains("Enqueue tail 610.0 ms"))
                for (field, label) in [("decoder_joined", "Decoder joined"), ("window_disposed", "Window disposed"),
                                       ("shutdown_quiescent", "Decoder quiescent"), ("local_endpoint_idle", "Endpoint idle")] {
                    let refused = timeout.replacingOccurrences(of: "\"\(field)\":true", with: "\"\(field)\":\"private\"")
                    guard case .failed(_, let detail?) = result(admission + refused, status: 1, build: build, request: both),
                          detail.contains("\(label) unreported"), !detail.contains("private") else { fatalError(field) }
                }
            }
            for boundary in [disconnect, timeout] {
                for field in ["decoder_joined", "window_disposed", "shutdown_quiescent", "local_endpoint_idle"] {
                    let refused = boundary.replacingOccurrences(of: "\"\(field)\":true", with: "\"\(field)\":false")
                    guard case .failed = result(admission + refused, status: 1, build: build, request: both) else { fatalError(field) }
                }
                let changed = boundary.replacingOccurrences(of: "\"desktop_pauses\":0", with: "\"desktop_pauses\":1")
                guard case .failed = result(admission + changed, status: 1, build: build, request: both) else { fatalError("desktop changed") }
            }
            checkReconnect(peer, build: build, clean: clean, interrupted: interrupted, other: [
                result(admission + #"{"mode":"connect_control","ok":false,"error":"desktop disconnect requested","window_enqueued":0}"# + "\n", status: 1, build: build, request: both),
                result(admission + #"{"mode":"connect_control","ok":false,"error":"desktop disconnect requested"}"# + "\n", status: 1, build: build, request: both),
                result(admission + #"{"mode":"connect_control","ok":false,"error":"desktop disconnect requested","window_enqueued":true}"# + "\n", status: 1, build: build, request: both),
                result(disconnect, status: 1, build: build, request: both),
                result(timeout, status: 1, build: build, request: both),
                result(admission + #"{"ok":false,"error":"desktop disconnect requested"}"# + "\n", status: 1, build: build, request: both),
                result(admission + disconnect, status: 2, build: build, request: both),
                result(admission + disconnect, status: 1, forced: true, build: build, request: both),
                result(admission + disconnect, status: 1, signal: true, build: build, request: both),
                result(admission + disconnect + "{", status: 1, build: build, request: both),
                result(admission + success, build: build)
            ])
        }
        guard case .failed = result(admission + timeout, status: 1, build: .trial, request: both) else {
            fatalError("Timed trial must not offer reconnect")
        }
        let timing = #""viewer_timing":{"by_display_mode":{"sharper_fit":{"enqueued":2,"receive_to_enqueue_over_33ms":1,"receive_to_enqueue":{"samples":2,"mean_us":21500,"max_us":34000},"decode_to_enqueue":{"samples":2,"mean_us":4000,"max_us":6000}},"untrusted text":{"enqueued":3},"fit":{"enqueued":1,"receive_to_enqueue":{"samples":1,"mean_us":9000,"max_us":9000}}}}"#
        let measured = admission + #"{"mode":"connect_view","ok":true,\#(timing)}"# + "\n"
        guard case .completed(let summary?) = result(measured),
              summary.contains("Fit · 1 frame · receipt 9.0/9.0"),
              summary.contains("Sharper Fit · 2 frames · receipt 21.5/34.0 · decode 4.0/6.0 · 1 slow"),
              !summary.contains("untrusted text"), !summary.contains("Pixel Perfect") else {
            fatalError("Missing or untrusted mode feedback")
        }
        precondition(result(measured, build: .standard) == .completed(nil))
        let synced = admission + #"{"mode":"connect_control","ok":true,\#(clipboard),\#(timing)}"# + "\n"
        precondition(result(synced, build: .standard, request: both) == .completed(shared))
        precondition(result(synced, request: both) == .completed(shared + "\n" + summary))
        precondition(result(synced, access: .control) == .completed(summary))
        let injected = admission + #"{"mode":"connect_view","ok":true,\#(clipboard)}"# + "\n"
        precondition(result(injected, request: view) == .completed(nil))
        let syncFailed = admission + #"{"mode":"connect_control","ok":false,"error":"private","clipboard":{"paired":false,"failed":true,"sent":0,"received":0,"rejected":0}}"# + "\n"
        guard case .failed(_, let stoppedSharing?) = result(syncFailed, status: 1, build: .standard, request: both),
              stoppedSharing.contains("failed"), !stoppedSharing.contains("private"),
              case .failed(_, nil) = result(synced, status: 1, request: both),
              case .failed(_, nil) = result(String(syncFailed.dropFirst(admission.count)), status: 1, request: both) else {
            fatalError("Clipboard diagnostics escaped the validated admission and completion envelope")
        }
        let lost = synced.replacingOccurrences(of: #""failed":false"#, with: #""failed":true"#)
        guard case .completed(let ended?) = result(lost, build: .standard, request: both),
              ended.contains("paired, failed"), ended.contains("3 sent") else {
            fatalError("A later clipboard failure hid earlier transfers or looked like continued sharing")
        }
        let corrupt = synced.replacingOccurrences(of: #""sent":3"#, with: #""sent":"private""#)
        guard case .completed(let incomplete?) = result(corrupt, request: both),
              incomplete.contains("Clipboard"), incomplete.contains(summary),
              !incomplete.contains("private"), !incomplete.contains("paired") else {
            fatalError("Malformed clipboard stats changed independent timing data or implied successful sharing")
        }
        let partial = admission + #"{"mode":"connect_view","ok":true,"viewer_timing":{"by_display_mode":{"fit":{"enqueued":1}}}}"# + "\n"
        precondition(result(partial) == .completed(nil))
        let stopped = admission + #"{"mode":"connect_view","ok":false,"error":"desktop disconnect requested",\#(timing)}"# + "\n"
        precondition(result(stopped, status: 1) == .disconnected(summary))
        precondition(result(stopped, status: 1, build: .standard) == .disconnected(nil))
        let failed = admission + #"{"mode":"connect_view","ok":false,"error":"untrusted text 192.168.1.2","failure_stage":"video",\#(timing)}"# + "\n"
        let interrupted = result(failed, status: 1)
        let report = TrialResult(interrupted, build: .trial)!
        let desktopReport = TrialResult(interrupted, build: .desktop, endedAt: Date(timeIntervalSince1970: 1234.5))!
        precondition(desktopReport.fileText.hasSuffix("\nended_unix_ms=1234500\n"))
        precondition(desktopReport.text.contains(summary) && desktopReport.text.contains("video stream"))
        precondition(!desktopReport.text.contains("untrusted text") && !desktopReport.text.contains("Trial"))
        guard case .failed(_, let frames) = interrupted, frames == summary,
              report.text.contains("Trial failed"), report.text.contains("video stream"),
              report.text.contains(summary), !report.text.contains("untrusted text"),
              !report.text.contains(peer.host), !report.text.contains("viewer_timing") else {
            fatalError("Lost partial timing or disclosed child output")
        }
        let ordinary = result(failed, status: 1, build: .standard)
        guard case .failed(let ordinaryReason, nil) = ordinary,
              !ordinaryReason.contains("video stream"), !ordinaryReason.contains("untrusted text"),
              TrialResult(ordinary, build: .standard) == nil else {
            fatalError("Test diagnostics escaped into a regular session")
        }
        for (error, expected) in [
            ("AppKit title bar geometry unusable", "window style or size"),
            ("AppKit title bar content view not restored", "content or keyboard view"),
            ("AppKit title bar video layer binding failed", "reconnect the video layer"),
            ("AppKit title bar exception", "exception during the title bar change"),
            ("AppKit Sharper Fit Metal surface attachment failed", "attach the Metal surface"),
            ("AppKit picture fitting failed", "fit the picture"),
            ("AppKit event pump failed", "process window events"),
            ("AppKit title bar exception; cleanup: private", "exception during the title bar change"),
            ("AppKit title bar exception: private", "The viewer window failed."),
            ("private", "The viewer window failed.")
        ] {
            let input = admission + #"{"mode":"connect_control","ok":false,"failure_stage":"window","error":"\#(error)","window_enqueued":3,"renderer_backpressure":4,"viewer_timing":{"inter_enqueue":{"samples":2,"mean_us":200000,"max_us":300670}}}"# + "\n"
            let text = TrialResult(result(input, status: 1, access: .control), build: .trial)!.text
            precondition(text.contains(expected) && !text.contains(error))
            precondition(text.contains("Max gap 300.7 ms") && text.contains("Busy polls 4") && !text.contains("private"))
        }
        let cleanup = admission + #"{"mode":"connect_view","ok":false,"failure_stage":"shutdown","error":"AppKit title bar exception"}"# + "\n"
        guard case .failed(let reason, nil) = result(cleanup, status: 1), reason.contains("cleanup failed") else {
            fatalError("Window failure masked failed shutdown")
        }
        let badGap = admission + #"{"mode":"connect_view","ok":true,"window_enqueued":2,"renderer_backpressure":-1,"viewer_timing":{"inter_enqueue":{"samples":2,"mean_us":10,"max_us":500000}}}"# + "\n"
        precondition(result(badGap) == .completed("2 enqueued"))
        let idrs = admission + #"{"mode":"connect_view","ok":true,"codec":"hevc","decoded_idrs":3}"# + "\n"
        precondition(result(idrs) == .completed("HEVC Main\nCurrent stream IDRs 3"))
        for (codec, expected) in [("h264", "H.264 · "), ("hevc", "HEVC Main · "), ("untrusted text", "")] {
            let receipt = admission + #"{"mode":"connect_view","ok":true,"codec":"\#(codec)","window_enqueued":2}"# + "\n"
            precondition(result(receipt) == .completed(expected + "2 enqueued"))
        }
        let missing = admission + #"{"mode":"connect_view","ok":false,"error":"untrusted text","failure_stage":"input"}"# + "\n"
        let noFrames = TrialResult(result(missing, status: 1), build: .trial)!
        precondition(noFrames.text.contains("Input handling failed") && noFrames.text.contains("No validated"))
        let malformed = admission + #"{"mode":"connect_view","ok":false,"error":"untrusted text","failure_stage":"untrusted text","viewer_timing":{"by_display_mode":{"fit":{"enqueued":-1},"sharper_fit":{"enqueued":2,"receive_to_enqueue":{"samples":1,"mean_us":2,"max_us":3},"decode_to_enqueue":{"samples":2,"mean_us":5,"max_us":3}},"pixel_perfect":{"enqueued":1,"decode_to_enqueue":"untrusted text","receive_to_enqueue":{"samples":1,"mean_us":500,"max_us":500},"receive_to_enqueue_over_33ms":2}}}}"# + "\n"
        let sanitized = TrialResult(result(malformed, status: 1), build: .trial)!.text
        precondition(sanitized.contains("Trial failed") && sanitized.contains("Pixel Perfect · 1 frame · receipt 0.5/0.5"))
        precondition(!sanitized.contains("Fit") && !sanitized.contains("untrusted text") && !sanitized.contains("2 slow"))
        let badTiming = admission + #"{"mode":"connect_view","ok":true,"viewer_timing":"untrusted text"}"# + "\n"
        precondition(result(badTiming) == .completed(nil))
        let invalidCounts = admission + #"{"mode":"connect_control","ok":true,"video_restarts":-1,"leases_acquired":false,"hover_resume_requests":4294967296,"restart_hover_waits":"untrusted text","restart_hover_resumes":null,"viewer_timing":{"final_quic_rtt_us":-1}}"# + "\n"
        precondition(result(invalidCounts, access: .control) == .completed(nil))
        let turnover = admission + #"{"mode":"connect_control","ok":false,"failure_stage":"video","error":"untrusted text","video_restarts":1,"leases_acquired":4,"hover_resume_requests":3,"restart_hover_waits":1,"restart_hover_resumes":1,"viewer_timing":{"final_quic_rtt_us":7250,"by_display_mode":{"fit":{"enqueued":2750,"receive_to_enqueue":{"samples":2750,"mean_us":9000,"max_us":42000}}}}}"# + "\n"
        let recovered = result(turnover, status: 1, access: .control)
        let diagnostic = TrialResult(recovered, build: .trial)!.text
        precondition(diagnostic.contains("Video restarts 1 · Final QUIC RTT 7.2 ms · Leases acquired 4"))
        precondition(diagnostic.contains("Hover resume requests 3 total · Post-restart resumes requested 1 · Restart waits 1"))
        precondition(diagnostic.contains("Fit · 2750 frames") && !diagnostic.contains("untrusted text"))
        guard case .failed(_, nil) = result(turnover, status: 1, build: .standard, access: .control) else {
            fatalError("Control diagnostics escaped into a regular session")
        }
        let resetOnly = #""video_recovery":{"retired_generation":1,"verified_successor_generation":null,"retired_reset_observed":true,"retired_decoder_quiescent":true,"renderer_flushed":false,"successor_lane_accepted":false,"successor_first_enqueued":false}"#
        let first = #""video_recovery":{"retired_generation":1,"verified_successor_generation":2,"retired_reset_observed":false,"retired_decoder_quiescent":true,"renderer_flushed":true,"successor_lane_accepted":true,"successor_first_enqueued":true}"#
        let second = #""second_video_recovery":{"retired_generation":2,"verified_successor_generation":3,"retired_reset_observed":true,"retired_decoder_quiescent":true,"renderer_flushed":true,"successor_lane_accepted":true,"successor_first_enqueued":false}"#
        func restart(_ stage: String, _ fields: String, testBuild: Bool = true) -> SessionEnd {
            let input = admission + #"{"mode":"connect_control","ok":false,"failure_stage":"\#(stage)","error":"private; cleanup: fake","restart_hover_waits":1,\#(fields)}"# + "\n"
            return result(input, status: 1, build: testBuild ? .trial : .standard, access: .control)
        }
        for (codec, label) in [("hevc", "HEVC Main"), ("private", "")] {
            let fields = resetOnly.dropLast() + #","retired_codec":"\#(codec)","retired_decoded_idrs":7}"#
            guard case .failed(_, let line?) = restart("restart_timeout", String(fields)),
                  line.contains("Retired IDRs 7"), !line.contains("private"),
                  label.isEmpty || line.contains(label) else { fatalError("Invalid retired codec summary") }
        }
        guard case .failed(let timeout, let pending?) = restart("restart_timeout", resetOnly),
              timeout.contains("restart timed out"), pending.contains("Reset seen · No verified notice"),
              pending.contains("Decoder retired · Flush unconfirmed · No new lane accepted · No first enqueue"),
              case .failed(let reset, let progress?) = restart("restart_reset", first + "," + second),
              reset.contains("video lane reset"), !reset.contains("private"), !progress.contains("private"),
              progress.contains("1→2 · No reset seen · Notice verified"),
              progress.contains("Lane accepted · First frame enqueued"),
              progress.contains("2→3 · Reset seen · Notice verified"),
              progress.contains("Lane accepted · No first enqueue"),
              case .failed(let shutdown, _) = restart("shutdown", first + "," + second),
              shutdown.contains("cleanup failed"),
              case .failed(_, nil) = restart("restart_reset", first + "," + second, testBuild: false) else {
            fatalError("Lost or misclassified interrupted video restart")
        }
        for bad in [resetOnly.replacingOccurrences(of: "null", with: "3"),
                    resetOnly.replacingOccurrences(of: "null", with: #""private""#),
                    first.replacingOccurrences(of: #""successor_lane_accepted":true"#, with: #""successor_lane_accepted":false"#),
                    #""video_recovery":"private""#] {
            guard case .failed(let reason, let other?) = restart("input", bad),
                  reason == "Input handling failed.", other == "Restart waits 1" else {
                fatalError("Untrusted restart progress changed an independent input failure")
            }
        }
        for input in [String(failed.dropFirst(admission.count)), failed + "{",
                      admission + #"{"ok":false,"error":"untrusted text",\#(timing)}"# + "\n"] {
            guard case .failed(_, nil) = result(input, status: 1) else {
                fatalError("Accepted timings without a consistent admitted receipt for this mode")
            }
        }
        let pause = admission + #"{"mode":"connect_control","ok":true,"desktop_pauses":1,"hover_wait_vetoes":3,"acquire_timeouts":2}"# + "\n"
        precondition(result(pause, access: .control) ==
                     .completed("Desktop pauses 1 · Hover waits canceled 3 · Grant timeouts 2"))
        let returned = admission + #"{"mode":"connect_control","ok":true,"desktop_pauses":3,"desktop_reveals":2,"max_reveal_wait_ms":31,"return_requests":2,"return_grants":1,"return_written":37}"# + "\n"
        precondition(result(returned, access: .control) ==
                     .completed("Desktop pauses 3 · Reveals 2 · Max reveal wait 31 ms\nAfter last desktop pause · Requests 2 · Grants 1 · Input frames sent 37"))
        let untrusted = admission + #"{"mode":"connect_control","ok":true,"desktop_pauses":"private","hover_wait_vetoes":false,"acquire_timeouts":-1}"# + "\n"
        precondition(result(untrusted, access: .control) == .completed(nil))
        let evidence = admission + #"{"mode":"connect_control","ok":true,"key_window_losses":2,"picture_waits":5,"admitted_session_elapsed_ms":720400,"video_restarts":2,"enqueued":2,"window_enqueued":12345,"viewer_timing":{"inter_enqueue_over_250ms":6,"by_display_mode":{"sharper_fit":{"enqueued":12345,"receive_to_enqueue":{"samples":12345,"mean_us":6100,"max_us":23100},"receive_to_enqueue_p95_upper_ms":10}}}}"# + "\n"
        guard case .completed(let stats?) = result(evidence, access: .control),
              stats.contains("Focus losses 2 · Picture waits 5"),
              stats.contains("720.4 s · 12345 enqueued · 6 gaps over 250 ms"),
              stats.contains("receipt 6.1/23.1 · p95 ≤10 ms") else {
            fatalError("Missing focus or stage timings")
        }
        let seen = admission + #"{"mode":"connect_control","ok":true,"host_releases":3,"picture_refusals":1,"hover_resume_grants":2,"viewer_timing":{"drawable_misses":4,"by_display_mode":{"sharper_fit":{"enqueued":10,"receive_to_enqueue":{"samples":10,"mean_us":5000,"max_us":7200},"receive_to_observation":{"samples":7,"mean_us":15500,"max_us":29000}}}}}"# + "\n"
        guard case .completed(let observed?) = result(seen, access: .control),
              observed.contains("Host releases 3 · Picture refusals 1 · Resume grants 2"),
              observed.contains("Drawable misses 4"), observed.contains("seen 7 15.5/29.0") else {
            fatalError("Lost distinct observation or renewal diagnostics")
        }
        try checkPersistence(report, replacement: noFrames)
        for outcome in [result(success), result(admission + success, status: 1), result(admission + disconnect, status: 1),
                        result(admission + admission + success), result(admission + success + "{"),
                        result(admission + success, status: 9, signal: true), result("", status: 124),
                        result(admission + #"{"ok":false,"error":"desktop disconnect requested; cleanup: failed"}"# + "\n", status: 1),
                        result(admission + #"{"ok":false,"error":"input window closed or pump failed"}"# + "\n", status: 1)] {
            guard case .failed = outcome else { fatalError("Incorrect success or disconnect") }
        }
        for (reason, expected) in [("handshake_timeout", "handshake timed out"),
                                   ("handshake_failed", "handshake failed"),
                                   ("local_socket", "Mac network socket"),
                                   ("welcome_timeout", "QUIC connected"),
                                   ("session_rejected", "Session rejected"),
                                   ("control_closed", "connection closed")] {
            let failure = "{\"ok\":false,\"error\":\"paired admission: \(reason)\"}\n"
            guard case .failed(let message, nil) = result(failure, status: 1), message.contains(expected) else {
                fatalError("Lost the admission failure stage: \(reason)")
            }
        }
        let denied = result(#"{"ok":false,"error":"paired admission: untrusted text"}"# + "\n", status: 1)
        guard case .failed(let message, nil) = denied, !message.contains("untrusted text") else {
            fatalError("Untrusted child text reached the UI")
        }

        let run = try Lifecycle(peer)
        withExtendedLifetime(run) { RunLoop.main.run() }
    }

    static func checkSelection(_ peer: Peer, packaged: Peer, desktop: LauncherPreset, trial: LauncherPreset) {
        let standard = LauncherPreset(info: [:])
        var selected = PairingSelection(standard, saved: peer.preferences)
        precondition(selected.peer == peer && selected.isReconnect && selected.access == .view)
        var changed = peer.preferences
        changed["pin"] = String(repeating: "c", count: 64)
        let other = Peer.restore(changed)!
        selected.change(to: other, remember: false)
        precondition(!selected.isReconnect)
        precondition(selected.admitted(peer) == nil && selected.peer == other && !selected.isReconnect)
        precondition(selected.admitted(other) == nil)
        precondition(selected.isReconnect && selected.access == .view)
        selected.forget()
        precondition(selected.peer == nil && !selected.isReconnect)
        precondition(selected.admitted(other) == nil && selected.peer == nil)
        selected.change(to: other, remember: true)
        precondition(!selected.isReconnect)
        let saved = selected.admitted(other)
        precondition(saved as? [String: String] == other.preferences)
        precondition(PairingSelection(standard, saved: saved).access == .view)

        var workday = PairingSelection(desktop, saved: nil)
        precondition(workday.peer == packaged && workday.access == .control && !workday.isReconnect)
        precondition(!workday.change(to: other, remember: true) && workday.peer == packaged)
        workday.change(to: peer, remember: true)
        let custom = workday.admitted(peer)
        let record = custom as! [String: [String: String]]
        precondition(record == ["preset": packaged.preferences, "selection": peer.preferences])
        let restored = PairingSelection(desktop, saved: custom)
        precondition(restored.peer == peer && restored.access == .view)
        precondition(desktop.preference(afterAdmission: other, remember: true) == nil)
        precondition(desktop.restore(["preset": packaged.preferences, "selection": changed]) == packaged)
        changed["pin"] = peer.pin
        changed["local"] = "127.0.0.1"
        precondition(desktop.restore(["preset": packaged.preferences, "selection": changed]) == packaged)
        let updated = LauncherPreset(info: ["UnionInteractiveTestPeer": other.preferences, "UnionInteractiveDesktop": true])
        precondition(updated.restore(custom) == other)
        precondition(trial.restore(custom) == packaged && trial.preference(afterAdmission: peer, remember: true) == nil)
        workday.forget()
        precondition(workday.peer == packaged && !workday.isReconnect && workday.access == .control)
    }

    static func checkReconnect(_ peer: Peer, build: LauncherBuild, clean: SessionEnd, interrupted: SessionEnd, other: [SessionEnd]) {
        let now: TimeInterval = 9 * 60 * 60
        var state = Reconnect.idle
        guard case .interrupted = interrupted else { fatalError("Verified transport timeout did not offer reconnect") }
        for (ineligibleBuild, access) in [(build, Access.view), (.trial, .control)] {
            state.admitted(access, build: ineligibleBuild)
            state.stop(reconnect: true)
            precondition(state.ended(clean, now: now) == nil)
            state.admitted(access, build: ineligibleBuild)
            precondition(state.ended(interrupted, now: now) == nil)
        }
        func requestStop() {
            state.admitted(.control, build: build)
            state.stop(reconnect: true)
        }
        for outcome in other {
            requestStop()
            precondition(state.ended(outcome, now: now) == nil && !state.pending)
        }
        state.admitted(.control, build: build)
        state.stop(reconnect: false)
        precondition(state.ended(clean, now: now) == nil)
        requestStop()
        precondition(state.confirmation(UUID(), now: now) == nil)
        state.stop(reconnect: false) // Quit or cancel during teardown.
        precondition(state.ended(clean, now: now) == nil)
        requestStop()
        precondition(clean.notice(for: build).contains("Windows is waiting"))
        precondition(!SessionEnd.closed(nil).notice(for: .desktop).contains("Windows is waiting"))
        precondition(!SessionEnd.completed("many timings").notice(for: .trial).contains("many timings"))
        precondition(SessionEnd.failed("Network error", partial: "many timings").notice(for: .desktop) == "Network error")
        let canceled = state.ended(clean, now: now)!.token
        state.stop(reconnect: false) // Cancel during the delay.
        requestStop()
        let current = state.ended(clean, now: now)!.token
        precondition(state.confirmation(canceled, now: now + 1) == nil)
        precondition(state.confirmation(current, now: now + 0.999) == nil)
        func permissionsOff(_ request: SessionRequest) -> Bool {
            let flags = ["--clipboard", "--file-clipboard", "--image-clipboard", "--playback-audio"]
            let args = peer.arguments(for: request)
            return flags.allSatisfy { !args.contains($0) }
        }
        let fresh = state.confirmation(current, now: now + 1)!
        precondition(fresh.access == .control && permissionsOff(fresh))
        precondition(fresh.confirmation(for: build).contains("Plain text off"))
        precondition(state.confirmation(current, now: now + 1) == nil && state.ended(clean, now: now) == nil)
        state.admitted(.control, build: build)
        let retry = state.ended(interrupted, now: now)!
        precondition(retry.delay == 2 && state.confirmation(retry.token, now: now + 1) == nil)
        state.stop(reconnect: false)
        precondition(state.confirmation(retry.token, now: now + 2) == nil)
        state.admitted(.control, build: build)
        let afterLoss = state.ended(interrupted, now: now)!
        let afterLossRequest = state.confirmation(afterLoss.token, now: now + 2)!
        precondition(afterLossRequest.access == .control && permissionsOff(afterLossRequest) && !state.pending)

        // The launcher only presents a fresh confirmation, including after hours
        // of activity or idle time. A stale timer must never start another view.
        var retired = afterLoss.token
        for hour in 1...8 {
            let end = TimeInterval(hour * 3600)
            let dropped = hour.isMultiple(of: 3)
            state.admitted(.control, build: build)
            if !dropped { state.stop(reconnect: true) }
            guard let attempt = state.ended(dropped ? interrupted : clean, now: end) else {
                fatalError("hour \(hour): verified end did not offer fresh confirmation")
            }
            let deadline = end + (dropped ? 2 : 1)
            precondition(state.confirmation(attempt.token, now: deadline.nextDown) == nil,
                         "hour \(hour): early reconnect")
            precondition(state.confirmation(retired, now: deadline) == nil, "hour \(hour): stale token reused")
            if hour == 4 { state.stop(reconnect: false) }
            let request = state.confirmation(attempt.token, now: deadline)
            precondition(hour == 4 ? request == nil : request?.access == .control && request.map(permissionsOff) == true,
                         "hour \(hour): cancellation or fresh permission reset failed")
            precondition(state.confirmation(attempt.token, now: deadline) == nil && !state.pending,
                         "hour \(hour): token was not retired")
            retired = attempt.token
        }
    }

    static func checkPersistence(_ report: TrialResult, replacement: TrialResult) throws {
        let scratch = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: scratch) }
        let url = try report.save(in: scratch)
        let saved = try String(contentsOf: url, encoding: .utf8)
        precondition(saved == report.fileText)
        let updated = try replacement.save(in: scratch, previous: report)
        let latest = try String(contentsOf: url, encoding: .utf8)
        precondition(updated == url && latest == replacement.fileText)
        let prior = url.deletingLastPathComponent().appendingPathComponent("Previous Trial.txt")
        let previous = try String(contentsOf: prior, encoding: .utf8)
        precondition(previous == report.fileText)
        _ = try replacement.save(in: scratch, previous: replacement)
        let rotated = try String(contentsOf: prior, encoding: .utf8)
        precondition(rotated == replacement.fileText && !rotated.contains("Sharper Fit"))
    }

    @MainActor
    final class Lifecycle {
        private let launcher: Union
        private var viewer: Viewer?
        private var admitted = false

        init(_ peer: Peer) throws {
            launcher = Union.checkOfflineLauncher(peer)
            try start(peer, build: .trial, request: Checks.both)
            DispatchQueue.main.asyncAfter(deadline: .now() + 4) { fatalError("Child IPC timeout") }
        }

        private func start(_ peer: Peer, build: LauncherBuild, request: SessionRequest) throws {
            admitted = false
            viewer = try Viewer(executable: URL(fileURLWithPath: CommandLine.arguments[0]),
                                peer: peer, request: request, build: build) { [self] event in
                switch event {
                case .admitted:
                    precondition(!admitted)
                    admitted = true
                    launcher.checkOfflineAdmission(peer, request, quit: build == .desktop)
                    viewer?.stop() // A second stop must remain harmless.
                case .ended(let outcome):
                    guard case .disconnected(let summary) = outcome else { fatalError("Expected clean disconnect: \(outcome)") }
                    precondition(admitted && viewer?.stopping == true)
                    launcher.checkOfflineEnd(outcome)
                    if build == .trial {
                        precondition(summary?.contains(Checks.shared) == true && summary?.contains("1 enqueued") == true)
                        try! start(peer, build: .standard, request: SessionRequest(.control))
                        return
                    }
                    if build == .standard {
                        precondition(summary == nil)
                        try! start(peer, build: .desktop, request: SessionRequest(.control))
                        return
                    }
                    precondition(summary?.contains("1 enqueued") == true && summary?.contains("Viewer shutdown") == true)
                    print("Union offline launcher checks passed (offscreen AppKit and child IPC)")
                    exit(0)
                default: fatalError("Unexpected viewer lifecycle")
                }
            }
            launcher.checkOfflineConnecting(viewer!)
        }
    }
}
