// App state: holds the broker lease (heartbeat every 5 s), push-subscribed status, user actions.
import AppKit
import Foundation
import ServiceManagement

@MainActor
final class RouterModel: ObservableObject {
    nonisolated static let ctlPath = "/var/run/lanloom/ctl.sock"
    nonisolated static let statusPath = "/var/run/lanloom/status.sock"

    @Published var status: Status?
    @Published var connected = false
    /// The service is running (status socket answers) but the control socket refuses this account.
    @Published var brokerRefusing = false
    @Published var lastError: String?
    /// An Internet Sharing change is being applied (it restarts sharing, ~10 s).
    @Published var sharingBusy = false
    /// What was just asked for, shown at once while Internet Sharing restarts (the broker answers when it is back).
    @Published var sharingPending: SharingRequest?

    struct SharingRequest: Equatable {
        let on: Bool
        let ports: [String]
    }

    /// Internet Sharing on/off with these ports in "To devices using". The broker accepts at once and applies in
    /// the background (`sharing_applying`); the menu shows the request until the broker reports it done.
    func setSharing(on: Bool, ports: [String]) {
        sharingBusy = true
        sharingPending = SharingRequest(on: on, ports: ports)
        send(.setSharing(enabled: on, ports: ports)) { [weak self] err in
            guard let self, let err else { return }
            self.sharingBusy = false
            self.sharingPending = nil
            self.lastError = err
        }
    }

    /// A status update while a sharing change is in flight: done once the broker no longer applies it.
    private func trackSharing(_ s: Status) {
        guard sharingBusy, s.sharing_applying != true else { return }
        sharingBusy = false
        if let e = s.sharing_error { lastError = "Internet Sharing: \(e)" }
        // with the menu open the displayed status is held: show the final state from this update until it closes
        sharingPending = menuOpen
            ? SharingRequest(on: s.sharing_on ?? sharingPending?.on ?? false,
                             ports: (s.sharing_ports ?? []).filter(\.shared).map(\.ifname))
            : nil
    }

    /// "Share from": "auto" | "phone" | "wifi" (a setting, applied live).
    func setSource(_ source: String) {
        guard var st = status?.settings, st.uplink_source != source else { return }
        st.uplink_source = source
        send(.setSettings(st)) { [weak self] err in self?.lastError = err }
    }
    let notifier = Notifier()
    let speed = SpeedTest()

    func runSpeedTest() {
        let via = (status?.uplink_installed ?? false) ? "phone" : "other"
        let engine = status?.engine_placement ?? "dataplane"
        speed.run(via: via, engine: engine) { [weak self] r in
            let where_ = via == "phone" ? "over the phone (USB)" : "over the Mac's other connection"
            self?.notifier.postNow(title: r.error == nil ? "Speed test \(where_)" : "Speed test failed", body: r.summary)
        }
    }

    func setEngine(_ p: String) { send(.setEnginePlacement(p)) }
    /// While a menu is open, status updates are held: a changed MenuBarExtra rebuilds its menu, and macOS closes an
    /// open menu when that happens (the 2 s speed updates closed it before you could click).
    private var menuOpen = false
    private var heldStatus: Status?
    private var menuObservers: [NSObjectProtocol] = []

    private func watchMenus() {
        let nc = NotificationCenter.default
        menuObservers.append(nc.addObserver(forName: NSMenu.didBeginTrackingNotification, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.menuOpen = true }
        })
        menuObservers.append(nc.addObserver(forName: NSMenu.didEndTrackingNotification, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.menuOpen = false
                if let s = self.heldStatus { self.heldStatus = nil; self.show(s) }
                if !self.sharingBusy { self.sharingPending = nil }
            }
        })
    }

    private func apply(_ s: Status) {
        notifier.handle(s.notices ?? [])
        trackSharing(s)
        if menuOpen { heldStatus = s } else { show(s) }
    }

    // MARK: What is drawn (see RedrawGate)
    private var gate = RedrawGate()
    /// Newer numbers than the ones drawn, and the redraw planned for them (the service may send nothing after them).
    private var waiting: Status?
    private var redrawPlanned = false

    private func show(_ s: Status) {
        waiting = nil
        let windowOpen = NSApplication.shared.windows.contains { $0.isVisible && $0.canBecomeMain }
        switch gate.judge(s, at: ProcessInfo.processInfo.systemUptime, windowOpen: windowOpen) {
        case .now: status = s
        case .nothing: break
        case .later(let seconds):
            waiting = s
            guard !redrawPlanned else { return }
            redrawPlanned = true
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { [weak self] in
                guard let self else { return }
                self.redrawPlanned = false
                guard let s = self.waiting else { return }
                if self.menuOpen { self.waiting = nil; self.heldStatus = self.heldStatus ?? s } else { self.show(s) }
            }
        }
    }

    // MARK: Connection to the service
    struct Timing {
        var heartbeat: TimeInterval = 5
        /// Until the next try: when the service could not be reached, and after a working connection ended.
        var retry: TimeInterval = 3
        var reconnect: TimeInterval = 1
        /// Longest wait for an answer (hotspot changes take up to half a minute): then the service hangs.
        var answer: TimeInterval = 90
    }
    private let ctlPath: String
    private let statusPath: String
    private let timing: Timing
    /// Counts connections: whatever an earlier one still reports is ignored.
    private var session = 0
    private var updates: IPCConnection?
    private var control: IPCConnection?
    /// On the IPC queue, not the main run loop: a main-thread Timer does not fire while a menu or alert is open.
    private var heartbeat: DispatchSourceTimer?
    private let io = DispatchQueue(label: "lanloom.ipc")

    init(ctlPath: String = RouterModel.ctlPath, statusPath: String = RouterModel.statusPath, timing: Timing = Timing()) {
        self.ctlPath = ctlPath
        self.statusPath = statusPath
        self.timing = timing
        watchMenus()
        connect()
    }

    private func connect() {
        session += 1
        let (mine, ctlPath, statusPath, answer) = (session, ctlPath, statusPath, timing.answer)
        io.async { [weak self] in
            let c = IPCConnection(path: ctlPath, answerWithin: answer)
            guard let c, c.call(.hello) != nil else {
                // The read-only socket answering means the service is up but refuses this account (e.g. it is
                // still bound as root's from before login); the broker hands it over by itself within seconds.
                let silent = c != nil
                let up = !silent && IPCConnection(path: statusPath) != nil
                DispatchQueue.main.async {
                    guard let self, self.session == mine else { return }
                    self.brokerRefusing = up
                    self.lastError = up
                        ? "Lanloom's service is running but won't accept this account yet. If this doesn't clear in a few seconds, run: sudo launchctl kickstart -k system/dev.lanloom.broker"
                        : silent ? "Lanloom's service does not answer" : "Broker not running (\(ctlPath))"
                    self.lost(mine, again: self.timing.retry)
                }
                return
            }
            let lease = c.call(.acquireLease)
            DispatchQueue.main.async {
                guard let self, self.session == mine else { return }
                self.control = c
                self.connected = true
                self.brokerRefusing = false
                if case .error(_, let m) = lease { self.lastError = m } else { self.lastError = nil }
                self.startHeartbeat()
                self.subscribe()
            }
        }
    }

    /// Connection `mine` is over, whoever notices first (heartbeat, updates, a command): clean up and connect again.
    private func lost(_ mine: Int, again: TimeInterval? = nil) {
        guard mine == session else { return }
        session += 1
        let next = session
        connected = false
        heartbeat?.cancel()
        heartbeat = nil
        control?.end()
        updates?.end()
        control = nil
        updates = nil
        sharingBusy = false // (its outcome is in the first status of the next connection)
        sharingPending = nil
        DispatchQueue.main.asyncAfter(deadline: .now() + (again ?? timing.reconnect)) { [weak self] in
            guard let self, self.session == next else { return }
            self.connect()
        }
    }

    private func startHeartbeat() {
        heartbeat?.cancel()
        guard let c = control else { return }
        let mine = session
        let t = DispatchSource.makeTimerSource(queue: io)
        t.schedule(deadline: .now() + timing.heartbeat, repeating: timing.heartbeat, leeway: .milliseconds(500))
        t.setEventHandler { [weak self] in
            if c.call(.heartbeat) == nil { DispatchQueue.main.async { self?.lost(mine) } }
        }
        t.resume()
        heartbeat = t
    }

    private func subscribe() {
        let (mine, path) = (session, statusPath)
        guard let sub = IPCConnection(path: path) else { return lost(mine) }
        updates = sub
        Thread.detachNewThread { [weak self] in
            if sub.send(.subscribe) {
                while let r = sub.receive() {
                    switch r {
                    case .status(let s), .event(let s):
                        DispatchQueue.main.async { if let self, self.session == mine { self.apply(s) } }
                    default: continue
                    }
                }
            }
            DispatchQueue.main.async { self?.lost(mine) }
        }
    }

    /// Send and hand the outcome back on the main thread (nil = success, else a message for the user).
    func send(_ r: Request, done: @escaping @MainActor (String?) -> Void) {
        guard let c = control else { done("Lanloom's background service is not running."); return }
        let mine = session
        io.async {
            let resp = c.call(r)
            DispatchQueue.main.async {
                switch resp {
                case .error(_, let m)?: done(m)
                case nil:
                    self.lost(mine)
                    done("Lost the connection to Lanloom's background service.")
                default: done(nil)
                }
            }
        }
    }

    func send(_ r: Request) {
        guard let c = control else { return }
        let mine = session
        io.async { [weak self] in
            let resp = c.call(r)
            DispatchQueue.main.async {
                switch resp {
                case .error(let code, let m)?: self?.lastError = "\(code): \(m)"
                case nil: self?.lost(mine)
                default: break
                }
            }
        }
    }

    // MARK: Launch at Login (SMAppService.mainApp): after a reboot the app relaunches and re-acquires the lease,
    // so routing resumes by itself.
    @Published var launchAtLogin: Bool = SMAppService.mainApp.status == .enabled

    func setLaunchAtLogin(_ on: Bool) {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            lastError = nil
        } catch {
            lastError = "Launch at Login: \(error.localizedDescription)"
        }
        launchAtLogin = SMAppService.mainApp.status == .enabled
        if SMAppService.mainApp.status == .requiresApproval {
            lastError = "Approve Lanloom in System Settings › General › Login Items"
            SMAppService.openSystemSettingsLoginItems()
        }
    }

    var daemonStatus: String { DaemonCLI.describe(SMAppService.daemon(plistName: DaemonCLI.plistName).status) }


    func repairAll() { send(.repair("all")) }

    // MARK: Hotspot devices

    func setBlocked(_ d: DeviceView, _ blocked: Bool) { send(.setDeviceBlocked(mac: d.mac, blocked: blocked)) }

    func rename(_ d: DeviceView) {
        let a = NSAlert()
        a.messageText = "Rename \(d.name)"
        a.informativeText = d.announced_name.map { "It calls itself “\($0)”. Leave empty to use that name." } ?? "Leave empty to clear the name."
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 24))
        field.stringValue = d.custom_name ? d.name : ""
        field.placeholderString = d.announced_name ?? "Device name"
        a.accessoryView = field
        a.addButton(withTitle: "Save")
        a.addButton(withTitle: "Cancel")
        NSApp.activate(ignoringOtherApps: true)
        a.window.initialFirstResponder = field
        guard a.runModal() == .alertFirstButtonReturn else { return }
        let v = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        send(.setDeviceName(mac: d.mac, name: v.isEmpty ? nil : v))
    }

    func copy(_ s: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
    }

    var devices: [DeviceView] { status?.devices ?? [] }
    var onlineDevices: Int { devices.filter(\.online).count }

    var hooksMissing: Bool { status?.faults.contains { $0.kind == "firewall_hooks_missing" } ?? false }

    func confirmRestorePf() {
        let a = NSAlert()
        a.messageText = "Restore the stock pf ruleset?"
        a.informativeText = "The current ruleset is saved to /var/db/lanloom/pf.asfound first, then /etc/pf.conf (the macOS default) is loaded. Use this when old tethering scripts replaced the ruleset and removed the com.apple hooks that Internet Sharing and Lanloom's NAT need."
        a.addButton(withTitle: "Restore")
        a.addButton(withTitle: "Cancel")
        NSApp.activate(ignoringOtherApps: true)
        if a.runModal() == .alertFirstButtonReturn { send(.restoreStockFirewall(confirmed: true)) }
    }

    func openSharingSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.Sharing-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
    }

    /// The broker binary macOS must give Full Disk Access to (it guards the Wi-Fi hotspot settings even from root):
    /// the LaunchDaemon copy if that install is used, else the one inside the app.
    var brokerBinary: String {
        let daemon = "/Library/Application Support/Lanloom/bin/lanloomd"
        if FileManager.default.fileExists(atPath: daemon) { return daemon }
        return Bundle.main.bundlePath + "/Contents/Resources/bin/lanloomd"
    }

    /// Full Disk Access can only be granted by the user (macOS privacy rule, not even root may do it): open the
    /// exact list and show the file to drag into it. The broker re-reads the hotspot settings on its own.
    func grantFullDiskAccess() {
        let a = NSAlert()
        a.messageText = "Allow Lanloom to change the hotspot"
        a.informativeText = "macOS lets only you grant this, once per signing certificate.\n\n1. System Settings opens at Full Disk Access, and Finder shows “lanloomd”.\n2. If “lanloomd” is already in the list, remove it with − (an old entry can show as on but no longer count). Then drag “lanloomd” into the list and make sure its switch is on.\n\nLanloom notices by itself within a minute."
        a.addButton(withTitle: "Open Full Disk Access")
        a.addButton(withTitle: "Cancel")
        NSApp.activate(ignoringOtherApps: true)
        guard a.runModal() == .alertFirstButtonReturn else { return }
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles") {
            NSWorkspace.shared.open(url)
        }
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: brokerBinary)])
    }

    /// Close the menu-bar app only: the broker keeps routing (it does not depend on the app being open).
    func quitKeepRouting() {
        heartbeat?.cancel()
        NSApp.terminate(nil)
    }

    /// Explicit stop: release the lease → the broker stops sharing (NAT off, TetherSource disabled — never deleted —
    /// so Internet Sharing stops; wired ports back on their own) and stays stopped, even across a
    /// reboot, until Lanloom is opened again. This Mac keeps its internet from the phone unless Settings › This Mac
    /// says otherwise (that setting off is the full stop).
    func quit() {
        heartbeat?.cancel()
        if let c = control {
            // (not for ever: a service that hangs must not keep the app from quitting)
            let done = DispatchSemaphore(value: 0)
            io.async { _ = c.call(.releaseLease); done.signal() }
            _ = done.wait(timeout: .now() + 30)
        }
        NSApp.terminate(nil)
    }
}
