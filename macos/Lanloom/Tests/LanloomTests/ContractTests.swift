// The app and the service must understand each other: see crates/router-core/tests/contract.rs for how the two files work.
import XCTest
@testable import Lanloom

final class ContractTests: XCTestCase {
    static let folder = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("Contract")

    static func fromService() throws -> [[String: Any]] {
        let d = try Data(contentsOf: folder.appendingPathComponent("from-service.json"))
        return try XCTUnwrap(JSONSerialization.jsonObject(with: d) as? [[String: Any]])
    }

    static func decode(_ m: [String: Any]) throws -> Response? { Response.decode(try JSONSerialization.data(withJSONObject: m)) }

    /// The status with everything filled in.
    static func full() throws -> Status {
        for m in try fromService() where m["type"] as? String == "status" {
            if case .status(let s)? = try decode(m), s.phone != nil { return s }
        }
        throw XCTSkip("no full status in the contract file")
    }

    func testTheAppReadsEverythingTheServiceSends() throws {
        for m in try Self.fromService() {
            let r = try Self.decode(m)
            switch (m["type"] as? String, r) {
            case ("hello", .hello?), ("ok", .ok?), ("status", .status?), ("event", .event?): break
            case ("error", .error(let code, let message)?):
                XCTAssertEqual(code, m["code"] as? String)
                XCTAssertEqual(message, m["message"] as? String)
            default: XCTFail("cannot read \(m)")
            }
        }
    }

    /// No field of the service's status is lost on the way (renamed on one side only: it would just stay empty here).
    func testNoFieldIsLost() throws {
        let m = try XCTUnwrap(try Self.fromService().filter { $0["type"] as? String == "status" }.dropFirst().first)
        let s = try Self.full()
        let known = Dictionary(uniqueKeysWithValues: Mirror(reflecting: s).children.map { ($0.label ?? "?", $0.value) })
        for (key, value) in m where key != "type" {
            guard let mine = known[key] else { XCTFail("the app does not know \"\(key)\""); continue }
            let text = String(describing: mine)
            XCTAssertFalse(text == "nil" && !(value is NSNull), "\"\(key)\" is empty in the app, the service sent \(value)")
        }
        XCTAssertEqual(s.settings?.power_cut_backup, true)
        XCTAssertEqual(s.settings?.stop_without_source, true)
        XCTAssertEqual(s.ethernet_ports?.first?.address, "192.168.2.1/24")
        XCTAssertNil(s.ethernet_ports?.last?.address)
        XCTAssertEqual(s.traffic?.month_mobile_bytes, UInt64.max)
    }

    func testEveryFaultHasWordsForPeople() throws {
        var seen = 0
        for m in try Self.fromService() {
            guard case .event(let s)? = try Self.decode(m) else { continue }
            for f in s.faults + (s.state?.faults ?? []) {
                seen += 1
                XCTAssertFalse(f.label.contains("_") || f.label.hasPrefix(f.kind), "\(f.kind) is shown as \"\(f.label)\"")
            }
        }
        XCTAssertGreaterThan(seen, 40)
    }

    func testTheServiceIsTestedWithWhatTheAppReallyWrites() throws {
        let settings = try XCTUnwrap(try Self.full().settings)
        let all: [Request] = [
            .hello, .acquireLease, .heartbeat, .releaseLease, .setEnabled(true), .setLidMode(false), .repair("lan"), .repair("firewall"),
            .repair("carrier"), .repair("phone_link"), .repair("all"), .restoreStockFirewall(confirmed: true),
            .setDeviceBlocked(mac: "02:00:00:00:00:02", blocked: true), .setDeviceName(mac: "02:00:00:00:00:02", name: "J6 \"x\" 🛰"),
            .setDeviceName(mac: "02:00:00:00:00:02", name: nil),
            .setHotspot(ssid: "example", channel: 149, security: "WPA2/WPA3 Personal", password: nil),
            .setHotspot(ssid: "example", channel: 6, security: "WPA3 Personal", password: "only-an-example"),
            .setEnginePlacement("dataplane"), .setEnginePlacement("broker"), .setSettings(settings),
            .setSharing(enabled: true, ports: ["en0", "en11"]), .getStatus, .subscribe,
        ]
        let now = try JSONSerialization.data(withJSONObject: all.map(\.json), options: [.prettyPrinted, .sortedKeys])
        let file = Self.folder.appendingPathComponent("to-service.json")
        if ProcessInfo.processInfo.environment["UPDATE_CONTRACT"] != nil { try now.write(to: file) }
        XCTAssertEqual(try? Data(contentsOf: file), now, "requests changed: UPDATE_CONTRACT=1 swift test, then cargo test -p router-core --test contract")
        // and a frame is its length and exactly that
        let frame = try XCTUnwrap(Request.heartbeat.frame())
        XCTAssertEqual(frame.count, 4 + Int(frame[0]))
    }
}
