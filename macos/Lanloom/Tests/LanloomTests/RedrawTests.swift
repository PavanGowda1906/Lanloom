import XCTest
@testable import Lanloom

final class RedrawTests: XCTestCase {
    private func with(_ s: Status, down: UInt64 = 0, up: UInt64 = 0, today: UInt64 = 0, seq: UInt64 = 1) -> Status {
        var s = s
        s.seq = seq
        s.traffic = TrafficView(mobile_down_bps: down, mobile_up_bps: up, hotspot_down_bps: 0, hotspot_up_bps: 0,
                                today_mobile_bytes: today, today_hotspot_bytes: 0, month_mobile_bytes: 0, days: [])
        return s
    }

    func testWhatLooksTheSameIsNotDrawnAgain() throws {
        let s = try ContractTests.full()
        var g = RedrawGate()
        XCTAssertEqual(g.judge(with(s, down: 200, today: 5_000_000_000), at: 0, windowOpen: true), .now)
        XCTAssertEqual(g.judge(with(s, down: 700, today: 5_000_000_900, seq: 2), at: 100, windowOpen: true), .nothing)
        var idle = with(s, down: 200, today: 5_000_000_000)
        idle.devices = s.devices?.map { var d = $0; d.idle_secs += d.online ? 1 : 0; return d }
        XCTAssertEqual(g.judge(idle, at: 200, windowOpen: true), .nothing, "\"active now\" is still \"active now\"")
    }

    func testNumbersAloneWaitButNothingElseDoes() throws {
        let s = try ContractTests.full()
        var g = RedrawGate()
        _ = g.judge(with(s, down: 3_000), at: 0, windowOpen: false)
        XCTAssertEqual(g.judge(with(s, down: 9_000), at: 2, windowOpen: false), .later(8))
        XCTAssertEqual(g.judge(with(s, down: 24_000), at: 4, windowOpen: false), .later(6), "counted from the last redraw")
        XCTAssertEqual(g.judge(with(s, down: 24_000), at: 5, windowOpen: true), .now, "a window is open")
        XCTAssertEqual(g.judge(with(s, down: 8_000), at: 15, windowOpen: false), .now, "waited long enough")
        XCTAssertEqual(g.judge(with(s, down: 20_000_000), at: 16, windowOpen: false), .now, "a download starts")
        XCTAssertEqual(g.judge(with(s, down: 28_000_000), at: 17, windowOpen: false), .later(9))
        XCTAssertEqual(g.judge(with(s, down: 0), at: 18, windowOpen: false), .now, "and ends")
        var devices = with(s, down: 0)
        devices.devices = []
        XCTAssertEqual(g.judge(devices, at: 19, windowOpen: false), .now, "a device left")
        devices.traffic = nil
        XCTAssertEqual(g.judge(devices, at: 20, windowOpen: false), .now, "the phone is gone")
    }

    /// Every other field of the status counts at once: one that the gate forgets would be shown late or never.
    func testEveryFaultAndBackupStateIsDrawnAtOnce() throws {
        var g = RedrawGate()
        var last: Status?
        for (i, m) in try ContractTests.fromService().enumerated() {
            guard case .event(let s)? = try ContractTests.decode(m) else { continue }
            if let last, last.shown == s.shown { continue }
            XCTAssertEqual(g.judge(s, at: Double(i) / 100, windowOpen: false), .now, "message \(i)")
            last = s
        }
        XCTAssertNotNil(last)
    }
}
