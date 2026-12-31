// MenuBarExtra (.menu style) + an on-demand Status window. No polling timers besides the lease heartbeat, no charts,
// SF Symbols only (PLAN.md M5 / 30 MB budget).
import ServiceManagement
import SwiftUI

@main
struct LanloomApp: App {
    @StateObject private var model = RouterModel()

    init() {
        if let code = DaemonCLI.runIfRequested() { exit(code) }
    }

    var body: some Scene {
        MenuBarExtra {
            MenuContent(model: model)
        } label: {
            Image(systemName: icon)
        }
        .menuBarExtraStyle(.menu)

        Window("Lanloom", id: "status") {
            StatusView(model: model)
        }
        .windowResizability(.contentSize)

        Window("Lanloom Settings", id: "settings") {
            SettingsWindow(model: model)
        }
        .windowResizability(.contentSize)

        Window("Hotspot Settings", id: "hotspot") {
            HotspotSettingsView(model: model)
        }
        .windowResizability(.contentSize)
    }

    private var icon: String {
        guard model.connected, let s = model.status else { return "antenna.radiowaves.left.and.right.slash" }
        switch s.state?.state {
        case "running": return "antenna.radiowaves.left.and.right"
        case "degraded": return "exclamationmark.triangle"
        default: return "antenna.radiowaves.left.and.right.slash"
        }
    }
}

/// One-line summaries shared by the menu and the window.
struct Lines {
    let s: Status?

    var phone: String {
        guard let s else { return "Phone link: —" }
        if let p = s.phone {
            return p.holding ? "Phone link: USB blinked, holding…" : "Phone link: \(p.addr) via \(p.gateway)"
        }
        if s.faults.contains(where: { $0.kind == "phone_tethering_off" }) { return "Phone link: USB tethering is off on the phone" }
        if let f = s.faults.first(where: { $0.kind == "phone_in_use" }) { return "Phone link: in use by \(f.detail ?? "another app")" }
        if s.faults.contains(where: { $0.kind == "phone_absent" }) { return "Phone link: phone not connected" }
        return s.enabled ? "Phone link: waiting" : "Phone link: off"
    }

    var uplink: String {
        guard let s else { return "Mac internet: —" }
        if s.vpn_active == true { return "Mac internet: VPN (phone link yields)" }
        return s.uplink_installed ? "Mac internet: phone (USB)" : "Mac internet: Wi-Fi / as before"
    }

    /// "↓ 12.3 Mbps ↑ 1.1 Mbps · today 1.2 GB" (phone link: everything that uses mobile data)
    var speed: String? {
        guard let t = s?.traffic, s?.phone != nil else { return nil }
        return "↓ \(Fmt.rate(t.mobile_down_bps))  ↑ \(Fmt.rate(t.mobile_up_bps))  ·  today \(Fmt.bytes(t.today_mobile_bytes))"
    }

    var lan: String {
        guard let s else { return "Hotspot: —" }
        if s.waiting_for_source == true { return "Hotspot: off until a phone or a cable brings internet" }
        guard let l = s.lan else { return s.enabled ? "Hotspot: starting…" : "Hotspot: off" }
        if !l.bridge_present {
            let kinds = Set(s.faults.map(\.kind))
            if kinds.contains("sharing_starting") { return "Hotspot: Internet Sharing is starting…" }
            if kinds.contains("sharing_no_ports") { return "Hotspot: no port to share to is plugged in" }
            if kinds.contains("sharing_paused_for_wifi") { return "Hotspot: paused, Wi-Fi is the internet source" }
            return "Hotspot: Internet Sharing is off"
        }
        return "Hotspot: \(l.ap_active ? "Wi-Fi on" : "no Wi-Fi AP"), firewall \(s.firewall_applied ? "on" : "off"), DNS \(s.dns_running ? "on" : "off")"
    }

    /// One line per wired port of the settings.
    var wired: [String] {
        (s?.lan?.wired ?? []).map { w in
            if w.present == false { return "Wired port \(w.ifname): adapter not plugged in" }
            return "Wired port \(w.ifname): \(w.bridged ? "on the hotspot's network" : "on its own")"
        }
    }

    var backup: String {
        switch s?.backup {
        case "ready": return "ready"
        case "not_ready": return "waiting for power and Wi-Fi"
        case "waiting_for_phone": return "power cut, waiting for the phone"
        case "sharing": return "power cut, sharing"
        default:
            guard let s, s.settings?.power_cut_backup == true else { return "off" }
            if s.enabled { return "Routing is on already" }
            return Self.ownSource(s).map { "off: “Share from” is set to \($0)" } ?? "off"
        }
    }

    /// "Share from" is fixed to a connection of the Mac itself, so the phone is not used.
    static func ownSource(_ s: Status) -> String? {
        switch s.settings?.uplink_source {
        case "wifi": return "Wi-Fi"
        case "ethernet": return "Ethernet"
        default: return nil
        }
    }

    var battery: String? {
        guard let p = s?.power else { return nil }
        let b = p.battery_percent.map { "\($0)%" } ?? "no battery"
        return "Battery \(b)\(p.on_ac ? " (AC)" : ""), lid-mode cutoff \(p.cutoff_percent)%\(p.thermal_critical ? " — thermal!" : "")"
    }
}

/// Compact menu: one headline, two summary lines, the few things used daily, everything else one level down.
struct MenuContent: View {
    @ObservedObject var model: RouterModel
    @Environment(\.openWindow) private var openWindow

    private var s: Status? { model.status }

    /// The one-line answer to "is it working?".
    private var headline: String {
        if !model.connected && model.brokerRefusing { return "◐ Lanloom is running but locked to another account" }
        guard model.connected, let s else { return "○ Lanloom isn't running" }
        if s.backup == "waiting_for_phone" { return "◐ Power cut: plug in the phone, USB tethering on" }
        if !s.enabled {
            // Routing off only stops sharing: this Mac may still be online through the phone
            if s.uplink_installed && s.faults.contains(where: { $0.kind == "phone_no_internet" }) { return "◐ The phone is connected but has no internet" }
            return s.uplink_installed ? "● Phone internet on this Mac · Routing off" : "○ Lanloom — routing is off"
        }
        let kinds = Set(s.faults.map(\.kind))
        if kinds.contains("no_wifi_uplink") { return "◐ Share from Wi-Fi: join a Wi-Fi network" }
        if kinds.contains("no_ethernet_uplink") { return "◐ Share from Ethernet: plug in a cable to the router" }
        if let own = ["wifi": "Wi-Fi", "ethernet": "Ethernet"][s.active_source ?? ""] {
            return "● " + (sharingSuffix(kinds).map { "\(own) internet on this Mac · \($0)" } ?? "Sharing \(own) internet")
        }
        if kinds.contains("phone_tethering_off") { return "◐ Turn on USB tethering on the phone" }
        if s.waiting_for_source == true && !kinds.contains("phone_in_use") { return "◐ Hotspot off: waiting for internet to share" }
        if let f = s.faults.first(where: { $0.kind == "phone_in_use" }) {
            return "◐ The phone is in use by \(Fault.holderName(f.detail))"
        }
        if kinds.contains("phone_absent") { return "◐ Waiting for the phone (USB)" }
        if s.phone?.holding == true { return "◐ Phone reconnecting…" }
        if kinds.contains("phone_no_internet") { return "◐ The phone is connected but has no internet" }
        if let x = sharingSuffix(kinds) { return "● Phone internet on this Mac · \(x)" }
        if s.state?.state == "degraded" { return "◐ Lanloom needs attention" }
        if s.state?.state == "running" { return "● Sharing phone internet" }
        return "◐ Starting…"
    }

    /// Why nothing is shared although the Mac is online (nil: sharing runs). Says the same as the sharing submenu.
    private func sharingSuffix(_ kinds: Set<String>) -> String? {
        if model.sharingBusy { return (model.sharingPending?.on ?? true) ? "sharing turning on…" : "sharing turning off…" }
        if kinds.contains("sharing_starting") { return "starting sharing…" }
        if kinds.contains("sharing_no_ports") { return "sharing: no port plugged in" }
        if kinds.contains("sharing_paused_for_wifi") { return "hotspot paused (Wi-Fi is the source)" }
        if kinds.contains("sharing_off") { return "sharing off" }
        return nil
    }

    /// "Example Phone · ↓ 23 ↑ 2 Mbps"
    private var phoneLine: String? {
        guard let s, let p = s.phone, !p.holding else { return nil }
        var t = s.phone_name ?? "Phone"
        if let tr = s.traffic { t += " · ↓ \(Fmt.rate(tr.mobile_down_bps)) ↑ \(Fmt.rate(tr.mobile_up_bps))" }
        return t
    }

    /// "Hotspot “Example” · 3 devices · today 1.2 GB", "To UNO Q · 1 device"
    private var hotspotLine: String? {
        guard let s else { return nil }
        var parts: [String] = []
        if s.lan?.bridge_present == true {
            // no access point: only the wired ports are shared, the hotspot's name would be wrong
            let ports = s.lan?.ap_active == false ? (s.sharing_ports ?? []).filter { $0.shared && $0.present && !$0.wifi }.map(\.name) : []
            parts.append(ports.isEmpty ? s.hotspot.map { "Hotspot “\($0.ssid)”" } ?? "Hotspot on" : "To \(ports.joined(separator: ", "))")
            let n = model.onlineDevices
            parts.append(n == 1 ? "1 device" : "\(n) devices")
            if s.airdrop_paused == true { parts.append("AirDrop paused") }
            if s.lid_mode { parts.append("runs with lid closed") }
        }
        if let tr = s.traffic, tr.today_mobile_bytes > 0 { parts.append("today \(Fmt.bytes(tr.today_mobile_bytes))") }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// The power-cut backup, when the setting is on (nil: off, or the headline already says it).
    private var backupLine: String? {
        guard let s, s.settings?.power_cut_backup == true else { return nil }
        if s.backup == "off" {
            guard !s.enabled, let own = Lines.ownSource(s) else { return nil }
            return "⚠︎ Power-cut backup: off while “Share from” is \(own)"
        }
        if s.sharing_on == false && !model.sharingBusy { return "⚠︎ Power-cut backup: switch Internet Sharing on" }
        switch s.backup {
        case "ready": return "Power-cut backup: ready"
        case "not_ready": return "Power-cut backup: waiting for power and Wi-Fi"
        case "sharing": return "Power-cut backup: on until the power is back"
        default: return nil
        }
    }

    /// Faults the user can act on, besides what the headline already says.
    private var problems: [Fault] {
        let shown: Set<String> = ["phone_absent", "phone_no_internet", "phone_tethering_off", "phone_link_holding", "sharing_off", "sharing_starting", "sharing_no_ports", "sharing_paused_for_wifi"]
        return Array((s?.faults ?? []).filter { !shown.contains($0.kind) }.prefix(2))
    }

    var body: some View {
        Text(headline)
        if let l = phoneLine { Text("   " + l) }
        if let l = hotspotLine { Text("   " + l) }
        if let l = backupLine { Text("   " + l) }
        ForEach(problems, id: \.self) { f in Text("   ⚠︎ \(f.label)") }
        if model.hooksMissing {
            Button("   ⚠︎ Fix Firewall (Restore Stock pf Ruleset)…") { model.confirmRestorePf() }
        }
        Divider()
        Toggle("Routing", isOn: Binding(get: { s?.enabled ?? false }, set: { model.send(.setEnabled($0)) }))
            .disabled(!model.connected)
        if model.connected {
            SharingMenu(model: model)
        }
        if model.connected, s?.lan?.bridge_present == true || !model.devices.isEmpty {
            DevicesMenu(model: model)
        }
        if model.connected {
            DataMenu(model: model, speed: model.speed)
        }
        Divider()
        if model.connected && s?.hotspot == nil {
            // unreadable: the broker lacks Full Disk Access (new signing certificate, or never granted)
            Button("Hotspot Settings: Allow Access…") { model.grantFullDiskAccess() }
        } else {
            Button("Hotspot Settings…") { open("hotspot") }
                .disabled(!model.connected)
        }
        Button("Settings…") { open("settings") }
            .keyboardShortcut(",")
            .disabled(!model.connected)
        Menu("More") {
            Button("Status…") { open("status") }
            NotificationsMenu(notifier: model.notifier)
            Toggle("Launch at Login", isOn: Binding(get: { model.launchAtLogin }, set: { model.setLaunchAtLogin($0) }))
            Divider()
            Button("Repair Connections") { model.repairAll() }.disabled(!model.connected)
            Button("Open Sharing Settings…") { model.openSharingSettings() }
            Button("Restore Stock pf Ruleset…") { model.confirmRestorePf() }.disabled(!model.connected)
            Menu("Phone Link Engine") {
                Picker("Phone Link Engine", selection: Binding(
                    get: { s?.engine_placement ?? "dataplane" },
                    set: { model.setEngine($0) })) {
                    Text("Separate Process (more isolated)").tag("dataplane")
                    Text("Inside the Router Service").tag("broker")
                }
                .pickerStyle(.inline)
                Text("Switching reconnects the phone for 1–2 seconds.")
            }
            .disabled(!model.connected)
            Divider()
            Button("Close Menu Icon (routing keeps running)") { model.quitKeepRouting() }
        }
        Divider()
        Button("Stop Sharing & Quit") { model.quit() }
            .keyboardShortcut("q")
    }

    private func open(_ id: String) {
        NSApp.activate(ignoringOtherApps: true)
        openWindow(id: id)
    }
}

/// Data & Speed Test ▸ today / this month, live speeds, speed test.
struct DataMenu: View {
    @ObservedObject var model: RouterModel
    @ObservedObject var speed: SpeedTest

    var body: some View {
        Menu("Data & Speed Test") {
            if let t = model.status?.traffic {
                Text("Today: \(Fmt.bytes(t.today_mobile_bytes)) (hotspot devices \(Fmt.bytes(t.today_hotspot_bytes)))")
                Text("This month: \(Fmt.bytes(t.month_mobile_bytes))")
                Text("Now: ↓ \(Fmt.rate(t.mobile_down_bps)) ↑ \(Fmt.rate(t.mobile_up_bps))")
                if model.status?.lan?.bridge_present == true {
                    Text("Hotspot devices now: ↓ \(Fmt.rate(t.hotspot_down_bps)) ↑ \(Fmt.rate(t.hotspot_up_bps))")
                }
                if let p = model.status?.power {
                    let b = p.battery_percent.map { "\($0) %" } ?? "no battery"
                    Text("Battery: \(b)\(p.on_ac ? ", on power" : "")")
                }
                Divider()
            }
            if speed.running {
                Text("Speed test: \(speed.phase)")
            } else {
                Button("Run Speed Test") { model.runSpeedTest() }
            }
            if let r = speed.last {
                Text("Last: \(r.summary) (\(r.date.formatted(.relative(presentation: .named))))")
            }
        }
    }
}

/// Settings: phone, DNS, power, data warning. Validated here and again by the broker; applied live.
struct SettingsWindow: View {
    @ObservedObject var model: RouterModel
    @State private var s = SettingsView(usb_serial: "", hold_grace_secs: 30, dns_upstreams: [], phone_dns_fallback: true,
                                        lid_cutoff_percent: 20, daily_data_warning_mb: 0, wired_ports: [], local_names: [],
                                        pause_airdrop: false, uplink_source: "auto", allow_lan_to_mac: false)
    @State private var newName = ""
    @State private var newIP = ""
    @State private var loaded: SettingsView?
    @State private var dnsText = ""
    @State private var warnOn = false
    @State private var warnGB = 2.0
    @State private var busy = false
    @State private var result: (ok: Bool, text: String)?

    private static let dnsPresets: [(String, String)] = [
        ("Cloudflare + Quad9", "1.1.1.1, 9.9.9.9"), ("Cloudflare", "1.1.1.1, 1.0.0.1"),
        ("Google", "8.8.8.8, 8.8.4.4"), ("Quad9", "9.9.9.9, 149.112.112.112"),
    ]

    private var phones: [UsbPhone] {
        var p = model.status?.phones ?? []
        if !s.usb_serial.isEmpty, !p.contains(where: { $0.serial == s.usb_serial }) {
            p.append(UsbPhone(serial: s.usb_serial, name: "Not connected now", tethering: false))
        }
        return p
    }

    private var dnsList: [String] {
        dnsText.split(whereSeparator: { $0 == "," || $0 == " " }).map(String.init).filter { !$0.isEmpty }
    }

    private var problem: String? {
        for d in dnsList where !Self.isIPv4(d) { return "“\(d)” is not an IPv4 address." }
        if dnsList.count > 4 { return "At most 4 DNS servers." }
        if dnsList.isEmpty && !s.phone_dns_fallback { return "Keep at least one DNS server, or use the phone's DNS." }
        for n in s.local_names where !Self.isLabel(n.name) || !Self.isIPv4(n.ip) {
            return "Local name “\(n.name)”: use lowercase letters, digits and hyphens, and an IPv4 address."
        }
        return nil
    }

    private var edited: SettingsView {
        var e = s
        e.dns_upstreams = dnsList
        e.daily_data_warning_mb = warnOn ? Int((warnGB * 1000).rounded()) : 0
        return e
    }

    static func isLabel(_ s: String) -> Bool {
        !s.isEmpty && s.count <= 63 && !s.hasPrefix("-") && !s.hasSuffix("-")
            && s.unicodeScalars.allSatisfy { ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "-" }
    }

    private var ports: [EthernetPort] { model.status?.ethernet_ports ?? [] }

    private func ownNetwork(_ p: EthernetPort) -> Binding<Bool> {
        Binding(
            get: { s.wired_ports.contains { $0.ifname == p.ifname } },
            set: { on in
                s.wired_ports.removeAll { $0.ifname == p.ifname }
                if on { s.wired_ports.append(WiredPortSetting(ifname: p.ifname, service_name: p.service)) }
            })
    }

    static func isIPv4(_ s: String) -> Bool {
        let p = s.split(separator: ".")
        return p.count == 4 && p.allSatisfy { Int($0).map { (0...255).contains($0) } ?? false }
    }

    var body: some View {
        Form {
            Section("Phone") {
                Picker("Phone to use", selection: $s.usb_serial) {
                    Text("Automatic (the phone with USB tethering on)").tag("")
                    ForEach(phones, id: \.serial) { p in
                        Text("\(p.name) · \(p.serial)\(p.tethering ? "" : " · tethering off")").tag(p.serial)
                    }
                }
                Stepper("Keep the connection through a USB blink for \(s.hold_grace_secs) s",
                        value: $s.hold_grace_secs, in: 5...300, step: 5)
            }
            Section {
                Picker("Preset", selection: $dnsText) {
                    ForEach(Self.dnsPresets, id: \.1) { Text($0.0).tag($0.1) }
                    if !Self.dnsPresets.contains(where: { $0.1 == dnsText }) { Text("Custom").tag(dnsText) }
                }
                TextField("DNS servers", text: $dnsText, prompt: Text("e.g. 1.1.1.1, 9.9.9.9"))
                Toggle("Also use the phone's own DNS if these fail", isOn: $s.phone_dns_fallback)
            } header: { Text("DNS") } footer: {
                Text("Used by the Mac and every hotspot device. Changes apply at once without reconnecting.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                if ports.isEmpty { Text("No wired Ethernet ports found.").foregroundStyle(.secondary) }
                ForEach(ports, id: \.ifname) { p in
                    VStack(alignment: .leading, spacing: 2) {
                        Toggle("\(p.service) (\(p.ifname))", isOn: ownNetwork(p))
                            .disabled(p.shared)
                        Text(portNote(p)).font(.caption).foregroundStyle(.secondary)
                    }
                }
            } header: { Text("Wired ports") } footer: {
                Text("Ports you select in System Settings › Sharing › Internet Sharing need nothing here: any number of devices behind them (e.g. on a switch) get addresses automatically. Switch a port on here only if its devices use fixed addresses (e.g. a server): Lanloom then bridges it and shares the internet with its own subnet. A port with a router behind it can only bring the internet in.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                ForEach(s.local_names) { n in
                    HStack {
                        Text("\(n.name).lan")
                        Spacer()
                        Text(n.ip).foregroundStyle(.secondary)
                        Button { s.local_names.removeAll { $0 == n } } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.borderless)
                    }
                }
                HStack {
                    TextField("name", text: $newName).frame(width: 120)
                    Text(".lan").foregroundStyle(.secondary)
                    TextField("192.168.2.50", text: $newIP)
                    Button("Add") {
                        s.local_names.append(LocalNameSetting(name: newName.lowercased(), ip: newIP))
                        newName = ""; newIP = ""
                    }
                    .disabled(!Self.isLabel(newName.lowercased()) || !Self.isIPv4(newIP))
                }
            } header: { Text("Local names") } footer: {
                Text("Every device is already reachable as its-name.lan. Add names here for devices with fixed addresses or to override one.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Turn the hotspot off when there is no internet to share", isOn: $s.stop_without_source)
            } header: { Text("Hotspot without internet") } footer: {
                Text("Off: with Routing on the hotspot always stays on, so its devices can still reach each other. On: a minute after both the phone and the cable to a router are gone, the hotspot goes off and this Mac can use its own Wi-Fi again. It comes back by itself as soon as one of them is there. While it waits, the Mac stays awake: on power without limit, on battery for 10 minutes. It returns to your router's Wi-Fi only if Auto-Join is on for it (System Settings › Wi-Fi). A phone that is plugged in but has no signal does not count as gone. With “Share from” set to this Mac's Wi-Fi it does nothing.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Pause AirDrop while the hotspot is on", isOn: $s.pause_airdrop)
            } header: { Text("Hotspot speed") } footer: {
                Text("AirDrop shares the Wi-Fi radio with the hotspot and keeps pulling it away from the hotspot's channel. While the hotspot is on, Lanloom switches it off; AirDrop, Handoff, Universal Control and Sidecar come back as soon as the hotspot or routing stops.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Hotspot devices may connect to this Mac", isOn: $s.allow_lan_to_mac)
            } header: { Text("Privacy") } footer: {
                Text("Off: devices on the hotspot get the internet, DNS and .lan names, but cannot reach this Mac's File Sharing, Screen Sharing or AirPlay. Devices on wired ports (e.g. a server) always can.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Keep this Mac online through the phone when Routing is off", isOn: $s.keep_mac_online)
            } header: { Text("This Mac") } footer: {
                Text("On: switching Routing off only stops sharing; this Mac keeps its internet from the phone.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Keep running with the lid closed", isOn: $s.auto_lid)
                Picker("On battery, sleep after no hotspot devices for", selection: $s.idle_sleep_minutes) {
                    Text("10 minutes").tag(10)
                    Text("30 minutes").tag(30)
                    Text("1 hour").tag(60)
                    Text("2 hours").tag(120)
                    Text("4 hours").tag(240)
                    Text("Never").tag(0)
                }
                Stepper("Always sleep at \(s.lid_cutoff_percent) % battery", value: $s.lid_cutoff_percent, in: 20...80, step: 5)
            } header: { Text("Lid closed and sleep") } footer: {
                Text("Automatic: while devices use the hotspot, the Mac keeps running, also with the lid closed. On power it keeps running as long as sharing is on. On battery it goes to sleep once no device has used the hotspot for the time above, at the battery level above, or when it gets too hot. Devices on wired ports don't keep a battery-powered Mac awake.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Toggle("Share the phone's internet in a power cut", isOn: $s.power_cut_backup)
            } header: { Text("Power-cut backup") } footer: {
                Text("For a Mac that is normally on power and on your router's Wi-Fi, with Routing off. When both go at once, Lanloom switches the hotspot on as soon as a phone with USB tethering is plugged in, and off again 3 minutes after the power is back. It keeps running down to the battery level above. To notice a power cut, the Mac doesn't sleep while it is on power and on Wi-Fi\(s.auto_lid ? "" : " (with the lid open; for a closed lid, switch on “Keep running with the lid closed”)"). Internet Sharing must be on, and your router's Wi-Fi needs Auto-Join (System Settings › Wi-Fi) so that the Mac is back on it for the next cut. Switching Routing off ends it for that power cut.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section("Mobile data") {
                Toggle("Warn me when today's data passes", isOn: $warnOn)
                if warnOn {
                    Stepper(String(format: "%.1f GB a day", warnGB), value: $warnGB, in: 0.5...100, step: 0.5)
                }
            }
            if let p = problem { Label(p, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
            if let r = result {
                Label(r.text, systemImage: r.ok ? "checkmark.circle" : "exclamationmark.triangle")
                    .foregroundStyle(r.ok ? Color.green : Color.orange)
            }
            HStack {
                Button("Revert") { load(force: true) }.disabled(busy || edited == loaded)
                Spacer()
                if busy { ProgressView().controlSize(.small) }
                Button("Save") { save() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(busy || problem != nil || edited == loaded)
            }
        }
        .formStyle(.grouped)
        .frame(width: 480)
        .onAppear { load(force: true) }
        .onChange(of: model.status?.settings) { _ in load(force: false) }
    }

    private func portNote(_ p: EthernetPort) -> String {
        if p.shared { return "Shared by Internet Sharing — its devices get addresses automatically." }
        var t = p.hardware
        if !p.present { t += " · not plugged in" } else if let a = p.address { t += " · \(a)" } else { t += " · no address" }
        return t
    }

    private func load(force: Bool) {
        guard let c = model.status?.settings, force || loaded == nil || edited == loaded else { return }
        s = c
        dnsText = c.dns_upstreams.joined(separator: ", ")
        warnOn = c.daily_data_warning_mb > 0
        warnGB = c.daily_data_warning_mb > 0 ? Double(c.daily_data_warning_mb) / 1000 : 2.0
        loaded = c
        if force { result = nil }
    }

    private func save() {
        busy = true
        result = nil
        let e = edited
        model.send(.setSettings(e)) { err in
            busy = false
            if let err { result = (false, err) } else { result = (true, "Saved."); loaded = e; s = e }
        }
    }
}

/// Name, password, channel, security of the Mac's Wi-Fi hotspot, applied by the broker (restarts Sharing once).
struct HotspotSettingsView: View {
    @ObservedObject var model: RouterModel
    @State private var ssid = ""
    @State private var password = ""
    @State private var showPassword = false
    @State private var channel = 11
    @State private var security = "WPA2/WPA3 Personal"
    @State private var loadedFrom: HotspotView?
    @State private var busy = false
    @State private var result: (ok: Bool, text: String)?

    private var current: HotspotView? { model.status?.hotspot }
    private var ssidProblem: String? { HotspotRules.ssidProblem(ssid) }
    private var passwordProblem: String? { HotspotRules.passwordProblem(password) }
    private var changed: Bool {
        guard let c = loadedFrom else { return false }
        return ssid != c.ssid || channel != c.channel || security != c.security || !password.isEmpty
    }
    private var channels: [Int] {
        var c = HotspotRules.channels
        if let cur = current?.channel, cur != 0, !c.contains(cur) { c.append(cur) }
        return c.sorted()
    }
    private var securities: [String] {
        var s = HotspotRules.security
        if let cur = current?.security, !cur.isEmpty, !s.contains(cur) { s.append(cur) }
        return s
    }

    var body: some View {
        Form {
            Section {
                TextField("Network name", text: $ssid)
                if let p = ssidProblem { Text(p).font(.caption).foregroundStyle(.red) }
                HStack {
                    if showPassword {
                        TextField("New password", text: $password, prompt: Text("Leave empty to keep the current one"))
                    } else {
                        SecureField("New password", text: $password, prompt: Text("Leave empty to keep the current one"))
                    }
                    Button { showPassword.toggle() } label: { Image(systemName: showPassword ? "eye.slash" : "eye") }
                        .buttonStyle(.borderless)
                        .help(showPassword ? "Hide password" : "Show password")
                }
                if let p = passwordProblem { Text(p).font(.caption).foregroundStyle(.red) }
                Picker("Channel", selection: $channel) {
                    ForEach(channels, id: \.self) { c in Text(c <= 14 ? "\(c) (2.4 GHz)" : "\(c) (5 GHz)").tag(c) }
                }
                Picker("Security", selection: $security) {
                    ForEach(securities, id: \.self) { Text($0).tag($0) }
                }
            } footer: {
                Text((current?.sharing_on ?? false)
                     ? "Applying restarts the hotspot once; connected devices reconnect by themselves within about 10 seconds (with a new name or password they need it entered once)."
                     : "Internet Sharing is off: the settings are saved and used the next time it is switched on.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            if let r = result {
                Label(r.text, systemImage: r.ok ? "checkmark.circle" : "exclamationmark.triangle")
                    .foregroundStyle(r.ok ? Color.green : Color.orange)
            }
            HStack {
                Button("Revert") { load(force: true) }.disabled(busy || !changed)
                Spacer()
                if busy { ProgressView().controlSize(.small) }
                Button("Apply") { apply() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(busy || !changed || ssidProblem != nil || passwordProblem != nil)
            }
        }
        .formStyle(.grouped)
        .frame(width: 440)
        .onAppear { load(force: true) }
        .onChange(of: current) { _ in load(force: false) }
    }

    /// Fill the form from the broker's view (only when the user has not started editing).
    private func load(force: Bool) {
        guard let c = current, force || !changed else { return }
        ssid = c.ssid; channel = c.channel; security = c.security.isEmpty ? HotspotRules.security[0] : c.security
        password = ""; loadedFrom = c
        if force { result = nil }
    }

    private func apply() {
        busy = true
        result = nil
        let pw = password.isEmpty ? nil : password
        model.send(.setHotspot(ssid: ssid, channel: channel, security: security, password: pw)) { err in
            busy = false
            if let err {
                result = (false, err)
            } else {
                result = (true, "Saved. The hotspot is now “\(ssid)”.")
                password = ""
                loadedFrom = HotspotView(ssid: ssid, channel: channel, security: security, sharing_on: current?.sharing_on ?? false)
            }
        }
    }
}

/// Recent speed tests in the Status window (observes the results directly so it refreshes when one finishes).
struct SpeedHistorySection: View {
    @ObservedObject var speed: SpeedTest

    var body: some View {
        if !speed.history.isEmpty {
            Section("Speed tests") {
                ForEach(speed.history.prefix(8)) { r in
                    LabeledContent(r.date.formatted(date: .omitted, time: .shortened),
                                   value: "\(r.summary) · \(r.via == "phone" ? "phone" : "other") · \(r.engine == "broker" ? "in service" : "separate")")
                }
            }
        }
    }
}

/// Notifications ▸ per-kind switches + a test.
struct NotificationsMenu: View {
    @ObservedObject var notifier: Notifier

    var body: some View {
        Menu("Notifications") {
            ForEach(Notifier.kinds, id: \.key) { k in
                Toggle(k.label, isOn: Binding(get: { notifier.enabled(k.key) }, set: { notifier.setEnabled(k.key, $0) }))
            }
            Divider()
            Button("Send Test Notification") { notifier.sendTest() }
            if notifier.permission != "allowed" && notifier.permission != "unknown" {
                Text("Notifications: \(notifier.permission)")
            }
        }
    }
}

/// "Devices (3)" → one submenu per device: block / allow internet, rename, copy IP.
/// Internet Sharing in the menu: on/off, where the internet comes from, and the ports it is shared to.
struct SharingMenu: View {
    @ObservedObject var model: RouterModel

    private var ports: [SharingPort] { model.status?.sharing_ports ?? [] }
    private var on: Bool {
        model.sharingPending?.on ?? model.status?.sharing_on ?? model.status?.hotspot?.sharing_on
            ?? (model.status?.lan?.bridge_present ?? false)
    }
    private var selected: [String] { model.sharingPending?.ports ?? ports.filter(\.shared).map(\.ifname) }
    /// On/Off as switched, and whether it actually runs: never "On" while nothing is shared.
    private var stateLabel: String {
        if model.sharingBusy { return on ? "turning on…" : "turning off…" }
        guard on else { return "Off" }
        if model.status?.enabled == false { return "On · starts with Routing" }
        if model.status?.waiting_for_source == true { return "On · waiting for internet to share" }
        let kinds = Set((model.status?.faults ?? []).map(\.kind))
        if kinds.contains("sharing_no_ports") { return "On · no port plugged in" }
        if kinds.contains("sharing_paused_for_wifi") { return "On · paused (Wi-Fi is the source)" }
        if kinds.contains("sharing_starting") || kinds.contains("sharing_off") { return "On · starting…" }
        return "On"
    }
    private var source: String { model.status?.settings?.uplink_source ?? "auto" }
    /// The Mac's Wi-Fi carries the internet (chosen, or in use now): ticking it as a hotspot would cut it.
    private var wifiIsSource: Bool { source == "wifi" || model.status?.active_source == "wifi" }

    /// Two ports can have the same name (a phone seen on several): then with the interface.
    private func portLabel(_ p: SharingPort) -> String {
        let twin = ports.contains { $0.name == p.name && $0.ifname != p.ifname }
        return p.name + (twin ? " (\(p.ifname))" : "") + (p.present ? "" : " (unplugged)")
    }

    private func portToggle(_ p: SharingPort) -> some View {
        Toggle(portLabel(p), isOn: Binding(get: { selected.contains(p.ifname) }, set: { v in
            var next = selected.filter { $0 != p.ifname }
            if v { next.append(p.ifname) }
            if next.isEmpty {
                model.setSharing(on: false, ports: [])
            } else {
                model.setSharing(on: true, ports: next)
            }
        }))
        // the Mac's Wi-Fi can't be the internet source and the hotspot at once
        .disabled(model.sharingBusy || (p.wifi && wifiIsSource))
    }

    private func sourceLabel(_ key: String, _ title: String) -> String {
        let active = model.status?.active_source == key && source == "auto" ? " (in use)" : ""
        return (source == key ? "✓ " : "    ") + title + active
    }

    var body: some View {
        Menu("Internet Sharing: \(stateLabel)") {
            Toggle("Internet Sharing", isOn: Binding(get: { on }, set: { v in
                // switching on with nothing selected shares to Wi-Fi (the hotspot)
                let fallback = ports.filter { $0.wifi && $0.present }.map(\.ifname)
                model.setSharing(on: v, ports: v ? (selected.isEmpty ? fallback : selected) : selected)
            }))
            .disabled(model.sharingBusy)
            if model.sharingBusy { Text("Applying… Internet Sharing restarts (10–30 s)") }
            Divider()
            Text("Share from")
            Button(sourceLabel("auto", "Automatic (phone, else Ethernet, else Wi-Fi)")) { model.setSource("auto") }
            Button(sourceLabel("phone", "Phone (USB tethering)")) { model.setSource("phone") }
            Button(sourceLabel("ethernet", "Ethernet (cable to a router)")) { model.setSource("ethernet") }
            Button(sourceLabel("wifi", "This Mac's Wi-Fi")) { model.setSource("wifi") }
            if let a = model.status?.active_source {
                Text("Now from: \(["wifi": "Wi-Fi", "ethernet": "Ethernet"][a] ?? "the phone")")
            }
            Divider()
            Text("To devices using")
            if ports.isEmpty { Text("No ports found") }
            ForEach(ports.filter { $0.present || $0.shared }) { portToggle($0) }
            let unplugged = ports.filter { !$0.present && !$0.shared }
            if !unplugged.isEmpty {
                Menu("Not plugged in (\(unplugged.count))") { ForEach(unplugged) { portToggle($0) } }
            }
            if wifiIsSource { Text("Wi-Fi hotspot unavailable: Wi-Fi is the internet source") }
        }
    }
}

struct DevicesMenu: View {
    @ObservedObject var model: RouterModel

    /// Locally administered = the phone's per-network private (random) Wi-Fi address.
    static func isPrivate(_ mac: String) -> Bool {
        guard let first = UInt8(mac.prefix(2), radix: 16) else { return false }
        return first & 0x02 != 0
    }

    var body: some View {
        Menu("Devices on Hotspot (\(model.onlineDevices))") {
            if model.devices.isEmpty {
                Text("No devices connected")
            }
            ForEach(model.devices) { d in
                Menu(d.title) {
                    Text(d.wired ? "Wired · \(d.lastSeen)" : "Wi-Fi · \(d.lastSeen)")
                    Text("Name sent by the device: \(d.announced_name.map { "“\($0)”" } ?? "none")")
                    Text("MAC \(d.mac)\(Self.isPrivate(d.mac) ? " (private address)" : "")")
                    Divider()
                    if d.blocked {
                        Button("Allow Internet") { model.setBlocked(d, false) }
                    } else {
                        Button("Block Internet") { model.setBlocked(d, true) }
                    }
                    Button("Rename…") { model.rename(d) }
                    if let ip = d.ip { Button("Copy IP Address (\(ip))") { model.copy(ip) } }
                }
            }
        }
    }
}

struct StatusView: View {
    @ObservedObject var model: RouterModel

    var body: some View {
        let s = model.status
        let l = Lines(s: s)
        Form {
            Section("Router") {
                LabeledContent("Broker", value: model.connected ? "connected" : "offline")
                LabeledContent("State", value: s?.title ?? "—")
                LabeledContent("Routing", value: (s?.enabled ?? false) ? "on" : "off")
                LabeledContent("Lease", value: (s?.lease_held ?? false) ? "held by this app" : "—")
            }
            Section("Links") {
                Text(l.phone)
                if let p = s?.phone, !p.holding {
                    LabeledContent("Interface", value: p.ifname)
                }
                Text(l.uplink)
                Text(l.lan)
                ForEach(l.wired, id: \.self) { Text($0) }
                LabeledContent("Data-plane restarts", value: "\(s?.dataplane_restarts ?? 0)")
            }
            if let devices = s?.devices, !devices.isEmpty {
                Section("Devices") {
                    ForEach(devices) { d in
                        LabeledContent(d.name, value: "\(d.ip ?? "—") · \(d.blocked ? "blocked" : d.lastSeen)")
                    }
                }
            }
            if let t = s?.traffic {
                Section("Data used (mobile data through the phone)") {
                    LabeledContent("Speed now", value: "↓ \(Fmt.rate(t.mobile_down_bps))  ↑ \(Fmt.rate(t.mobile_up_bps))")
                    LabeledContent("Today", value: "\(Fmt.bytes(t.today_mobile_bytes)) (hotspot devices \(Fmt.bytes(t.today_hotspot_bytes)))")
                    LabeledContent("This month", value: Fmt.bytes(t.month_mobile_bytes))
                    ForEach(t.days.dropFirst(), id: \.self) { d in
                        LabeledContent(Fmt.day(d.date), value: "\(Fmt.bytes(d.mobile_bytes)) (hotspot \(Fmt.bytes(d.hotspot_bytes)))")
                    }
                }
            }
            SpeedHistorySection(speed: model.speed)
            Section("Power") {
                if let b = l.battery { Text(b) }
                LabeledContent("Lid-closed mode", value: (s?.lid_mode ?? false) ? "on" : "off")
                LabeledContent("Power-cut backup", value: l.backup)
                LabeledContent("AirDrop", value: (s?.airdrop_paused ?? false) ? "paused while the hotspot is on" : "on")
            }
            Section("Background") {
                LabeledContent("Broker daemon", value: model.daemonStatus)
                LabeledContent("Launch at Login", value: model.launchAtLogin ? "on" : "off")
            }
            if let faults = s?.faults, !faults.isEmpty {
                Section("Faults") {
                    ForEach(faults, id: \.self) { Text($0.label) }
                }
            }
            if let e = model.lastError {
                Section("Last error") { Text(e).foregroundStyle(.secondary) }
            }
        }
        .formStyle(.grouped)
        .frame(width: 420)
    }
}
