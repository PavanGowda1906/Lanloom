// Built-in speed test: latency, download and upload against Cloudflare's speed endpoints, through the Mac's normal
// routing (i.e. the phone link when Lanloom is the Mac's internet). Uses /usr/bin/curl; never blocks the UI.
import Foundation

struct SpeedResult: Codable, Hashable, Identifiable {
    let date: Date
    let downMbps: Double
    let upMbps: Double
    let pingMs: Double
    /// "phone" when the Mac's internet was the phone link, else "other"
    let via: String
    /// phone-link engine placement at the time ("dataplane" / "broker")
    let engine: String
    let error: String?
    var id: Date { date }

    var summary: String {
        if let error { return "failed: \(error)" }
        return String(format: "↓ %.1f Mbps  ↑ %.1f Mbps  ·  %.0f ms", downMbps, upMbps, pingMs)
    }
}

@MainActor
final class SpeedTest: ObservableObject {
    @Published private(set) var running = false
    @Published private(set) var phase = ""
    @Published private(set) var history: [SpeedResult] = []
    private let key = "speedtest.history"

    init() {
        if let d = UserDefaults.standard.data(forKey: key),
           let h = try? JSONDecoder().decode([SpeedResult].self, from: d) {
            history = h
        }
    }

    var last: SpeedResult? { history.first }

    func run(via: String, engine: String, done: @escaping @MainActor (SpeedResult) -> Void) {
        guard !running else { return }
        running = true
        phase = "measuring latency…"
        DispatchQueue.global(qos: .userInitiated).async {
            let r = Self.measure(via: via, engine: engine) { p in DispatchQueue.main.async { self.phase = p } }
            DispatchQueue.main.async {
                self.running = false
                self.phase = ""
                self.history.insert(r, at: 0)
                if self.history.count > 20 { self.history.removeLast(self.history.count - 20) }
                if let d = try? JSONEncoder().encode(self.history) { UserDefaults.standard.set(d, forKey: self.key) }
                done(r)
            }
        }
    }

    /// Runs on a background thread.
    nonisolated private static func measure(via: String, engine: String, phase: @escaping (String) -> Void) -> SpeedResult {
        let base = "https://speed.cloudflare.com"
        // latency: best TCP connect time of 3 (≈ one round trip)
        var pings: [Double] = []
        for _ in 0..<3 {
            if let s = curl(["-o", "/dev/null", "-w", "%{time_connect}", "--max-time", "5", "\(base)/__down?bytes=0"]),
               let v = Double(s), v > 0 { pings.append(v * 1000) }
        }
        guard let ping = pings.min() else {
            return SpeedResult(date: Date(), downMbps: 0, upMbps: 0, pingMs: 0, via: via, engine: engine, error: "no internet")
        }
        phase("measuring download…")
        let down = curl(["-o", "/dev/null", "-w", "%{speed_download}", "--max-time", "15", "\(base)/__down?bytes=50000000"])
            .flatMap(Double.init) ?? 0
        phase("measuring upload…")
        let upFile = FileManager.default.temporaryDirectory.appendingPathComponent("lanloom-upload.bin")
        if !FileManager.default.fileExists(atPath: upFile.path) {
            FileManager.default.createFile(atPath: upFile.path, contents: Data(count: 10_000_000))
        }
        let up = curl(["-o", "/dev/null", "-w", "%{speed_upload}", "--max-time", "15", "-X", "POST",
                       "--data-binary", "@\(upFile.path)", "\(base)/__up"]).flatMap(Double.init) ?? 0
        return SpeedResult(date: Date(), downMbps: down * 8 / 1_000_000, upMbps: up * 8 / 1_000_000, pingMs: ping,
                           via: via, engine: engine, error: down == 0 ? "download failed" : nil)
    }

    /// curl's -w output (curl still prints it when --max-time stops a transfer).
    nonisolated private static func curl(_ args: [String]) -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
        p.arguments = ["-s"] + args
        let out = Pipe()
        p.standardOutput = out
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch { return nil }
        let data = out.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        let s = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines)
        return (s?.isEmpty ?? true) ? nil : s
    }
}
