// Shows the broker's notices as macOS notifications. The broker decides *what* is worth telling (debounced, tested
// in Rust); this only displays new ones, honours the per-kind switches, and never replays old notices after the app
// restarts (it remembers the last id shown; ids are wall-clock based).
import Foundation
import UserNotifications

struct Notice: Decodable, Hashable {
    let id: UInt64
    let kind: String
    let title: String
    let body: String
}

@MainActor
final class Notifier: NSObject, ObservableObject, UNUserNotificationCenterDelegate {
    /// Kinds the user can switch off (menu › Notifications), with their menu labels.
    static let kinds: [(key: String, label: String)] = [
        ("phone", "Phone Disconnected / Connected"),
        ("internet", "Phone Without Internet / Back"),
        ("tethering", "USB Tethering Off"),
        ("hotspot", "Hotspot Off / Back"),
        ("devices", "Devices Connecting / Leaving"),
        ("new_device", "First-Time Devices"),
        ("lid", "Lid-Closed Mode Turned Off"),
        ("data", "Daily Data Warning"),
        ("power_cut", "Power Cuts (Backup)"),
    ]

    static func group(of kind: String) -> String {
        switch kind {
        case "phone_disconnected", "phone_connected", "phone_in_use": return "phone"
        case "phone_no_internet", "phone_internet_back": return "internet"
        case "tethering_off": return "tethering"
        case "hotspot_down", "hotspot_up", "wired_port": return "hotspot"
        case "new_device": return "new_device"
        case "device_joined", "device_left": return "devices"
        case "lid_reverted": return "lid"
        case "data_warning": return "data"
        default: return kind
        }
    }

    @Published var permission: String = "unknown"
    private let defaults = UserDefaults.standard
    private var lastShown: UInt64 {
        get { UInt64(defaults.string(forKey: "notices.lastShown") ?? "") ?? 0 }
        set { defaults.set(String(newValue), forKey: "notices.lastShown") }
    }
    /// Only the app has a notification center (not `swift run`, not the tests).
    private var center: UNUserNotificationCenter? {
        Bundle.main.bundleURL.pathExtension == "app" ? UNUserNotificationCenter.current() : nil
    }

    override init() {
        super.init()
        center?.delegate = self
        // First launch ever: start from "now" so nothing old is replayed.
        if lastShown == 0 { lastShown = UInt64(Date().timeIntervalSince1970 * 1000) * 1000 }
        center?.requestAuthorization(options: [.alert, .sound]) { granted, _ in
            Task { @MainActor in self.permission = granted ? "allowed" : "denied in System Settings › Notifications" }
        }
    }

    func enabled(_ group: String) -> Bool { !defaults.bool(forKey: "notices.off.\(group)") }
    func setEnabled(_ group: String, _ on: Bool) {
        defaults.set(!on, forKey: "notices.off.\(group)")
        objectWillChange.send()
    }

    /// Called with every status: post the notices newer than the last one shown.
    func handle(_ notices: [Notice]) {
        let fresh = notices.filter { $0.id > lastShown }.sorted { $0.id < $1.id }
        guard let newest = fresh.last?.id else { return }
        lastShown = newest
        // Never flood: at most the 3 newest of a burst.
        for n in fresh.suffix(3) where enabled(Self.group(of: n.kind)) {
            post(id: "lanloom.\(n.id)", title: n.title, body: n.body)
        }
    }

    /// Direct notification from the app itself (speed test results).
    func postNow(title: String, body: String) {
        post(id: "lanloom.app.\(Date().timeIntervalSince1970)", title: title, body: body)
    }

    func sendTest() {
        post(id: "lanloom.test.\(Date().timeIntervalSince1970)", title: "Lanloom notifications work",
             body: "You will be told when the phone disconnects, the hotspot goes off or a new device joins.")
    }

    private func post(id: String, title: String, body: String) {
        guard let center, permission == "allowed" || permission == "unknown" else {
            Self.scriptNotification(title: title, body: body)
            return
        }
        let c = UNMutableNotificationContent()
        c.title = title
        c.body = body
        c.sound = .default
        center.add(UNNotificationRequest(identifier: id, content: c, trigger: nil)) { err in
            guard let err else { return }
            Task { @MainActor in
                self.permission = "error: \(err.localizedDescription)"
                Self.scriptNotification(title: title, body: body) // never lose a notice
            }
        }
    }

    /// Fallback when macOS refuses UserNotifications for this build (e.g. permission denied): an AppleScript
    /// notification always shows (attributed to Script Editor).
    static func scriptNotification(title: String, body: String) {
        func q(_ s: String) -> String {
            "\"" + s.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"") + "\""
        }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        p.arguments = ["-e", "display notification \(q(body)) with title \(q(title))"]
        try? p.run()
    }

    // Show banners even while the menu is open.
    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                            withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void) {
        completionHandler([.banner, .sound])
    }
}
