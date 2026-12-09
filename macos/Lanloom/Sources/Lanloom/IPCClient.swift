// Blocking Unix-socket client on a private queue; one connection per role (control + subscription).
import Darwin
import Foundation

// Writes are serialised by `lock`; each connection is read from exactly one thread.
final class IPCConnection: @unchecked Sendable {
    private let fd: Int32
    private var buffer = Data()
    private let lock = NSLock()

    init?(path: String) {
        fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return nil }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard bytes.count < MemoryLayout.size(ofValue: addr.sun_path) else { close(fd); return nil }
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let ok = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) == 0
            }
        }
        if !ok { close(fd); return nil }
    }

    deinit { close(fd) }

    func send(_ r: Request) -> Bool {
        guard let d = r.frame() else { return false }
        lock.lock(); defer { lock.unlock() }
        return d.withUnsafeBytes { p -> Bool in
            var off = 0
            while off < d.count {
                let n = write(fd, p.baseAddress!.advanced(by: off), d.count - off)
                if n <= 0 { return false }
                off += n
            }
            return true
        }
    }

    /// Blocks until one full frame arrives; nil on EOF/error.
    func receive() -> Response? {
        while true {
            if buffer.count >= 4 {
                let len = buffer.prefix(4).withUnsafeBytes { Int(UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self))) }
                if len > 64 * 1024 { return nil }
                if buffer.count >= 4 + len {
                    let body = buffer.subdata(in: 4..<(4 + len))
                    buffer.removeSubrange(0..<(4 + len))
                    return Response.decode(body)
                }
            }
            var chunk = [UInt8](repeating: 0, count: 8192)
            let n = read(fd, &chunk, chunk.count)
            if n <= 0 { return nil }
            buffer.append(contentsOf: chunk[0..<n])
        }
    }

    func call(_ r: Request) -> Response? {
        guard send(r) else { return nil }
        while let resp = receive() {
            if case .event = resp { continue }
            return resp
        }
        return nil
    }
}
