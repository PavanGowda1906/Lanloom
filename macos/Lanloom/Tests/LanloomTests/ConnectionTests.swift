// The app against a service that restarts, hangs, refuses and talks nonsense. The router runs without the app, but a menu
// that has quietly died or shows old news is what the user sees of it.
import XCTest
@testable import Lanloom

/// A pretend service on two sockets of its own, never the real one.
private final class FakeService: @unchecked Sendable {
    let folder: URL
    var ctl: String { folder.appendingPathComponent("c").path }
    var status: String { folder.appendingPathComponent("s").path }
    private let lock = NSLock()
    private var listeners: [Int32] = []
    private var open: [Int32] = []
    private var subscribers: [Int32] = []
    private var counts: [String: Int] = [:]
    private var statusBody: [String: Any]
    /// Accepts, reads, and never answers.
    var silent = false
    /// What a subscriber gets instead of a status.
    var nonsense: Data?

    init() throws {
        folder = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("ll\(UInt32.random(in: 0 ... .max))")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        statusBody = try XCTUnwrap(try ContractTests.fromService().filter { $0["type"] as? String == "status" }.dropFirst().first)
        statusBody["notices"] = [Any]()
        statusBody["sharing_applying"] = false
        statusBody["sharing_error"] = NSNull()
    }

    deinit { stop(); try? FileManager.default.removeItem(at: folder) }

    func count(_ what: String) -> Int { lock.withLock { counts[what] ?? 0 } }

    func start(status withStatus: Bool = true) {
        listen(ctl) { [weak self] fd in self?.serve(fd, "control") }
        if withStatus { listen(status) { [weak self] fd in self?.serve(fd, "status") } }
    }

    /// Everything gone at once, as when the service is restarted.
    func stop() {
        lock.withLock {
            for fd in listeners + open { shutdown(fd, SHUT_RDWR) }
            for fd in listeners { close(fd) }
            (listeners, subscribers) = ([], [])
        }
        unlink(ctl); unlink(status)
    }

    func endControl() { lock.withLock { for fd in open where !subscribers.contains(fd) { shutdown(fd, SHUT_RDWR) } } }

    func push(phoneName: String, down: UInt64 = 0) {
        lock.withLock {
            statusBody["phone_name"] = phoneName
            var t = statusBody["traffic"] as? [String: Any] ?? [:]
            t["mobile_down_bps"] = down
            statusBody["traffic"] = t
            for fd in subscribers { send(fd, statusBody.merging(["type": "event"]) { $1 }) }
        }
    }

    private func send(_ fd: Int32, _ m: [String: Any]) {
        guard let body = try? JSONSerialization.data(withJSONObject: m) else { return }
        var len = UInt32(body.count).littleEndian
        write(fd, Data(bytes: &len, count: 4) + body)
    }

    private func write(_ fd: Int32, _ d: Data) { _ = d.withUnsafeBytes { Darwin.write(fd, $0.baseAddress!, d.count) } }

    private func listen(_ path: String, _ serve: @escaping @Sendable (Int32) -> Void) {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        var a = sockaddr_un()
        a.sun_family = sa_family_t(AF_UNIX)
        precondition(path.utf8.count < 104)
        withUnsafeMutableBytes(of: &a.sun_path) { $0.copyBytes(from: Array(path.utf8) + [0]) }
        unlink(path)
        let ok = withUnsafePointer(to: &a) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } }
        precondition(ok == 0 && Darwin.listen(fd, 8) == 0)
        lock.withLock { listeners.append(fd) }
        Thread.detachNewThread { while case let c = accept(fd, nil, nil), c >= 0 { Thread.detachNewThread { serve(c) } } }
    }

    private func serve(_ fd: Int32, _ kind: String) {
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, 4)
        lock.withLock { open.append(fd); counts[kind, default: 0] += 1 }
        func bytes(_ n: Int) -> Data? {
            var d = Data()
            while d.count < n {
                var b = [UInt8](repeating: 0, count: n - d.count)
                let r = read(fd, &b, b.count)
                if r <= 0 { return nil }
                d.append(contentsOf: b[0..<r])
            }
            return d
        }
        while let head = bytes(4), let body = bytes(head.withUnsafeBytes { Int($0.loadUnaligned(as: UInt32.self)) }),
              let m = try? JSONSerialization.jsonObject(with: body) as? [String: Any], let op = m["op"] as? String {
            lock.withLock {
                counts[op, default: 0] += 1
                if silent { return }
                switch op {
                case "hello": send(fd, ["type": "hello", "version": 1])
                case "subscribe":
                    subscribers.append(fd)
                    if let n = nonsense { write(fd, n) } else { send(fd, statusBody.merging(["type": "status"]) { $1 }) }
                default: send(fd, ["type": "ok"])
                }
            }
        }
        lock.withLock { open.removeAll { $0 == fd }; subscribers.removeAll { $0 == fd }; _ = close(fd) }
    }
}

@MainActor
final class ConnectionTests: XCTestCase {
    private let fast = RouterModel.Timing(heartbeat: 0.1, retry: 0.3, reconnect: 0.1, answer: 0.5)

    private func model(_ s: FakeService, _ t: RouterModel.Timing? = nil) -> RouterModel {
        RouterModel(ctlPath: s.ctl, statusPath: s.status, timing: t ?? fast)
    }

    private func wait(_ what: String, _ seconds: Double = 5, line: UInt = #line, _ done: () -> Bool) async {
        let end = Date().addingTimeInterval(seconds)
        while !done() {
            if Date() > end { return XCTFail("never: \(what)", line: line) }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
    }

    /// (Without SO_NOSIGPIPE the heartbeat after the restart kills the process: this whole test run.)
    func testAServiceRestartIsSurvivedAndFollowedByFreshNews() async throws {
        let s = try FakeService()
        s.start()
        let m = model(s)
        await wait("connected") { m.connected && m.status?.phone_name == "Example Phone" }
        for round in 1...3 {
            s.stop()
            await wait("notices the end") { !m.connected }
            try await Task.sleep(nanoseconds: 400_000_000)
            s.start()
            await wait("connected again") { m.connected }
            s.push(phoneName: "Phone \(round)")
            await wait("fresh news") { m.status?.phone_name == "Phone \(round)" }
        }
        let beats = s.count("heartbeat")
        await wait("heartbeats go on") { s.count("heartbeat") > beats + 2 }
        XCTAssertNil(m.lastError)
    }

    /// Writing to a service that has just gone must fail, not end the process (SIGPIPE; the old app died of it).
    func testWritingToAServiceThatIsGoneOnlyFails() async throws {
        signal(SIGPIPE, SIG_DFL)
        let s = try FakeService()
        s.start()
        let c = try XCTUnwrap(IPCConnection(path: s.ctl, answerWithin: 1))
        XCTAssertNotNil(c.call(.hello))
        s.stop()
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertNil(c.call(.heartbeat))
        XCTAssertFalse(c.send(.heartbeat))
    }

    func testStartedBeforeTheService() async throws {
        let s = try FakeService()
        let m = model(s)
        await wait("says why") { m.lastError?.contains("not running") == true }
        s.start(status: false) // its two sockets do not appear at the same instant
        try await Task.sleep(nanoseconds: 700_000_000)
        XCTAssertNil(m.status)
        s.stop()
        s.start()
        await wait("status") { m.connected && m.status != nil && m.lastError == nil }
    }

    /// Only the control connection breaks (the updates go on): commands must work again by themselves.
    func testALostControlConnectionComesBack() async throws {
        let s = try FakeService()
        s.start()
        let m = model(s)
        await wait("connected") { m.connected && m.status != nil }
        s.endControl()
        await wait("a second connection") { s.count("control") == 2 && m.connected }
        var answer: String? = "none"
        m.send(.setEnabled(true)) { answer = $0 }
        await wait("the command is answered") { answer == nil }
        XCTAssertEqual(s.count("set_enabled"), 1)
        s.push(phoneName: "Still fresh")
        await wait("one subscription, still fresh") { m.status?.phone_name == "Still fresh" }
    }

    func testAServiceThatHangsIsNoticedAndUsedAgainLater() async throws {
        let s = try FakeService()
        s.start()
        let m = model(s)
        await wait("connected") { m.connected }
        s.silent = true
        await wait("noticed") { !m.connected }
        await wait("says so") { m.lastError?.contains("does not answer") == true }
        s.silent = false
        await wait("connected again") { m.connected && m.lastError == nil }
    }

    /// Messages the app cannot read: it keeps trying, calmly.
    func testNonsenseDoesNotSendTheAppInCircles() async throws {
        for bad in [Data([4, 0, 0, 0]) + Data("{}{}".utf8), Data([255, 255, 255, 255]), Data([0, 0, 0, 0]), Data([9, 0, 0, 0]) + Data("[[[[[[[[[".utf8)] {
            let s = try FakeService()
            s.nonsense = bad
            s.start()
            let m = model(s)
            try await Task.sleep(nanoseconds: 800_000_000)
            XCTAssertLessThan(s.count("status"), 12, "\(s.count("status")) connections in 0.8 s")
            XCTAssertGreaterThan(s.count("status"), 1, "tries again")
            s.nonsense = nil
            await wait("status") { m.connected && m.status != nil }
        }
    }

    /// The last numbers of a burst are drawn although nothing follows them.
    func testTheLastNumbersAreNotForgotten() async throws {
        let s = try FakeService()
        s.start()
        let m = model(s)
        await wait("connected") { m.status != nil }
        s.push(phoneName: "Example Phone", down: 900_000)
        await wait("the download is over") { m.status?.traffic?.mobile_down_bps == 900_000 }
        s.push(phoneName: "Example Phone", down: 5_000)
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertEqual(m.status?.traffic?.mobile_down_bps, 900_000, "only numbers: later")
        await wait("shown in the end", RedrawGate.numbersEvery + 1) { m.status?.traffic?.mobile_down_bps == 5_000 }
    }
}
