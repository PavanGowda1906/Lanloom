// T1.6 Path 1: register/unregister the LaunchDaemons embedded at Contents/Library/LaunchDaemons via SMAppService
// (macOS 13+):
//   dev.lanloom.broker.plist        the broker (RunAtLoad, KeepAlive)
//   dev.lanloom.verify-power.plist  lid-mode crash guard (every 10 min: `lanloomd --verify-power`)
//
//   Lanloom.app/Contents/MacOS/Lanloom --daemon register|unregister|status
//
// Registration needs approval in System Settings › General › Login Items ("Allow in the Background"); `status`
// prints requiresApproval until then. Exit codes: 0 ok, 1 failed (scripts/install.sh then falls back to Path 3), 2 usage.
import Foundation
import ServiceManagement

enum DaemonCLI {
    static let plistName = "dev.lanloom.broker.plist"
    static let verifyPowerPlist = "dev.lanloom.verify-power.plist"
    static let all = [plistName, verifyPowerPlist]

    /// Returns an exit code if the process was started in CLI mode, nil for the normal menu-bar app.
    ///   --login register|unregister|status   Launch at Login for this app (SMAppService.mainApp)
    static func runIfRequested() -> Int32? {
        let args = CommandLine.arguments
        if let i = args.firstIndex(of: "--login") {
            let verb = i + 1 < args.count ? args[i + 1] : "status"
            let svc = SMAppService.mainApp
            do {
                switch verb {
                case "register": if svc.status != .enabled { try svc.register() }
                case "unregister": if svc.status != .notRegistered { try svc.unregister() }
                case "status": break
                default:
                    print("usage: --login register|unregister|status")
                    return 2
                }
            } catch {
                print("login item: \(verb) failed: \(error.localizedDescription); status: \(describe(svc.status))")
                return 1
            }
            print("login item: \(verb) ok; status: \(describe(svc.status))")
            return 0
        }
        guard let i = args.firstIndex(of: "--daemon") else { return nil }
        let verb = i + 1 < args.count ? args[i + 1] : "status"
        guard ["register", "unregister", "status"].contains(verb) else {
            print("usage: --daemon register|unregister|status")
            return 2
        }
        var code: Int32 = 0
        for name in all {
            let svc = SMAppService.daemon(plistName: name)
            do {
                switch verb {
                case "register": if svc.status != .enabled { try svc.register() }
                case "unregister": if svc.status != .notRegistered { try svc.unregister() }
                default: break
                }
                print("\(name): \(verb) ok; status: \(describe(svc.status))")
            } catch {
                print("\(name): \(verb) failed: \(error.localizedDescription) (\(error)); status: \(describe(svc.status))")
                code = 1
            }
            if svc.status == .requiresApproval {
                print("  approve it in System Settings › General › Login Items (Allow in the Background)")
            }
        }
        return code
    }

    static func describe(_ s: SMAppService.Status) -> String {
        switch s {
        case .notRegistered: return "notRegistered"
        case .enabled: return "enabled"
        case .requiresApproval: return "requiresApproval"
        case .notFound: return "notFound (not registered yet, or the app is not the signed copy in /Applications)"
        @unknown default: return "unknown(\(s.rawValue))"
        }
    }
}
