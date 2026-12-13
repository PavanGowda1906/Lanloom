//! Live check of the backend's commands against the real `ip`, `bridge`, `nft` and `dnsmasq`, without root and
//! without touching the machine: run it inside a fresh user + network namespace.
//!
//!   cargo build -p backend-linux --example netns_probe
//!   unshare -rnm sh -c 'mount -t sysfs sysfs /sys && exec target/debug/examples/netns_probe'
//!
//! (`/sys/class/net` shows the namespace's interfaces only after sysfs is mounted again inside it.)
//!
//! NetworkManager and firewalld live outside the namespace, so their commands are skipped here.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use backend_linux::cmd::{Daemon, Output, Runner, SystemRunner};
use backend_linux::lan::Sharing;
use backend_linux::sysfs::Sys;
use backend_linux::{LinuxBackend, Paths};
use platform::{CarrierSpec, FirewallPlan, LanSpec, NatSpec, PlatformBackend};

struct Isolated;

impl Runner for Isolated {
    fn exec(&self, argv: &[&str], stdin: Option<&str>) -> std::io::Result<Output> {
        if matches!(argv.first().copied(), Some("nmcli" | "firewall-cmd" | "resolvectl")) {
            return Err(std::io::Error::other("outside the namespace: skipped"));
        }
        let o = SystemRunner.exec(argv, stdin)?;
        println!("  $ {}  → {}{}", argv.join(" "), o.status, if o.ok() { String::new() } else { format!("  [{}]", o.stderr.trim()) });
        Ok(o)
    }
    fn spawn(&self, argv: &[&str], hold_stdin: bool) -> std::io::Result<Box<dyn Daemon>> {
        println!("  $ (spawn) {}", argv.join(" "));
        SystemRunner.spawn(argv, hold_stdin)
    }
}

fn check(what: &str, ok: bool) {
    println!("{} {what}", if ok { "PASS" } else { "FAIL" });
    if !ok {
        std::process::exit(1);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let dir = std::env::temp_dir().join(format!("lanloom-netns-{}", std::process::id()));
    let paths = Paths { state_dir: dir.join("state"), run_dir: dir.join("run"), leases: dir.join("run/dnsmasq.leases") };
    check("state directory is writable", Sharing { on: true, ..Default::default() }.save(&paths.state_dir.join("sharing.json")).is_ok());
    let lan = (Ipv4Addr::new(192, 168, 2, 1), 24);
    let b = LinuxBackend::with(Arc::new(Isolated), Sys::default(), paths, lan, Duration::from_millis(100), Duration::from_secs(1));
    let carrier = CarrierSpec { service_name: String::new(), ifname: String::new(), addr: (Ipv4Addr::LOCALHOST, 32) };
    let spec = LanSpec { bridge_ifname: "lanloom0".into(), primary_cidr: lan, legacy_alias: None, wired_members: vec![], wifi: None };

    println!("== LAN up");
    check("bridge and DHCP start", b.ensure_carrier(&carrier).await.is_ok());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let Ok(st) = b.lan_status(&spec).await else { return check("lan_status", false) };
    println!("  {st:?}");
    check("bridge present with its address", st.bridge_present && st.bridge_addrs == vec![lan]);
    // dnsmasq gives up its privileges to the `dnsmasq` group, which a single-user namespace cannot map: it exits
    // here ("failed to change group-id") and runs fine as real root. Reported, not failed.
    if st.faults.iter().any(|f| format!("{f:?}").contains("dhcp")) {
        println!("SKIP dnsmasq cannot drop privileges inside this namespace");
    } else {
        println!("PASS dnsmasq is running");
    }
    check("lan_bridges reports it", b.lan_bridges() == vec![("lanloom0".to_owned(), lan.0, lan.1)]);
    check("bridge address cache is readable", b.bridge_clients("lanloom0").is_some());

    println!("== firewall");
    let plan = FirewallPlan {
        lan_ifname: "lanloom0".into(),
        dns_redirect: Some((SocketAddrV4::new(lan.0, 53), 5354)),
        nat: Some(NatSpec {
            ext_ifname: "enp0s20f0u4".into(),
            lan_cidrs: vec![(Ipv4Addr::new(192, 168, 2, 0), 24), (Ipv4Addr::new(10, 9, 0, 0), 24)],
            phone_net: Some((Ipv4Addr::new(10, 114, 54, 0), 24)),
            loop_guard: vec![Ipv4Addr::new(192, 168, 2, 9)],
            blocked: vec![Ipv4Addr::new(192, 168, 2, 7), Ipv4Addr::new(192, 168, 2, 8)],
            mac_shield: Some(vec![Ipv4Addr::new(192, 168, 2, 250)]),
        }),
    };
    let r = b.apply_firewall(&plan).await;
    check(&format!("nft accepts the generated table ({r:?})"), r.is_ok());
    check("loading it again replaces it", b.apply_firewall(&plan).await.is_ok());
    check("firewall_intact sees it", b.firewall_intact().await.unwrap_or(false));
    if let Ok(listed) = SystemRunner.exec(&["nft", "list", "table", "ip", "lanloom"], None) {
        println!("{}", listed.stdout);
    }
    check("clear_firewall removes it", b.clear_firewall().await.is_ok() && !b.firewall_intact().await.unwrap_or(true));

    println!("== forwarding");
    let was = b.ip_forwarding_enabled().await.ok().flatten();
    check("forwarding switches on", b.set_ip_forwarding(true).await.is_ok() && b.ip_forwarding_enabled().await.ok().flatten() == Some(true));
    check("and back to what it was", b.set_ip_forwarding(false).await.is_ok() && b.ip_forwarding_enabled().await.ok().flatten() == was);

    println!("== LAN down");
    check("stop", b.disable_carrier(&carrier).await.is_ok());
    check("the bridge is gone", b.lan_bridges().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    println!("all checks passed");
}
