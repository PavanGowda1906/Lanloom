// Mirrors router-core::ipc (length-prefixed JSON, closed enums). Keep in sync with crates/router-core/src/ipc.rs.
import Foundation

enum Request {
    case hello
    case acquireLease
    case heartbeat
    case releaseLease
    case setEnabled(Bool)
    case setLidMode(Bool)
    case repair(String) // lan | firewall | carrier | phone_link | all
    case restoreStockFirewall(confirmed: Bool)
    case setDeviceBlocked(mac: String, blocked: Bool)
    case setDeviceName(mac: String, name: String?)
    case setHotspot(ssid: String, channel: Int, security: String, password: String?)
    case setEnginePlacement(String) // "dataplane" | "broker"
    case setSettings(SettingsView)
    case setSharing(enabled: Bool, ports: [String])
    case getStatus
    case subscribe

    var json: [String: Any] {
        switch self {
        case .hello: return ["op": "hello", "version": 1]
        case .acquireLease: return ["op": "acquire_lease"]
        case .heartbeat: return ["op": "heartbeat"]
        case .releaseLease: return ["op": "release_lease"]
        case .setEnabled(let on): return ["op": "set_enabled", "enabled": on]
        case .setLidMode(let on): return ["op": "set_lid_mode", "enabled": on]
        case .repair(let a): return ["op": "repair", "action": a]
        case .restoreStockFirewall(let c): return ["op": "restore_stock_firewall", "confirmed": c]
        case .setDeviceBlocked(let mac, let b): return ["op": "set_device_blocked", "mac": mac, "blocked": b]
        case .setEnginePlacement(let p): return ["op": "set_engine_placement", "placement": p]
        case .setSettings(let s):
            return ["op": "set_settings", "settings": [
                "usb_serial": s.usb_serial, "hold_grace_secs": s.hold_grace_secs, "dns_upstreams": s.dns_upstreams,
                "phone_dns_fallback": s.phone_dns_fallback, "lid_cutoff_percent": s.lid_cutoff_percent,
                "daily_data_warning_mb": s.daily_data_warning_mb,
                "wired_ports": s.wired_ports.map { ["ifname": $0.ifname, "service_name": $0.service_name] },
                "local_names": s.local_names.map { ["name": $0.name, "ip": $0.ip] },
                "pause_airdrop": s.pause_airdrop,
                "uplink_source": s.uplink_source,
                "allow_lan_to_mac": s.allow_lan_to_mac,
                "keep_mac_online": s.keep_mac_online,
                "auto_lid": s.auto_lid,
                "idle_sleep_minutes": s.idle_sleep_minutes,
                "power_cut_backup": s.power_cut_backup,
                "stop_without_source": s.stop_without_source,
            ] as [String: Any]]
        case .setSharing(let on, let ports): return ["op": "set_sharing", "enabled": on, "ports": ports]
        case .setHotspot(let ssid, let channel, let security, let password):
            var j: [String: Any] = ["op": "set_hotspot", "ssid": ssid, "channel": channel, "security": security]
            j["password"] = password ?? NSNull()
            return j
        case .setDeviceName(let mac, let name):
            if let name { return ["op": "set_device_name", "mac": mac, "name": name] }
            return ["op": "set_device_name", "mac": mac, "name": NSNull()]
        case .getStatus: return ["op": "get_status"]
        case .subscribe: return ["op": "subscribe"]
        }
    }

    func frame() -> Data? {
        guard let body = try? JSONSerialization.data(withJSONObject: json) else { return nil }
        var len = UInt32(body.count).littleEndian
        var d = Data(bytes: &len, count: 4)
        d.append(body)
        return d
    }
}

struct Fault: Decodable, Hashable {
    let kind: String
    let detail: String?

    enum CodingKeys: String, CodingKey { case kind, detail }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(String.self, forKey: .kind)
        if let s = try? c.decode(String.self, forKey: .detail) {
            detail = s
        } else if let n = try? c.decode(Int.self, forKey: .detail) {
            detail = String(n)
        } else {
            detail = nil
        }
    }

    /// "AndroidTether (pid 526)" → "AndroidTether" (the name a person knows the app by).
    static func holderName(_ detail: String?) -> String {
        guard let d = detail, !d.isEmpty else { return "the other tethering app" }
        if let r = d.range(of: " (") { return String(d[..<r.lowerBound]) }
        return d
    }

    var label: String {
        switch kind {
        case "phone_absent": return "Phone not connected"
        case "phone_tethering_off": return "Turn on USB tethering on the phone"
        case "phone_link_holding": return "Phone link blinking (recovering)"
        case "phone_no_internet": return "The phone has no internet: check its signal, mobile data and balance"
        case "phone_link_error": return "Phone link: \(detail ?? "error")"
        case "phone_in_use": return "Quit \(Fault.holderName(detail)): it holds the phone's USB tethering"
        case "carrier_missing": return "TetherSource missing or disabled"
        case "sharing_off": return "Internet Sharing is off"
        case "sharing_needs_reselect": return "Pointing Internet Sharing at TetherSource…"
        case "sharing_starting": return "Internet Sharing is switched on but not running: restarting it"
        case "sharing_no_ports": return "Internet Sharing: none of its ports is plugged in"
        case "sharing_paused_for_wifi": return "Wi-Fi hotspot paused: the Mac's internet comes over Wi-Fi"
        case "member_missing": return "\(detail ?? "wired port") not in the bridge"
        case "alias_missing": return "LAN alias missing"
        case "dns_port_busy": return "DNS port busy (pid \(detail ?? "?"))"
        case "firewall_tampered": return "Firewall anchor was removed (re-applying)"
        case "firewall_hooks_missing": return "pf hooks missing — LAN blocked until stock pf is restored"
        case "battery_cutoff": return "Lid mode reverted: low battery"
        case "thermal_revert": return "Lid mode reverted: thermal"
        case "vpn_active": return "A VPN is on: this Mac's own traffic uses it"
        case "no_wifi_uplink": return "Share from Wi-Fi: this Mac is not on a Wi-Fi network"
        case "no_ethernet_uplink": return "Share from Ethernet: no cable to a router is plugged in"
        case "backend_error": return detail ?? "Internal error"
        default: return detail.map { "\(kind): \($0)" } ?? kind
        }
    }
}

struct RouterStateWire: Decodable, Hashable {
    let state: String
    let faults: [Fault]?
}

struct PhoneStatus: Decodable, Hashable {
    let ifname: String
    let addr: String
    let gateway: String
    let holding: Bool
}

struct PowerView: Decodable, Hashable {
    let battery_percent: Int?
    let on_ac: Bool
    let thermal_critical: Bool
    let cutoff_percent: Int
}

struct WiredView: Decodable, Hashable {
    let ifname: String
    let bridged: Bool
    let present: Bool?
}

struct DeviceView: Decodable, Hashable, Identifiable {
    let mac: String
    let name: String
    let announced_name: String?
    let custom_name: Bool
    let ip: String?
    let online: Bool
    var idle_secs: UInt32
    let wired: Bool
    let blocked: Bool
    var id: String { mac }

    var title: String {
        var t = name
        if let ip { t += " · \(ip)" }
        if blocked { t += " · blocked" } else if !online { t += " · away" }
        return t
    }

    var lastSeen: String {
        if !online { return "left the hotspot" }
        if idle_secs < 60 { return "active now" }
        return "active \(idle_secs / 60) min ago"
    }
}

struct DayView: Decodable, Hashable {
    let date: String
    let mobile_bytes: UInt64
    let hotspot_bytes: UInt64
}

struct TrafficView: Decodable, Hashable {
    let mobile_down_bps: UInt64
    let mobile_up_bps: UInt64
    let hotspot_down_bps: UInt64
    let hotspot_up_bps: UInt64
    let today_mobile_bytes: UInt64
    let today_hotspot_bytes: UInt64
    let month_mobile_bytes: UInt64
    let days: [DayView]
}

enum Fmt {
    static func rate(_ bps: UInt64) -> String {
        let v = Double(bps)
        if v >= 1_000_000 { return String(format: v >= 100_000_000 ? "%.0f Mbps" : "%.1f Mbps", v / 1_000_000) }
        if v >= 1_000 { return String(format: "%.0f kbps", v / 1_000) }
        return "0 kbps"
    }

    static func bytes(_ b: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: b), countStyle: .file)
    }

    /// "2026-12-08" → "Today" / "Yesterday" / "Mon 7 Dec"
    static func day(_ iso: String) -> String {
        let f = DateFormatter()
        f.dateFormat = "yyyy-MM-dd"
        guard let d = f.date(from: iso) else { return iso }
        let cal = Calendar.current
        if cal.isDateInToday(d) { return "Today" }
        if cal.isDateInYesterday(d) { return "Yesterday" }
        let o = DateFormatter()
        o.setLocalizedDateFormatFromTemplate("EEE d MMM")
        return o.string(from: d)
    }
}

struct WiredPortSetting: Codable, Hashable {
    var ifname: String
    var service_name: String
}

struct LocalNameSetting: Codable, Hashable, Identifiable {
    var name: String
    var ip: String
    var id: String { name + "|" + ip }
}

struct SettingsView: Decodable, Hashable {
    var usb_serial: String
    var hold_grace_secs: Int
    var dns_upstreams: [String]
    var phone_dns_fallback: Bool
    var lid_cutoff_percent: Int
    var daily_data_warning_mb: Int
    var wired_ports: [WiredPortSetting]
    var local_names: [LocalNameSetting]
    var pause_airdrop: Bool
    var uplink_source: String // "auto" | "phone" | "wifi" | "ethernet"
    var allow_lan_to_mac: Bool
    var keep_mac_online: Bool = true
    var auto_lid: Bool = true
    var idle_sleep_minutes: Int = 30
    var power_cut_backup: Bool = false
    var stop_without_source: Bool = false
}

extension SettingsView {
    /// An older broker sends no wired_ports / local_names: decode them as empty instead of failing the whole status.
    init(from decoder: Decoder) throws {
        enum K: String, CodingKey {
            case usb_serial, hold_grace_secs, dns_upstreams, phone_dns_fallback, lid_cutoff_percent, daily_data_warning_mb
            case wired_ports, local_names, pause_airdrop, uplink_source, allow_lan_to_mac
            case keep_mac_online, auto_lid, idle_sleep_minutes, power_cut_backup, stop_without_source
        }
        let c = try decoder.container(keyedBy: K.self)
        self.init(
            usb_serial: try c.decode(String.self, forKey: .usb_serial),
            hold_grace_secs: try c.decode(Int.self, forKey: .hold_grace_secs),
            dns_upstreams: try c.decode([String].self, forKey: .dns_upstreams),
            phone_dns_fallback: try c.decode(Bool.self, forKey: .phone_dns_fallback),
            lid_cutoff_percent: try c.decode(Int.self, forKey: .lid_cutoff_percent),
            daily_data_warning_mb: try c.decode(Int.self, forKey: .daily_data_warning_mb),
            wired_ports: try c.decodeIfPresent([WiredPortSetting].self, forKey: .wired_ports) ?? [],
            local_names: try c.decodeIfPresent([LocalNameSetting].self, forKey: .local_names) ?? [],
            pause_airdrop: try c.decodeIfPresent(Bool.self, forKey: .pause_airdrop) ?? false,
            uplink_source: try c.decodeIfPresent(String.self, forKey: .uplink_source) ?? "auto",
            allow_lan_to_mac: try c.decodeIfPresent(Bool.self, forKey: .allow_lan_to_mac) ?? false,
            keep_mac_online: try c.decodeIfPresent(Bool.self, forKey: .keep_mac_online) ?? true,
            auto_lid: try c.decodeIfPresent(Bool.self, forKey: .auto_lid) ?? true,
            idle_sleep_minutes: try c.decodeIfPresent(Int.self, forKey: .idle_sleep_minutes) ?? 30,
            power_cut_backup: try c.decodeIfPresent(Bool.self, forKey: .power_cut_backup) ?? false,
            stop_without_source: try c.decodeIfPresent(Bool.self, forKey: .stop_without_source) ?? false)
    }
}

/// A port Internet Sharing can share to ("To devices using").
struct SharingPort: Decodable, Hashable, Identifiable {
    let ifname: String
    let name: String
    let wifi: Bool
    let present: Bool
    let shared: Bool
    var id: String { ifname }
}

struct EthernetPort: Decodable, Hashable {
    let ifname: String
    let service: String
    let hardware: String
    let present: Bool
    let ipv4: [IPv4Prefix]?
    let shared: Bool

    /// Rust encodes Option<(Ipv4Addr, u8)> as [ip, prefix] or null.
    struct IPv4Prefix: Decodable, Hashable {
        let text: String
        init(from decoder: Decoder) throws {
            let c = try decoder.singleValueContainer()
            if let s = try? c.decode(String.self) { text = s } else { text = String(try c.decode(Int.self)) }
        }
    }

    var address: String? {
        guard let a = ipv4, a.count == 2 else { return nil }
        return "\(a[0].text)/\(a[1].text)"
    }
}

struct UsbPhone: Decodable, Hashable {
    let serial: String
    let name: String
    let tethering: Bool
}

struct HotspotView: Decodable, Hashable {
    let ssid: String
    let channel: Int
    let security: String
    let sharing_on: Bool
}

/// Same rules as router-core::hotspot (validated again by the broker).
enum HotspotRules {
    static let security = ["WPA2/WPA3 Personal", "WPA3 Personal"]
    static let channels = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 36, 40, 44, 48, 149, 153, 157, 161]

    static func ssidProblem(_ s: String) -> String? {
        if s.isEmpty || s.trimmingCharacters(in: .whitespaces) != s { return "The name can't be empty or start/end with spaces." }
        if s.utf8.count > 32 { return "The name is too long (\(s.utf8.count) bytes; Wi-Fi allows 32)." }
        return nil
    }

    static func passwordProblem(_ p: String) -> String? {
        if p.isEmpty { return nil } // keep the current password
        if p.utf8.count < 8 || p.utf8.count > 63 { return "The password must be 8 to 63 characters." }
        if !p.unicodeScalars.allSatisfy({ $0.value >= 0x20 && $0.value <= 0x7e }) {
            return "Use letters, digits, spaces and standard keyboard symbols only."
        }
        return nil
    }
}

struct LanView: Decodable, Hashable {
    let bridge_present: Bool
    let ap_active: Bool
    let members: [String]
    let wired: [WiredView]
}

struct Status: Decodable, Hashable {
    let state: RouterStateWire?
    let faults: [Fault]
    let enabled: Bool
    let lease_held: Bool
    let lid_mode: Bool
    let phone: PhoneStatus?
    let uplink_installed: Bool
    let firewall_applied: Bool
    let dns_running: Bool
    var seq: UInt64
    // Added fields: optional so an older broker still decodes.
    let power: PowerView?
    let lan: LanView?
    let vpn_active: Bool?
    let dataplane_restarts: UInt32?
    var devices: [DeviceView]?
    let hotspot: HotspotView?
    var traffic: TrafficView?
    var notices: [Notice]?
    let engine_placement: String?
    let settings: SettingsView?
    let phones: [UsbPhone]?
    let ethernet_ports: [EthernetPort]?
    let phone_name: String?
    let airdrop_paused: Bool?
    let active_source: String?
    let sharing_ports: [SharingPort]?
    let sharing_on: Bool?
    let sharing_applying: Bool?
    let sharing_error: String?
    /// Power-cut backup: "off" | "not_ready" | "ready" | "waiting_for_phone" | "sharing"
    let backup: String?
    /// Routing is on, and the hotspot waits for a phone or a cable.
    let waiting_for_source: Bool?

    var title: String {
        switch state?.state ?? "off" {
        case "running": return "Running"
        case "starting": return "Starting…"
        case "degraded": return "Degraded"
        case "stopping": return "Stopping…"
        default: return "Off"
        }
    }
}

extension Status {
    /// Everything the menu and the windows show, as exactly as they show it. Two updates with the same `Shown` look the same.
    struct Shown: Hashable {
        let rest: Status
        let numbers: [String]
    }

    var shown: Shown {
        var rest = self
        rest.seq = 0
        rest.notices = nil
        rest.traffic = nil
        rest.devices = devices?.map { d in
            var d = d
            d.idle_secs = d.online ? d.idle_secs / 60 : 0
            return d
        }
        let numbers = traffic.map { t in
            [t.mobile_down_bps, t.mobile_up_bps, t.hotspot_down_bps, t.hotspot_up_bps].map(Fmt.rate)
                + ([t.today_mobile_bytes, t.today_hotspot_bytes, t.month_mobile_bytes] + t.days.flatMap { [$0.mobile_bytes, $0.hotspot_bytes] }).map(Fmt.bytes)
                + t.days.map(\.date)
        }
        return Shown(rest: rest, numbers: numbers ?? [])
    }
}

/// Which updates are worth a redraw. While a phone is connected the service sends one every 2 s, and each redraw rebuilds
/// the whole menu (~30 ms of CPU, measured), nearly always with nobody looking.
struct RedrawGate {
    /// Speeds and amounts alone, with no window open: this often at most.
    static let numbersEvery: TimeInterval = 10

    enum Verdict: Equatable {
        case now
        /// Only numbers changed: in this many seconds, unless something newer comes first.
        case later(TimeInterval)
        case nothing
    }

    private var drawn: (shown: Status.Shown, traffic: TrafficView?, at: TimeInterval)?

    mutating func judge(_ s: Status, at now: TimeInterval, windowOpen: Bool) -> Verdict {
        let shown = s.shown
        if let d = drawn {
            if shown == d.shown { return .nothing }
            let wait = d.at + Self.numbersEvery - now
            if shown.rest == d.shown.rest, !windowOpen, wait > 0, !Self.jumped(d.traffic, s.traffic) { return .later(wait) }
        }
        drawn = (shown, s.traffic, now)
        return .now
    }

    /// A download started or ended: the menu says so at once.
    private static func jumped(_ a: TrafficView?, _ b: TrafficView?) -> Bool {
        guard let a, let b else { return true }
        return [(a.mobile_down_bps, b.mobile_down_bps), (a.mobile_up_bps, b.mobile_up_bps),
                (a.hotspot_down_bps, b.hotspot_down_bps), (a.hotspot_up_bps, b.hotspot_up_bps)].contains { x, y in
            max(x, y) >= 1_000_000 && max(x, y) / 2 >= min(x, y)
        }
    }
}

enum Response {
    case hello
    case ok
    case status(Status)
    case event(Status)
    case error(code: String, message: String)

    static func decode(_ body: Data) -> Response? {
        guard let obj = try? JSONSerialization.jsonObject(with: body) as? [String: Any],
              let type = obj["type"] as? String else { return nil }
        switch type {
        case "hello": return .hello
        case "ok": return .ok
        case "error": return .error(code: obj["code"] as? String ?? "?", message: obj["message"] as? String ?? "")
        case "status", "event":
            guard let s = try? JSONDecoder().decode(Status.self, from: body) else { return nil }
            return type == "status" ? .status(s) : .event(s)
        default: return nil
        }
    }
}
