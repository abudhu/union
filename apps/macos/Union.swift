import AppKit

@MainActor
private func row(_ views: [NSView], gap: CGFloat = 10) -> NSStackView {
    let stack = NSStackView(views: views)
    stack.orientation = .horizontal
    stack.alignment = .centerY
    stack.distribution = .fill
    stack.spacing = gap
    return stack
}

@MainActor
private func column(_ views: [NSView], gap: CGFloat = 8) -> NSStackView {
    let stack = NSStackView(views: views)
    stack.orientation = .vertical
    stack.alignment = .leading
    stack.distribution = .fill
    stack.spacing = gap
    for view in views { view.widthAnchor.constraint(equalTo: stack.widthAnchor).isActive = true }
    return stack
}

@MainActor
private func inset(_ view: NSView, in parent: NSView, x: CGFloat, y: CGFloat) {
    view.translatesAutoresizingMaskIntoConstraints = false
    NSLayoutConstraint.activate([
        view.leadingAnchor.constraint(equalTo: parent.leadingAnchor, constant: x),
        view.trailingAnchor.constraint(equalTo: parent.trailingAnchor, constant: -x),
        view.topAnchor.constraint(equalTo: parent.topAnchor, constant: y),
        view.bottomAnchor.constraint(equalTo: parent.bottomAnchor, constant: -y),
    ])
}

@MainActor
private func label(_ text: String, _ style: NSFont.TextStyle = .body, secondary: Bool = false) -> NSTextField {
    let field = NSTextField(wrappingLabelWithString: text)
    field.font = .preferredFont(forTextStyle: style)
    field.textColor = secondary ? .secondaryLabelColor : .labelColor
    field.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
    field.setContentCompressionResistancePriority(.required, for: .vertical)
    return field
}

@MainActor
private func symbol(_ name: String, size: CGFloat = 16) -> NSImageView {
    let view = NSImageView()
    view.image = NSImage(systemSymbolName: name, accessibilityDescription: nil)
    view.symbolConfiguration = .init(pointSize: size, weight: .medium)
    view.contentTintColor = .secondaryLabelColor
    view.setAccessibilityElement(false) // Adjacent text names the control or state.
    view.widthAnchor.constraint(equalToConstant: size * 1.4).isActive = true
    return view
}

@MainActor
private func announce(_ text: String) {
    NSAccessibility.post(element: NSApplication.shared, notification: .announcementRequested,
                         userInfo: [.announcement: text, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
}

// Keep the confirmation path separate from editing. Cancel discards the entire
// draft (including the file URL), and Apply doesn't write an unadmitted peer.
@MainActor
private final class PairingEditor: NSObject {
    private let sheet = NSPanel(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
    private let host = NSTextField(string: "")
    private let port = NSTextField(string: "")
    private let local = NSTextField(string: "")
    private let pin = NSTextField(string: "")
    private let file = NSTextField(labelWithString: "No file selected")
    private let remember = NSButton(checkboxWithTitle: "Remember this pairing after connecting", target: nil, action: nil)
    private let hint = label("", .callout, secondary: true)
    private var certificate = ""

    private func selectCertificate(_ path: String) {
        certificate = path
        file.stringValue = (path as NSString).lastPathComponent
        file.toolTip = path
        file.setAccessibilityLabel(path)
    }
    private let build: LauncherBuild
    private let placement: Placement
    private(set) var selection: PairingSelection
    private(set) var reset = false

    init(_ selection: PairingSelection, build: LauncherBuild, placement: Placement) {
        self.selection = selection
        self.build = build
        self.placement = placement
        super.init()
        sheet.title = "Windows Pairing"
        sheet.isReleasedWhenClosed = false
        sheet.isRestorable = false
        if let peer = selection.peer {
            host.stringValue = peer.host
            local.stringValue = peer.local
            port.stringValue = peer.port
            pin.stringValue = peer.pin
            selectCertificate(peer.certificate)
        }
        remember.state = selection.remember ? .on : .off
        remember.toolTip = "Save addresses, port, certificate path, fingerprint and viewer position. Uncheck and apply to remove saved pairing details."
        pin.isEditable = build != .desktop
        pin.isSelectable = true
        func field(_ title: String, _ input: NSTextField, _ placeholder: String) -> NSStackView {
            input.usesSingleLineMode = true
            input.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
            input.setAccessibilityLabel(title)
            input.placeholderString = placeholder
            input.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            return column([label(title, .headline), input], gap: 5)
        }
        let windows = field("Windows IPv4", host, "192.168.1.10")
        let service = field("Port", port, "1–65535")
        let mac = field("This Mac’s IPv4", local, "192.168.1.20")
        let addresses = row([windows, service, mac], gap: 16)
        windows.widthAnchor.constraint(equalTo: mac.widthAnchor).isActive = true
        service.widthAnchor.constraint(equalToConstant: 94).isActive = true
        let choose = NSButton(title: "Choose…", target: self, action: #selector(chooseFile))
        choose.setAccessibilityLabel("Choose Windows public certificate")
        file.lineBreakMode = .byTruncatingMiddle
        file.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        file.setContentHuggingPriority(.defaultLow, for: .horizontal)
        let identity = column([label("Windows public certificate", .headline),
                               row([symbol("doc.badge.gearshape"), file, choose])], gap: 5)
        let digest = field("SHA-256 fingerprint", pin, "64 hexadecimal digits")
        hint.stringValue = build == .desktop
            ? "This app is pinned to the Windows fingerprint above. Verify it on Windows."
            : "Verify the fingerprint independently on Windows. Never enter a private key."
        let storage: NSView = build == .trial ? label("Changes last until you quit this trial.", .callout, secondary: true) : remember
        let forget = NSButton(title: build == .standard ? "Forget Pairing…" : "Reset to Preset…",
                              target: self, action: #selector(forgetPairing))
        forget.hasDestructiveAction = true
        forget.isHidden = selection.peer == nil
        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancelEdit))
        cancel.keyEquivalent = "\u{1b}"
        let apply = NSButton(title: "Use Pairing", target: self, action: #selector(applyEdit))
        apply.keyEquivalent = "\r"
        let body = column([label("Windows pairing", .title2), addresses, identity,
                           column([digest, hint], gap: 6), storage, row([forget, NSView(), cancel, apply])], gap: 18)
        body.widthAnchor.constraint(equalToConstant: 520).isActive = true
        sheet.contentView!.addSubview(body)
        inset(body, in: sheet.contentView!, x: 24, y: 24)
        sheet.setContentSize(sheet.contentView!.fittingSize)
        sheet.initialFirstResponder = host
    }

    func present(on window: NSWindow, apply: @escaping @MainActor (PairingEditor) -> Void) {
        window.beginSheet(sheet) { [self] response in
            if response == .OK { apply(self) }
        }
    }

    @objc private func chooseFile() {
        let panel = NSOpenPanel()
        panel.title = "Choose Windows public certificate"
        panel.message = "Select the .union-peer file exported on Windows. Never select a private key."
        panel.resolvesAliases = false
        panel.beginSheetModal(for: sheet) { [weak self] result in
            guard result == .OK, let url = panel.url, url.isFileURL else { return }
            self?.selectCertificate(url.path)
        }
    }

    @objc private func cancelEdit() { sheet.sheetParent?.endSheet(sheet, returnCode: .cancel) }

    @objc private func applyEdit() {
        sheet.makeFirstResponder(nil)
        do throws(ValidationError) {
            let peer = try Peer(host: host.stringValue, port: port.stringValue, local: local.stringValue,
                                certificate: certificate, pin: pin.stringValue, placement: placement)
            guard selection.change(to: peer, remember: remember.state == .on) else {
                throw ValidationError("Use the Windows fingerprint pinned in this app.")
            }
            sheet.sheetParent?.endSheet(sheet, returnCode: .OK)
        } catch {
            hint.textColor = .systemRed
            hint.stringValue = error.message
            announce(error.message)
        }
    }

    @objc private func forgetPairing() {
        let alert = NSAlert()
        alert.messageText = build == .standard ? "Forget this pairing?" : "Restore the packaged pairing?"
        alert.informativeText = build == .standard
            ? "This removes the saved connection from Union, not your certificate or Keychain identity."
            : "This clears your edits and restores the addresses, certificate and viewer position supplied with this app."
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: build == .standard ? "Forget" : "Reset").hasDestructiveAction = true
        alert.beginSheetModal(for: sheet) { [weak self] result in
            guard let self, result == .alertSecondButtonReturn else { return }
            selection.forget()
            reset = true
            sheet.sheetParent?.endSheet(sheet, returnCode: .OK)
        }
    }
}

private final class LauncherDocument: NSView {
    override var isFlipped: Bool { true }
}

#if !LAUNCHER_CHECKS
@main
#endif
@MainActor
final class Union: NSObject, NSApplicationDelegate, NSWindowDelegate, NSToolbarDelegate, NSMenuDelegate {
    static func main() {
        let app = NSApplication.shared
        let delegate = Union()
        app.delegate = delegate
        withExtendedLifetime(delegate) { app.run() }
    }

    private let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 570, height: 560),
                                  styleMask: [.titled, .closable, .miniaturizable, .resizable],
                                  backing: .buffered, defer: false)
    private let destination = label("", .title1)
    private let route = label("", .body, secondary: true)
    private let change = NSButton(title: "Change…", target: nil, action: #selector(editPairing))
    private let access = NSSegmentedControl(labels: ["View only", "Interactive"], trackingMode: .selectOne,
                                            target: nil, action: #selector(changeAccess))
    private let placement = NSSegmentedControl(labels: ["Left half", "Right half"], trackingMode: .selectOne,
                                               target: nil, action: nil)
    private let explanation = label("", .callout, secondary: true)
    private let toMac = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toMac.direction, target: nil, action: nil)
    private let toWindows = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toWindows.direction, target: nil, action: nil)
    private let filesToMac = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toMac.direction, target: nil, action: nil)
    private let filesToWindows = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toWindows.direction, target: nil, action: nil)
    private let imagesToMac = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toMac.direction, target: nil, action: nil)
    private let imagesToWindows = NSButton(checkboxWithTitle: SessionRequest.Clipboard.toWindows.direction, target: nil, action: nil)
    private let playbackAudio = NSButton(checkboxWithTitle: "Play Windows audio on this Mac", target: nil, action: nil)
    private let muteAudio = NSButton(checkboxWithTitle: "Mute Windows audio", target: nil, action: #selector(changePlaybackMute))
    private let playbackVolume = NSSlider(value: 100, minValue: 0, maxValue: 100, target: nil, action: #selector(changePlaybackVolume))
    private let action = NSButton(title: "Connect…", target: nil, action: #selector(sessionAction))
    private let reconnectButton = NSButton(title: "Reconnect…", target: nil, action: #selector(reconnectSession))
    private let menuAction = NSMenuItem(title: "Connect…", action: #selector(sessionAction), keyEquivalent: "")
    private let menuReconnect = NSMenuItem(title: "Reconnect…", action: #selector(reconnectSession), keyEquivalent: "r")
    private let menuPairing = NSMenuItem(title: "Windows Pairing…", action: #selector(editPairing), keyEquivalent: ",")
    private let menuReport = NSMenuItem(title: "Session Details…", action: #selector(showReport), keyEquivalent: "d")
    private let menuFinder = NSMenuItem(title: "Show in Finder", action: #selector(showTrialFile), keyEquivalent: "")
    private let menuStatus = NSMenuItem(title: "Not connected", action: nil, keyEquivalent: "")
    private let menuDestination = NSMenuItem(title: "", action: nil, keyEquivalent: "")
    private let quickAction = NSMenuItem(title: "Connect…", action: #selector(sessionAction), keyEquivalent: "")
    private let quickQuit = NSMenuItem(title: "Quit Union", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "")
    private lazy var statusMenu = makeStatusMenu()
    private var statusItem: NSStatusItem?
    private let stateIcon = symbol("circle")
    private let headline = label("", .headline)
    private let notice = label("", .body, secondary: true)
    private let reportButton = NSButton(title: "Details…", target: nil, action: #selector(showReport))
    private var report: String?
    private var trialURL: URL?
    private var lastTrial: TrialResult?
    private let preset = LauncherPreset(info: Bundle.main.infoDictionary ?? [:])
    private var build: LauncherBuild { preset.build }
    private lazy var selection = PairingSelection(preset, saved: nil)
    private var reconnect = Reconnect.idle
    private var viewer: Viewer?
    private var quitting = false
    private var sleeping = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        let workspace = NSWorkspace.shared.notificationCenter
        workspace.addObserver(self, selector: #selector(willSleep(_:)), name: NSWorkspace.willSleepNotification, object: nil)
        workspace.addObserver(self, selector: #selector(didWake(_:)), name: NSWorkspace.didWakeNotification, object: nil)
        let saved = preset.preferenceKey.flatMap { key in
            Bundle.main.bundleIdentifier.flatMap { UserDefaults.standard.persistentDomain(forName: $0)?[key] }
        }
        selection = PairingSelection(preset, saved: saved)
        if build.recordsResults, let url = try? TrialResult.location(), FileManager.default.fileExists(atPath: url.path) {
            trialURL = url
        }
        installMenu()
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        statusItem?.menu = statusMenu
        layoutWindow()
        displaySelection()
        if selection.peer == nil, saved != nil || build.recordsResults {
            if build == .standard { removePreference() }
            status("Invalid pairing", build == .desktop ? "Rebuild this app with a valid Windows pairing."
                                                       : "Enter the Windows pairing details again.", error: true)
        }
        window.center()
        showLauncher()
    }

    @objc private func showLauncher() {
        guard !quitting else { return }
        if NSApp.isHidden { NSApp.unhide(nil) }
        if window.isMiniaturized { window.deminiaturize(nil) }
        window.makeKeyAndOrderFront(nil)
        if NSApp.activationPolicy() == .regular { NSApp.activate() }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        showLauncher()
        return false
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    private func makeStatusMenu() -> NSMenu {
        let menu = NSMenu(title: "Union")
        menu.autoenablesItems = false
        menu.delegate = self
        for item in [menuStatus, menuDestination] {
            item.isEnabled = false
            menu.addItem(item)
        }
        menu.addItem(.separator())
        menu.addItem(quickAction)
        quickAction.target = self
        menu.addItem(withTitle: "Open Launcher", action: #selector(showLauncher), keyEquivalent: "").target = self
        menu.addItem(.separator())
        menu.addItem(quickQuit)
        quickQuit.target = NSApp
        return menu
    }

    func menuNeedsUpdate(_ menu: NSMenu) { updateStatusActions() }

    private func updateStatusActions() {
        quickAction.isEnabled = action.isEnabled && window.attachedSheet == nil
        quickQuit.isEnabled = !quitting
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
        for item in [menuAction, menuReconnect, menuPairing, menuReport, menuFinder] { item.target = self }
        session.addItem(menuAction)
        if build.supportsReconnect { session.addItem(menuReconnect) }
        session.addItem(.separator())
        session.addItem(menuPairing)
        session.addItem(menuReport)
        if build.recordsResults { session.addItem(menuFinder) }
        let edit = menu("Edit")
        edit.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
        edit.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z")
        edit.addItem(.separator())
        edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        let windows = menu("Window")
        let launcher = windows.addItem(withTitle: "Open Launcher", action: #selector(showLauncher), keyEquivalent: "l")
        launcher.keyEquivalentModifierMask = [.command, .shift]
        launcher.target = self
        windows.addItem(withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m")
        windows.addItem(withTitle: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        NSApp.mainMenu = bar
    }

    private static let diagnostics = NSToolbarItem.Identifier("SessionDetails")
    private static let finder = NSToolbarItem.Identifier("ShowReportInFinder")

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        build.recordsResults ? [.flexibleSpace, Self.diagnostics, Self.finder] : [.flexibleSpace, Self.diagnostics]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(_ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier,
                 willBeInsertedIntoToolbar flag: Bool) -> NSToolbarItem? {
        let command = id == Self.finder ? menuFinder : menuReport
        let item = NSToolbarItem(itemIdentifier: id)
        item.label = command.title
        item.toolTip = command.title
        item.image = NSImage(systemSymbolName: id == Self.finder ? "folder" : "waveform.path.ecg",
                             accessibilityDescription: command.title)
        item.target = self
        item.action = command.action
        item.autovalidates = false
        item.isEnabled = command.isEnabled
        return item
    }

    private func group(_ views: [NSView]) -> NSBox {
        let box = NSBox()
        box.boxType = .custom
        box.titlePosition = .noTitle
        box.cornerRadius = 15
        box.borderWidth = 0
        box.fillColor = .quaternarySystemFill
        box.contentViewMargins = .zero
        let stack = column(views, gap: 12)
        box.contentView!.addSubview(stack)
        inset(stack, in: box, x: 16, y: 14)
        return box
    }

    private func sessionOptions() -> NSView {
        func option(_ title: String, _ name: String, _ control: NSSegmentedControl) -> NSStackView {
            control.controlSize = .large
            control.segmentDistribution = .fillEqually
            control.setAccessibilityLabel(title)
            return row([symbol(name), label(title, .headline), NSView(), control])
        }
        let line = NSBox()
        line.boxType = .separator
        access.target = self
        access.widthAnchor.constraint(greaterThanOrEqualToConstant: 224).isActive = true
        let accessRow = option("Access", "cursorarrow", access)
        let positionRow = option("Viewer position", "rectangle.split.2x1", placement)
        let settings = group([column([accessRow, explanation], gap: 6), line, positionRow])
        placement.widthAnchor.constraint(equalTo: access.widthAnchor).isActive = true
        toMac.setAccessibilityLabel("Share plain text from Windows to this Mac for this session")
        toWindows.setAccessibilityLabel("Share plain text from this Mac to Windows for this session")
        filesToMac.setAccessibilityLabel("Allow file clipboard from Windows to this Mac for this session")
        filesToWindows.setAccessibilityLabel("Allow file clipboard from this Mac to Windows for this session")
        imagesToMac.setAccessibilityLabel("Share images from Windows to this Mac for this session")
        imagesToWindows.setAccessibilityLabel("Share images from this Mac to Windows for this session")
        let clipboard = group([
            row([symbol("doc.on.clipboard"), label("Plain text", .headline), NSView(), toWindows, toMac], gap: 12),
            row([symbol("photo"), label("Images", .headline), NSView(), imagesToWindows, imagesToMac], gap: 12),
            row([symbol("folder"), label("File clipboard", .headline), NSView(), filesToWindows, filesToMac], gap: 12)
        ])
        muteAudio.target = self
        playbackVolume.target = self
        playbackVolume.isContinuous = false
        playbackVolume.setAccessibilityLabel("Windows playback volume in Union")
        playbackVolume.widthAnchor.constraint(greaterThanOrEqualToConstant: 100).isActive = true
        let audio = group([row([symbol("speaker.wave.2"), playbackAudio, NSView()]),
                           row([muteAudio, NSView(), label("Volume", .callout), playbackVolume])])
        return column([settings, column([clipboard, label("File copies need approval in the File Clipboard panel.", .callout,
                                                         secondary: true)], gap: 7), audio], gap: 16)
    }

    private func sessionBar() -> NSView {
        action.controlSize = .large
        action.widthAnchor.constraint(greaterThanOrEqualToConstant: 132).isActive = true
        reconnectButton.controlSize = .large
        reconnectButton.toolTip = "Disconnect, then confirm a new interactive session with clipboard and audio off."
        let controls = row([stateIcon, headline, NSView(), reconnectButton, action], gap: 8)
        controls.edgeInsets = NSEdgeInsets(top: 0, left: 16, bottom: 0, right: 12)
        let bar: NSView
        // The session commands are the only custom glass layer. The document
        // uses ordinary system fills, and AppKit owns the unified toolbar.
        if #available(macOS 26.0, *) {
            let glass = NSGlassEffectView()
            glass.style = .regular
            glass.cornerRadius = 28
            glass.contentView = controls
            bar = glass
        } else {
            bar = NSView()
            bar.addSubview(controls)
        }
        bar.heightAnchor.constraint(greaterThanOrEqualToConstant: 54).isActive = true
        inset(controls, in: bar, x: 0, y: 8)
        return bar
    }

    private func layoutWindow() {
        window.title = build == .trial ? "Desktop Trial" : "Remote Desktop"
        window.isReleasedWhenClosed = false
        window.isRestorable = false
        window.delegate = self
        window.autorecalculatesKeyViewLoop = true
        let toolbar = NSToolbar(identifier: "RemoteDesktop")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbarStyle = .unified
        window.toolbar = toolbar
        for button in [action, change, reconnectButton, reportButton] { button.target = self }
        change.setAccessibilityLabel("Change Windows pairing")
        change.toolTip = "Edit connection details or forget this pairing"
        let display = symbol("desktopcomputer", size: 38)
        display.contentTintColor = .controlAccentColor
        destination.font = .systemFont(ofSize: NSFont.preferredFont(forTextStyle: .title1).pointSize, weight: .semibold)
        change.setContentHuggingPriority(.required, for: .horizontal)
        let header = row([display, column([destination, route], gap: 4), change], gap: 14)
        reportButton.title = build == .trial ? "Last trial…" : "Details…"
        let body = column([header, sessionOptions(), row([notice, reportButton])], gap: 20)
        let scroll = NSScrollView()
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        let document = LauncherDocument()
        document.translatesAutoresizingMaskIntoConstraints = false
        document.addSubview(body)
        body.translatesAutoresizingMaskIntoConstraints = false
        scroll.documentView = document
        let clip = scroll.contentView
        let bar = sessionBar()
        let content = window.contentView!
        for view in [scroll, bar] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }
        let fill = body.widthAnchor.constraint(equalTo: document.widthAnchor, constant: -48)
        fill.priority = .defaultHigh
        NSLayoutConstraint.activate([
            content.widthAnchor.constraint(greaterThanOrEqualToConstant: 496),
            content.heightAnchor.constraint(greaterThanOrEqualToConstant: 280),
            scroll.topAnchor.constraint(equalTo: content.topAnchor),
            scroll.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            scroll.bottomAnchor.constraint(equalTo: bar.topAnchor, constant: -6),
            document.topAnchor.constraint(equalTo: clip.topAnchor),
            document.leadingAnchor.constraint(equalTo: clip.leadingAnchor),
            document.widthAnchor.constraint(equalTo: clip.widthAnchor),
            body.topAnchor.constraint(equalTo: document.topAnchor, constant: 18),
            body.bottomAnchor.constraint(equalTo: document.bottomAnchor, constant: -14),
            body.centerXAnchor.constraint(equalTo: document.centerXAnchor),
            body.widthAnchor.constraint(lessThanOrEqualTo: document.widthAnchor, constant: -48),
            body.widthAnchor.constraint(lessThanOrEqualToConstant: 700), fill,
            bar.centerXAnchor.constraint(equalTo: content.centerXAnchor),
            bar.widthAnchor.constraint(equalTo: body.widthAnchor, constant: 12),
            bar.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -16),
        ])
    }

    private func displaySelection() {
        if let peer = selection.peer {
            destination.stringValue = "Windows desktop"
            route.stringValue = "\(peer.host):\(peer.port)  ·  This Mac \(peer.local)"
        } else {
            destination.stringValue = "Add a Windows desktop"
            route.stringValue = "Use an existing Union pairing."
        }
        menuDestination.title = selection.peer.map { "Windows · \($0.host):\($0.port)" } ?? "No Windows pairing"
        change.isHidden = selection.peer == nil
        placement.selectedSegment = selection.peer?.placement == .left ? 0 : 1
        access.selectedSegment = selection.access == .control ? 1 : 0
        changeAccess()
        let prompt = switch build {
        case .standard: selection.peer == nil ? "Have your Windows public certificate and fingerprint ready."
                                             : "Start Union on Windows with the same access mode."
        case .trial: "Start the matching Windows trial. Changes last until you quit."
        case .desktop: "Start Union on Windows. Each session needs your approval."
        }
        status("Not connected", prompt)
    }

    private func status(_ title: String, _ text: String, error: Bool = false, active: Bool = false) {
        headline.stringValue = title
        notice.stringValue = text
        notice.textColor = error || active ? .labelColor : .secondaryLabelColor
        let icon = error ? "exclamationmark.triangle.fill" : active ? "checkmark.circle.fill" : viewer != nil ? "clock" : "circle"
        stateIcon.image = NSImage(systemSymbolName: icon, accessibilityDescription: nil)
        stateIcon.contentTintColor = error ? .systemOrange : active ? .systemGreen : .secondaryLabelColor
        let menuIcon = error || active ? icon : (viewer != nil || reconnect.pending ? "ellipsis.circle" : "desktopcomputer")
        updateStatusIndicator(title, symbol: menuIcon)
        if NSApp.isActive && window.isVisible { announce(error ? "\(title). \(text)" : title) }
    }

    private func updateStatusIndicator(_ title: String, symbol: String) {
        menuStatus.title = title
        let description = "Union — \(title)"
        let image = NSImage(systemSymbolName: symbol, accessibilityDescription: description)
        image?.isTemplate = true
        menuStatus.image = image
        if let button = statusItem?.button {
            button.image = image
            button.toolTip = description
            button.setAccessibilityLabel(description)
        }
    }

    private var editing: Bool { viewer == nil && !reconnect.pending && !quitting && !sleeping }
    private var position: Placement { placement.selectedSegment == 0 ? .left : .right }

    private func removePreference() {
        if let key = preset.preferenceKey { UserDefaults.standard.removeObject(forKey: key) }
    }

    @objc private func editPairing() {
        guard editing, window.attachedSheet == nil, menuPairing.isEnabled else { return }
        let editor = PairingEditor(selection, build: build, placement: position)
        showLauncher()
        editor.present(on: window) { [weak self] editor in
            guard let self else { return }
            if selection.peer != editor.selection.peer || editor.reset { report = nil }
            selection = editor.selection
            if editor.reset || !selection.remember { removePreference() }
            displaySelection()
        }
    }

    @objc private func showTrialFile() {
        guard window.attachedSheet == nil, let trialURL else { return }
        NSWorkspace.shared.activateFileViewerSelecting([trialURL])
    }

    @objc private func showReport() {
        guard editing, window.attachedSheet == nil, let report else { return }
        let alert = NSAlert()
        alert.messageText = build == .trial ? "Last trial" : "Session details"
        if build.recordsResults {
            alert.informativeText = trialURL == nil ? "Could not save this result. Copy the report below."
                : "~/Library/Application Support/Union/Last Trial.txt"
        }
        let scroll = NSTextView.scrollableTextView()
        scroll.frame.size = NSSize(width: 500, height: 260)
        let text = scroll.documentView as! NSTextView
        text.isRichText = false
        text.isEditable = false
        text.isSelectable = true
        text.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
        text.textContainerInset = NSSize(width: 8, height: 8)
        text.string = report
        text.setAccessibilityLabel("Session report")
        alert.accessoryView = scroll
        alert.addButton(withTitle: "Done")
        if trialURL != nil { alert.addButton(withTitle: "Show in Finder") }
        showLauncher()
        alert.beginSheetModal(for: window) { [weak self] response in
            if response == .alertSecondButtonReturn { self?.showTrialFile() }
        }
    }

    private func showResult(_ outcome: SessionEnd, failureTitle: String = "Session failed") {
        access.selectedSegment = selection.access == .control ? 1 : 0
        changeAccess()
        let failed: Bool
        if case .failed = outcome { failed = true } else { failed = false }
        var message = outcome.notice(for: build)
        report = outcome.summary
        if let result = TrialResult(outcome, build: build) {
            report = result.text
            do {
                trialURL = try result.save(previous: lastTrial)
            } catch {
                trialURL = nil
                message += " Could not save the report."
            }
            lastTrial = result
            // Trial builds still surface results; desktop sessions leave focus alone.
            if build == .trial { showLauncher() }
        }
        status(failed ? failureTitle : reconnect.pending ? "Reconnect pending…" : "Disconnected", message, error: failed)
        updateAction()
    }

    private func resetSharing() {
        toMac.state = .off
        toWindows.state = .off
        filesToMac.state = .off
        filesToWindows.state = .off
        imagesToMac.state = .off
        imagesToWindows.state = .off
        playbackAudio.state = .off
                    playbackAudio.state = .off
    }

    @objc private func changePlaybackMute() { viewer?.playbackControl(muteAudio.state == .on ? 101 : 102) }

    @objc private func changePlaybackVolume() { viewer?.playbackControl(UInt8(playbackVolume.integerValue)) }

    @objc private func changeAccess() {
        resetSharing()
        explanation.stringValue = access.selectedSegment == 1
            ? "Keyboard and mouse control Windows. Leaving the picture releases input, not sharing."
            : "View only sends no keyboard, mouse or clipboard data."
        updateAction()
    }

    private func updateAction() {
        let stopping = viewer?.stopping == true
        let invalidPreset = build == .desktop && selection.peer == nil
        if reconnect.pending { action.title = "Cancel Reconnect" }
        else if stopping { action.title = "Disconnecting…" }
        else if viewer != nil { action.title = "Disconnect" }
        else if selection.peer == nil { action.title = "Set Up Pairing…" }
        else { action.title = selection.isReconnect ? "Reconnect…" : "Connect…" }
        action.keyEquivalent = editing ? "\r" : ""
        action.isEnabled = !quitting && !sleeping && !invalidPreset && (!stopping || reconnect.pending)
        action.hasDestructiveAction = viewer != nil && !stopping
        reconnectButton.isHidden = reconnect != .available
        menuReconnect.isHidden = reconnectButton.isHidden
        menuAction.title = action.title
        menuAction.isEnabled = action.isEnabled
        quickAction.title = action.title
        updateStatusActions()
        menuPairing.isEnabled = editing && !invalidPreset
        change.isEnabled = menuPairing.isEnabled
        let configured = editing && selection.peer != nil
        placement.isEnabled = configured
        access.isEnabled = configured
        let canShare = configured && access.selectedSegment == 1
        toMac.isEnabled = canShare
        toWindows.isEnabled = canShare
        filesToMac.isEnabled = canShare
        filesToWindows.isEnabled = canShare
        imagesToMac.isEnabled = canShare
        imagesToWindows.isEnabled = canShare
        playbackAudio.isEnabled = canShare
        muteAudio.isEnabled = viewer?.playbackAudio == true && !stopping
        playbackVolume.isEnabled = muteAudio.isEnabled
        menuReport.isEnabled = editing && report != nil
        menuFinder.isEnabled = trialURL != nil
        reportButton.isHidden = !menuReport.isEnabled
        for item in window.toolbar?.items ?? [] {
            if item.itemIdentifier == Self.diagnostics { item.isEnabled = menuReport.isEnabled }
            if item.itemIdentifier == Self.finder { item.isEnabled = menuFinder.isEnabled }
        }
    }

    @objc private func sessionAction() {
        guard window.attachedSheet == nil, !quitting, !sleeping else { return }
        if viewer != nil || reconnect.pending { disconnect(); return }
        guard var peer = selection.peer else { editPairing(); return }
        peer.placement = position
        let mode: Access = access.selectedSegment == 1 ? .control : .view
        let request = SessionRequest(mode, toMac: toMac.state == .on, toWindows: toWindows.state == .on,
                                     filesToMac: filesToMac.state == .on, filesToWindows: filesToWindows.state == .on,
                                     imagesToMac: imagesToMac.state == .on, imagesToWindows: imagesToWindows.state == .on,
                                     playbackAudio: playbackAudio.state == .on)
        confirm(peer, request)
    }

    private func confirm(_ peer: Peer, _ request: SessionRequest) {
        showLauncher()
        let alert = NSAlert()
        alert.messageText = "\(request.access == .control ? "Control" : "View") \(peer.host):\(peer.port)?"
        let consent = request.confirmation(for: build)
        if request.access == .control {
            let scroll = NSTextView.scrollableTextView()
            scroll.frame.size = NSSize(width: 440, height: 228)
            let text = scroll.documentView as! NSTextView
            text.isRichText = false
            text.isEditable = false
            text.isSelectable = true
            text.font = .preferredFont(forTextStyle: .body)
            text.textContainerInset = NSSize(width: 8, height: 8)
            text.string = consent
            text.setAccessibilityLabel("Review session permissions")
            alert.accessoryView = scroll
        } else {
            alert.informativeText = consent
        }
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: request.access == .control ? "Start Interactive Session" : "Start View Only")
        alert.beginSheetModal(for: window) { [weak self] answer in
            if answer == .alertSecondButtonReturn { self?.connect(peer, request) }
            else { self?.resetSharing() }
        }
    }

    private func connect(_ peer: Peer, _ request: SessionRequest) {
        guard viewer == nil, !quitting, !sleeping else { return }
        do {
            muteAudio.state = .off
            playbackVolume.integerValue = 100
            viewer = try Viewer(executable: bundledViewer(), peer: peer, request: request,
                                build: build) { [weak self] event in
                guard let self else { return }
                switch event {
                case .admitted:
                    guard !sleeping, !quitting, viewer?.stopping == false else { return }
                    showAdmission(peer, request)
                case .reportError:
                    reconnect = .idle
                    status("Disconnecting", "The viewer returned an unreadable report.", error: true)
                    updateAction()
                case .ended(let outcome):
                    viewer = nil
                    resetSharing()
                    let next = reconnect.ended(outcome, now: ProcessInfo.processInfo.systemUptime)
                    showResult(outcome)
                    if case .failed = outcome, !quitting, !NSApp.isActive {
                        NSApp.requestUserAttention(.informationalRequest)
                    }
                    if quitting { NSApp.reply(toApplicationShouldTerminate: true) }
                    else if let next { offerReconnect(peer, token: next.token, delay: next.delay) }
                }
            }
            showConnecting()
        } catch let error as ValidationError {
            showResult(.failed(error.message), failureTitle: "Viewer unavailable")
        } catch {
            showResult(.failed("macOS could not start the bundled Union viewer. Check the app signature and permissions."),
                       failureTitle: "Viewer unavailable")
        }
    }

    private func showConnecting() {
        status("Connecting…", "Waiting for Windows to authenticate and admit this session.")
        updateAction()
    }

    private func showAdmission(_ peer: Peer, _ request: SessionRequest) {
        if let value = selection.admitted(peer), let key = preset.preferenceKey {
            UserDefaults.standard.set(value, forKey: key)
        }
        if selection.reconnectPeer == peer { reconnect.admitted(request.access, build: build) }
        window.orderOut(nil)
        status(request.access == .control ? "Connected · Interactive" : "Connected · View only",
               request.admitted(for: build), active: true)
        updateAction()
    }

    @objc private func reconnectSession() {
        guard !quitting, !sleeping, window.attachedSheet == nil, reconnect == .available else { return }
        disconnect(reconnecting: true)
    }

    private func disconnect(reconnecting: Bool = false) {
        reconnect.stop(reconnect: reconnecting)
        if let viewer {
            viewer.stop()
            status("Disconnecting…", reconnect.pending
                   ? "Closing the viewer before asking for fresh approval. Clipboard and playback audio will be off."
                   : "Waiting for the viewer to close.")
        } else {
            status("Disconnected", notice.stringValue)
        }
        updateAction()
    }

    private func offerReconnect(_ peer: Peer, token: UUID, delay: TimeInterval) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, !self.quitting, !self.sleeping, self.viewer == nil,
                  let request = self.reconnect.confirmation(token, now: ProcessInfo.processInfo.systemUptime) else { return }
            access.selectedSegment = 1
            resetSharing()
            guard selection.reconnectPeer == peer else { updateAction(); return }
            updateAction()
            confirm(peer, request)
        }
    }

    @objc private func willSleep(_ notification: Notification) {
        sleeping = true
        if let sheet = window.attachedSheet { window.endSheet(sheet, returnCode: .cancel) }
        resetSharing()
        disconnect()
    }

    @objc private func didWake(_ notification: Notification) {
        sleeping = false
        updateAction()
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool { sender.attachedSheet == nil }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        quitting = true
        guard viewer != nil else {
            reconnect = .idle
            updateAction()
            return .terminateNow
        }
        disconnect()
        return .terminateLater
    }
}

#if LAUNCHER_CHECKS
extension Union {
    static func checkOfflineLauncher(_ peer: Peer) -> Union {
        precondition(NSApplication.shared.setActivationPolicy(.accessory))
        let launcher = Union()
        let menu = launcher.statusMenu
        launcher.layoutWindow()
        launcher.window.setFrameOrigin(NSPoint(x: -8000, y: -8000))
        launcher.window.alphaValue = 0
        launcher.window.ignoresMouseEvents = true
        launcher.window.animationBehavior = .none
        launcher.displaySelection()
        precondition(launcher.menuStatus.title == "Not connected" && launcher.quickAction.title == "Set Up Pairing…")
        precondition(launcher.menuStatus.image?.isTemplate == true)
        launcher.selection.change(to: peer, remember: false) // Never touch actual launcher preferences.
        launcher.displaySelection()
        precondition(launcher.menuDestination.title == "Windows · \(peer.host):\(peer.port)")
        precondition(launcher.quickAction.isEnabled && launcher.quickAction.title == "Connect…")
        launcher.performQuickAction()
        guard let sheet = launcher.window.attachedSheet else { fatalError("Quick Connect bypassed confirmation") }
        launcher.menuNeedsUpdate(menu)
        precondition(!launcher.quickAction.isEnabled && launcher.viewer == nil)
        launcher.window.endSheet(sheet, returnCode: .alertFirstButtonReturn)
        precondition(launcher.viewer == nil)
        precondition(!launcher.applicationShouldTerminateAfterLastWindowClosed(NSApp))
        let closeOnly = launcher.windowShouldClose(launcher.window)
        precondition(closeOnly && !launcher.quitting)
        launcher.window.close()
        precondition(!launcher.window.isVisible)
        let idleQuit = Union()
        precondition(launcher.quickQuit.target === NSApp && idleQuit.applicationShouldTerminate(NSApp) == .terminateNow)
        return launcher
    }

    func checkOfflineConnecting(_ viewer: Viewer) {
        self.viewer = viewer
        showConnecting()
        precondition(menuStatus.title == "Connecting…" && quickAction.isEnabled && quickAction.title == "Disconnect",
                     "Busy menu: \(menuStatus.title), \(quickAction.title), enabled=\(quickAction.isEnabled), sheet=\(window.attachedSheet != nil)")
        showLauncher()
        precondition(window.isVisible)
    }

    func checkOfflineAdmission(_ peer: Peer, _ request: SessionRequest, quit: Bool) {
        showAdmission(peer, request)
        precondition(!window.isVisible && menuStatus.title == "Connected · Interactive")
        precondition(stateIcon.contentTintColor == .systemGreen && quickAction.title == "Disconnect")
        precondition(menuStatus.image?.accessibilityDescription == "Union — Connected · Interactive")
        if quit { precondition(applicationShouldTerminate(NSApp) == .terminateLater) }
        else { performQuickAction() }
        precondition(viewer?.stopping == true && !quickAction.isEnabled && menuStatus.title == "Disconnecting…")
        precondition(quickQuit.isEnabled != quit && !reconnect.pending)
    }

    func checkOfflineEnd(_ outcome: SessionEnd) {
        viewer = nil
        showResult(outcome)
        precondition(!window.isVisible && menuStatus.title == "Disconnected")
        precondition(quickAction.isEnabled != quitting && quickAction.title == "Reconnect…")
    }

    private func performQuickAction() {
        statusMenu.performActionForItem(at: statusMenu.index(of: quickAction))
    }
}
#endif
