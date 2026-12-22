import AppKit

@main
@MainActor
final class Union: NSObject, NSApplicationDelegate, NSWindowDelegate, NSTextFieldDelegate {
    static func main() {
        let app = NSApplication.shared
        let delegate = Union()
        app.delegate = delegate
        withExtendedLifetime(delegate) { app.run() }
    }

    private let window = NSWindow(contentRect: .zero, styleMask: [.titled, .closable, .miniaturizable],
                                  backing: .buffered, defer: false)
    private let host = NSTextField(string: "")
    private let port = NSTextField(string: "")
    private let local = NSTextField(string: "")
    private let pin = NSTextField(string: "")
    private let file = NSTextField(labelWithString: "No file selected")
    private var certificate = "" {
        didSet {
            file.stringValue = (certificate as NSString).lastPathComponent
            file.toolTip = certificate
        }
    }
    private let choose = NSButton(title: "Choose…", target: nil, action: #selector(chooseFile))
    private let access = NSSegmentedControl(labels: ["View only", "Interactive"], trackingMode: .selectOne,
                                            target: nil, action: #selector(changeAccess))
    private let placement = NSSegmentedControl(labels: ["Left half", "Right half"], trackingMode: .selectOne,
                                               target: nil, action: nil)
    private let explanation = NSTextField(labelWithString: "")
    private let toMac = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toMac.direction, target: nil, action: nil)
    private let toWindows = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toWindows.direction, target: nil, action: nil)
    private let remember = NSButton(checkboxWithTitle: "Remember this peer on this Mac", target: nil,
                                    action: #selector(changeRemember))
    private let action = NSButton(title: "Connect…", target: nil, action: #selector(sessionAction))
    private let menuAction = NSMenuItem(title: "Connect…", action: #selector(sessionAction), keyEquivalent: "")
    private let reconnectButton = NSButton(title: "Reconnect…", target: nil, action: #selector(reconnectSession))
    private let menuReconnect = NSMenuItem(title: "Reconnect…", action: #selector(reconnectSession), keyEquivalent: "")
    private let symbol = NSImageView()
    private let headline = NSTextField(labelWithString: "")
    private let details = NSTextView.scrollableTextView()
    private var detail: NSTextView { details.documentView as! NSTextView }
    private lazy var trialLocation = NSTextField(labelWithString: "")
    private lazy var revealTrial = NSButton(title: "Show in Finder", target: self, action: #selector(showTrialFile))
    private var trialURL: URL?
    private var lastTrial: TrialResult?
    private let preset = LauncherPreset(info: Bundle.main.infoDictionary ?? [:])
    private var build: LauncherBuild { preset.build }
    private var reconnect = Reconnect.idle
    private var lastPeer: Peer?
    private var viewer: Viewer?
    private var quitting = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        installMenu()
        layoutWindow()
        let saved = preset.preferenceKey.flatMap { key in
            Bundle.main.bundleIdentifier.flatMap { UserDefaults.standard.persistentDomain(forName: $0)?[key] }
        }
        if let peer = preset.restore(saved) {
            host.stringValue = peer.host
            port.stringValue = peer.port
            local.stringValue = peer.local
            certificate = peer.certificate
            pin.stringValue = peer.pin
            placement.selectedSegment = peer.placement == .left ? 0 : 1
            access.selectedSegment = preset.access(for: peer) == .control ? 1 : 0
            changeAccess()
            if build == .standard {
                lastPeer = peer
                remember.state = .on
            }
        } else if build.recordsResults || saved != nil {
            if build == .standard { changeRemember() }
            status("Pairing details not restored", "The settings were invalid. Enter the peer details again.", error: true)
        }
        updateAction()
        window.center()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()
    }

    private func installMenu() {
        let bar = NSMenu()
        func menu(_ title: String) -> NSMenu {
            let menu = NSMenu(title: title)
            bar.addItem(withTitle: title, action: nil, keyEquivalent: "").submenu = menu
            return menu
        }
        let app = menu("Union")
        app.addItem(withTitle: "Hide Union", action: #selector(NSApplication.hide(_:)), keyEquivalent: "h")
        app.addItem(.separator())
        app.addItem(withTitle: "Quit Union", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        let session = menu("Session")
        session.autoenablesItems = false
        menuAction.target = self
        session.addItem(menuAction)
        if build == .desktop {
            menuReconnect.target = self
            session.addItem(menuReconnect)
        }
        let edit = menu("Edit")
        edit.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
        edit.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z")
        edit.addItem(.separator())
        edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        let windows = menu("Window")
        windows.addItem(withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m")
        windows.addItem(withTitle: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        NSApp.mainMenu = bar
    }

    private func layoutWindow() {
        window.title = "Union"
        window.isReleasedWhenClosed = false
        window.isRestorable = false
        window.delegate = self
        let width: CGFloat = 568
        func stack(_ views: [NSView], vertical: Bool = false, gap: CGFloat = 8) -> NSStackView {
            let group = NSStackView(views: views)
            group.orientation = vertical ? .vertical : .horizontal
            group.alignment = vertical ? .leading : .centerY
            group.spacing = gap
            group.distribution = .fill
            return group
        }
        func label(_ title: String) -> NSTextField {
            let label = NSTextField(labelWithString: title)
            label.font = .systemFont(ofSize: 12, weight: .medium)
            return label
        }
        func field(_ title: String, _ control: NSControl, _ size: CGFloat) -> NSStackView {
            control.setAccessibilityLabel(title)
            control.widthAnchor.constraint(equalToConstant: size).isActive = true
            return stack([label(title), control], vertical: true, gap: 5)
        }
        func rule() -> NSBox {
            let line = NSBox()
            line.boxType = .separator
            return line
        }
        for button in [choose, remember, action, reconnectButton] { button.target = self }
        access.target = self
        access.selectedSegment = 0
        placement.selectedSegment = 1
        changeAccess()
        remember.toolTip = "Save addresses, port, certificate path, fingerprint and placement after admission. Uncheck to forget immediately."
        headline.font = .systemFont(ofSize: 20, weight: .semibold)
        // Keep long trial and recovery reports accessible without pushing Connect off screen.
        detail.isRichText = false
        detail.isEditable = false
        detail.isSelectable = build.recordsResults
        detail.drawsBackground = false
        detail.font = .systemFont(ofSize: build.recordsResults ? 12 : 13)
        detail.textColor = .secondaryLabelColor
        details.borderType = .noBorder
        details.drawsBackground = false
        details.hasVerticalScroller = true
        details.autohidesScrollers = true
        details.widthAnchor.constraint(equalToConstant: width - 60).isActive = true
        details.heightAnchor.constraint(equalToConstant: build.recordsResults ? 210 : 56).isActive = true
        symbol.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 32, weight: .regular)
        symbol.widthAnchor.constraint(equalToConstant: 48).isActive = true
        status("Not connected", build == .desktop
               ? "Start the paired desktop host on Windows, then choose Connect. Each session needs your approval. Clipboard sharing starts off."
               : "Start the matching Union host on Windows, then connect with your existing pairing.")
        let header = stack([symbol, stack([headline, details], vertical: true, gap: 3)], gap: 12)
        for input in [host, port, local, pin] {
            input.usesSingleLineMode = true
            input.font = .monospacedSystemFont(ofSize: 13, weight: .regular)
            input.delegate = self
        }
        host.placeholderString = "192.168.1.10"
        local.placeholderString = "192.168.1.20"
        port.placeholderString = "1–65535"
        pin.placeholderString = "64 hexadecimal digits"
        let addresses = stack([field("Windows IPv4", host, 218), field("Port", port, 100),
                               field("This Mac’s IPv4", local, 218)], gap: 16)
        file.lineBreakMode = .byTruncatingMiddle
        file.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        file.setContentHuggingPriority(.defaultLow, for: .horizontal)
        let certificate = stack([label("Windows public certificate"), file, choose], gap: 12)
        let digest = field("Expected SHA-256 fingerprint · Verify independently on Windows", pin, width)
        let options = stack([field("Access", access, 276), field("Viewer position", placement, 276)], gap: 16)
        explanation.font = .systemFont(ofSize: 12)
        toMac.setAccessibilityLabel("Share plain text from Windows to this Mac for this session")
        toWindows.setAccessibilityLabel("Share plain text from this Mac to Windows for this session")
        let sharing = stack([label("Clipboard · plain text this session"), toWindows, toMac, NSView()], gap: 16)
        let storage: NSView = switch build {
        case .standard: remember
        case .trial: label("Test build · Edits last until you quit")
        case .desktop: label("Saves viewer settings, not access")
        }
        reconnectButton.isHidden = true
        reconnectButton.controlSize = .large
        reconnectButton.toolTip = "Disconnect, then confirm a new interactive session with clipboard off."
        let footer = stack([storage, NSView(), reconnectButton, action])
        action.controlSize = .large
        action.widthAnchor.constraint(greaterThanOrEqualToConstant: 136).isActive = true
        var rows: [NSView] = [header]
        if build.recordsResults {
            trialLocation.font = .systemFont(ofSize: 12)
            trialLocation.isSelectable = true
            let url = try? TrialResult.location()
            setTrialFile(url.flatMap { FileManager.default.fileExists(atPath: $0.path) ? $0 : nil })
            rows.append(stack([trialLocation, NSView(), revealTrial]))
        }
        rows += [rule(), addresses, certificate, digest, rule(), options, explanation, sharing, rule(), footer]
        let body = stack(rows, vertical: true, gap: build.recordsResults ? 9 : 15)
        body.setCustomSpacing(6, after: options)
        for row in body.arrangedSubviews { row.widthAnchor.constraint(equalToConstant: width).isActive = true }
        let size = body.fittingSize
        window.setContentSize(NSSize(width: width + 48, height: size.height + 40))
        let content = window.contentView!
        content.addSubview(body)
        NSLayoutConstraint.activate([
            body.topAnchor.constraint(equalTo: content.topAnchor, constant: 20),
            body.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 24),
            body.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -24),
            body.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -20),
        ])
    }

    private func status(_ title: String, _ text: String, error: Bool = false, active: Bool = false) {
        headline.stringValue = title
        detail.string = text
        detail.scrollRangeToVisible(NSRange(location: 0, length: 0))
        symbol.image = NSImage(systemSymbolName: error ? "exclamationmark.triangle" : "desktopcomputer",
                               accessibilityDescription: nil)
        symbol.contentTintColor = error ? .systemOrange : (active ? .systemBlue : .secondaryLabelColor)
    }

    private func setTrialFile(_ url: URL?, saveFailed: Bool = false) {
        trialURL = url
        revealTrial.isEnabled = url != nil
        trialLocation.stringValue = saveFailed ? "Could not save this result. Copy the report above."
                                               : "Latest result: ~/Library/Application Support/Union/Last Trial.txt"
    }

    @objc private func showTrialFile() {
        if let trialURL { NSWorkspace.shared.activateFileViewerSelecting([trialURL]) }
    }

    private func showResult(_ outcome: SessionEnd, failureTitle: String = "Session failed") {
        resetSharing()
        if let result = TrialResult(outcome, build: build) {
            let failed: Bool
            if case .failed = outcome { failed = true } else { failed = false }
            let title = build == .desktop ? (failed ? failureTitle : "Disconnected") : "Last trial"
            status(title, result.text, error: failed)
            do {
                setTrialFile(try result.save(previous: lastTrial))
            } catch {
                setTrialFile(nil, saveFailed: true)
            }
            lastTrial = result
            // Save even when Quit requested the disconnect, but don't reopen the window.
            if !quitting {
                if NSApp.isHidden { NSApp.unhide(nil) }
                if window.isMiniaturized { window.deminiaturize(nil) }
                window.makeKeyAndOrderFront(nil)
                NSApp.activate()
            }
        } else {
            func message(_ text: String, _ summary: String?) -> String {
                guard let summary else { return text }
                return text + "\n" + summary
            }
            switch outcome {
            case .completed(let summary):
                status("Session finished", message("Start the Windows host again before reconnecting.", summary))
            case .disconnected(let summary), .closed(let summary):
                status("Disconnected", message("The viewer closed before the session finished.", summary))
            case .failed(let reason, let summary):
                status(failureTitle, message(reason, summary), error: true)
            }
        }
    }

    @objc private func chooseFile() {
        let panel = NSOpenPanel()
        panel.title = "Choose Windows public certificate"
        panel.message = "Select the .union-peer file exported on Windows. Never select a private key."
        panel.resolvesAliases = false
        panel.beginSheetModal(for: window) { [weak self] result in
            guard result == .OK, let url = panel.url, url.isFileURL else { return }
            self?.certificate = url.path
        }
    }

    private func resetSharing() {
        toMac.state = .off
        toWindows.state = .off
    }

    @objc private func changeAccess() {
        resetSharing()
        let control = access.selectedSegment == 1
        explanation.stringValue = control
            ? "Keyboard and mouse control Windows. Leaving the picture releases input, not sharing."
            : "See the Windows display without sending keyboard or mouse input."
        explanation.textColor = control ? .labelColor : .secondaryLabelColor
        updateAction()
    }

    @objc private func changeRemember() {
        if remember.state == .off, build == .standard, let key = preset.preferenceKey {
            UserDefaults.standard.removeObject(forKey: key)
        }
    }

    func controlTextDidChange(_ notification: Notification) { updateAction() }

    private func updateAction() {
        let known = lastPeer?.host == host.stringValue && lastPeer?.port == port.stringValue
        let stopping = viewer?.stopping == true
        if reconnect.pending { action.title = "Cancel Reconnect" }
        else if stopping { action.title = "Disconnecting…" }
        else if viewer != nil { action.title = "Disconnect" }
        else { action.title = known ? "Reconnect…" : "Connect…" }
        action.isEnabled = !stopping || reconnect.pending
        action.hasDestructiveAction = viewer != nil && !stopping
        reconnectButton.isHidden = reconnect != .available
        menuReconnect.isHidden = reconnectButton.isHidden
        menuAction.title = action.title
        menuAction.isEnabled = action.isEnabled
        let controls: [NSControl] = [host, port, local, pin, choose, placement, access, remember]
        let editing = viewer == nil && !reconnect.pending
        for control in controls where control.isEnabled != editing { control.isEnabled = editing }
        let canShare = editing && access.selectedSegment == 1
        toMac.isEnabled = canShare
        toWindows.isEnabled = canShare
    }

    @objc private func sessionAction() {
        guard window.attachedSheet == nil, !quitting else { return }
        if viewer != nil || reconnect.pending { disconnect(); return }
        window.makeFirstResponder(nil)
        do {
            let peer = try Peer(host: host.stringValue, port: port.stringValue, local: local.stringValue,
                                certificate: certificate, pin: pin.stringValue,
                                placement: placement.selectedSegment == 0 ? .left : .right)
            let mode: Access = access.selectedSegment == 1 ? .control : .view
            let request = SessionRequest(mode, toMac: toMac.state == .on, toWindows: toWindows.state == .on)
            confirm(peer, request)
        } catch {
            resetSharing()
            status("Check pairing details", error.message, error: true)
        }
    }

    private func confirm(_ peer: Peer, _ request: SessionRequest) {
        let alert = NSAlert()
        alert.messageText = "\(request.access == .control ? "Control" : "View") \(peer.host):\(peer.port)?"
        alert.informativeText = request.confirmation(for: build)
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: request.access == .control ? "Start Interactive Session" : "Start View Only")
        alert.beginSheetModal(for: window) { [weak self] answer in
            if answer == .alertSecondButtonReturn { self?.connect(peer, request) }
            else { self?.resetSharing() }
        }
    }

    private func connect(_ peer: Peer, _ request: SessionRequest) {
        guard viewer == nil, !quitting else { return }
        do {
            viewer = try Viewer(executable: bundledViewer(), peer: peer, request: request,
                                build: build) { [weak self] event in
                guard let self else { return }
                switch event {
                case .admitted:
                    lastPeer = peer
                    if let key = preset.preferenceKey,
                       let value = preset.preference(afterAdmission: peer, remember: remember.state == .on) {
                        UserDefaults.standard.set(value, forKey: key)
                    }
                    reconnect.admitted(request.access, build: build)
                    status(request.access == .control ? "Connected · Interactive" : "Connected · View only",
                           request.admitted(for: build), active: true)
                    updateAction()
                case .reportError:
                    reconnect = .idle
                    status("Disconnecting", "The viewer returned an unreadable report.", error: true)
                    updateAction()
                case .ended(let outcome):
                    viewer = nil
                    let next = reconnect.ended(outcome)
                    if preset.access(for: peer) != .control {
                        access.selectedSegment = 0
                        changeAccess()
                    }
                    showResult(outcome)
                    if case .failed = outcome, !quitting, !NSApp.isActive {
                        NSApp.requestUserAttention(.informationalRequest)
                    }
                    updateAction()
                    if quitting { NSApp.reply(toApplicationShouldTerminate: true) }
                    else if let next { offerReconnect(peer, token: next) }
                }
            }
            host.stringValue = peer.host
            local.stringValue = peer.local
            port.stringValue = peer.port
            pin.stringValue = peer.pin
            status("Connecting…", "Waiting for Windows to authenticate and admit this session.")
            updateAction()
        } catch let error as ValidationError {
            showResult(.failed(error.message), failureTitle: "Viewer unavailable")
        } catch {
            showResult(.failed("macOS could not start the bundled Union viewer. Check the app signature and permissions."),
                       failureTitle: "Viewer unavailable")
        }
    }

    @objc private func reconnectSession() {
        guard !quitting, window.attachedSheet == nil, reconnect == .available else { return }
        disconnect(reconnecting: true)
    }

    private func disconnect(reconnecting: Bool = false) {
        reconnect.stop(reconnect: reconnecting)
        if let viewer {
            viewer.stop()
            status("Disconnecting…", reconnect.pending
                   ? "Closing the viewer before asking for fresh approval. Clipboard will be off."
                   : "Waiting for the viewer to close.")
        }
        updateAction()
    }

    private func offerReconnect(_ peer: Peer, token: UUID) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in
            guard let self, !self.quitting, self.viewer == nil,
                  let request = self.reconnect.confirmation(token) else { return }
            access.selectedSegment = 1
            changeAccess()
            confirm(peer, request)
        }
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        NSApp.terminate(nil)
        return false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        quitting = true
        guard viewer != nil else {
            reconnect = .idle
            return .terminateNow
        }
        disconnect()
        return .terminateLater
    }
}
