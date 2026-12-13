//! `LinuxBackend` against scripted commands and a made-up `/sys` + `/proc`: what is run, in which order, what is
//! journaled, and that Stop / crash recovery undo it.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use platform::*;

use crate::cmd::{AP_IF, BRIDGE, RecordingRunner};
use crate::lan::Sharing;
use crate::sysfs::testtree::Tree;
use crate::{LinuxBackend, Paths};

const SERIAL: &str = "00209657B001161";
const PHONE_IF: &str = "enp0s20f0u4";

struct Rig {
    t: Tree,
    r: Arc<RecordingRunner>,
    b: LinuxBackend,
}

fn paths(t: &Tree) -> Paths {
    Paths { state_dir: t.0.join("state"), run_dir: t.0.join("run"), leases: t.0.join("run/dnsmasq.leases") }
}

fn rig_with(sharing: Option<Sharing>) -> Rig {
    let t = Tree::new();
    t.iface("wlo1", "wifi", "c6:ac:11:d1:5f:fd");
    t.iface("eno1", "eth", "24:fb:e3:3b:94:6d");
    t.put("proc/sys/net/ipv4/ip_forward", "0\n");
    if let Some(s) = sharing {
        s.save(&paths(&t).state_dir.join("sharing.json")).unwrap();
    }
    let r = Arc::new(RecordingRunner::default());
    let b = LinuxBackend::with(r.clone(), t.sys(), paths(&t), (Ipv4Addr::new(192, 168, 2, 1), 24), Duration::ZERO, Duration::from_millis(5));
    Rig { t, r, b }
}

fn hotspot() -> Sharing {
    Sharing { ports: vec!["wlo1".into(), "eno1".into()], ssid: "loom".into(), password: Some("correct horse".into()), ..Default::default() }
}

fn carrier() -> CarrierSpec {
    CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) }
}

fn lan_spec() -> LanSpec {
    LanSpec { bridge_ifname: BRIDGE.into(), primary_cidr: (Ipv4Addr::new(192, 168, 2, 1), 24), legacy_alias: None, wired_members: vec![], wifi: None }
}

fn pos(lines: &[String], prefix: &str) -> usize {
    lines.iter().position(|l| l.starts_with(prefix)).unwrap_or_else(|| panic!("no {prefix:?} in {lines:#?}"))
}

#[tokio::test]
async fn lan_comes_up_in_order_and_goes_away_completely() {
    let g = rig_with(Some(hotspot()));
    g.r.reply("iw dev wlo1 link", "Not connected.\n");
    g.r.reply("iw reg get", "global\ncountry IN: DFS-JP\n");
    let tok = g.b.ensure_carrier(&carrier()).await.unwrap();
    assert_eq!(tok.outcome, CarrierOutcome::Enabled);
    let l = g.r.lines();
    let bridge = pos(&l, "ip link add name lanloom0 type bridge");
    let addr = pos(&l, "ip addr replace 192.168.2.1/24 dev lanloom0");
    let dhcp = pos(&l, "spawn dnsmasq --keep-in-foreground --conf-file=/dev/null --port=0 --interface=lanloom0");
    let wired = pos(&l, "ip link set eno1 master lanloom0");
    let ap = pos(&l, "iw dev wlo1 interface add lanloomap0 type __ap addr 02:ac:11:d1:5f:fd");
    let hostapd = pos(&l, "spawn hostapd ");
    assert!(bridge < addr && addr < dhcp && dhcp < wired && wired < ap && ap < hostapd, "{l:#?}");
    assert!(pos(&l, "nmcli device set eno1 managed no") < wired, "NetworkManager lets go of the port first");
    assert!(l.contains(&"firewall-cmd -q --zone=trusted --add-interface=lanloom0".to_owned()));
    assert!(l.iter().any(|x| x.contains("run/dnsmasq.leases --pid-file=") && x.ends_with("run/dnsmasq.leases.pid")));

    // the generated hostapd configuration: private, unconnected Wi-Fi = the chosen channel, the regulatory country
    use std::os::unix::fs::PermissionsExt;
    let conf = g.t.0.join("run/hostapd.conf");
    let text = std::fs::read_to_string(&conf).unwrap();
    assert_eq!(std::fs::metadata(&conf).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(text.contains("channel=6\n") && text.contains("country_code=IN\n") && text.contains("interface=lanloomap0\nbridge=lanloom0\n"));
    let journal = std::fs::read_to_string(g.t.0.join("state/lan.journal")).unwrap();
    assert!(journal.contains("eno1"), "wired member journaled: {journal}");

    // the kernel now shows the bridge with both ports
    g.t.iface(BRIDGE, "bridge", "02:00:00:00:00:01");
    g.t.dir("sys/class/net/lanloom0/brif/eno1");
    g.t.dir("sys/class/net/lanloom0/brif/lanloomap0");
    g.t.iface(AP_IF, "wifi", "02:ac:11:d1:5f:fd");
    g.r.reply("ip -4 -o addr show dev lanloom0", "9: lanloom0    inet 192.168.2.1/24 scope global lanloom0\n");
    g.r.reply("bridge -s fdb show br lanloom0", "a2:0b:c3:04:e5:06 dev lanloomap0 used 9/2 master lanloom0\n10:20:30:40:50:60 dev eno1 used 5/1 master lanloom0\n");
    let st = g.b.lan_status(&lan_spec()).await.unwrap();
    assert!(st.bridge_present && st.ap_active && st.faults.is_empty(), "{st:?}");
    assert_eq!(st.bridge_addrs, vec![(Ipv4Addr::new(192, 168, 2, 1), 24)]);
    assert_eq!(st.clients[0].via, "ap0", "Wi-Fi clients are told apart by the port name");
    assert_eq!((st.clients[1].via.as_str(), st.clients[1].idle_secs), ("eno1", 1));
    assert_eq!(g.b.lan_bridges(), vec![(BRIDGE.to_owned(), Ipv4Addr::new(192, 168, 2, 1), 24)]);

    // a second pass creates nothing again
    g.r.clear();
    assert_eq!(g.b.ensure_carrier(&carrier()).await.unwrap().outcome, CarrierOutcome::AlreadyEnabled);
    let l = g.r.lines();
    assert!(!l.iter().any(|x| x.starts_with("spawn") || x.contains("link add") || x.contains("interface add") || x.contains("master")), "{l:#?}");

    // Stop
    g.r.clear();
    g.b.disable_carrier(&carrier()).await.unwrap();
    let l = g.r.lines();
    assert!(pos(&l, "ip link set eno1 nomaster") < pos(&l, "ip link del lanloom0"));
    assert!(l.contains(&"nmcli device set eno1 managed yes".to_owned()));
    assert!(l.contains(&"iw dev lanloomap0 del".to_owned()), "Wi-Fi not connected: the access-point interface goes");
    assert!(l.contains(&"firewall-cmd -q --zone=trusted --remove-interface=lanloom0".to_owned()));
    assert!(!conf.exists() && !g.t.0.join("state/lan.journal").exists());
}

#[tokio::test]
async fn hotspot_follows_the_wifi_channel_and_keeps_the_interface_while_connected() {
    let g = rig_with(Some(Sharing { ports: vec!["wlo1".into()], ..hotspot() }));
    g.r.reply("iw dev wlo1 link", "Connected to aa:bb:cc:dd:ee:ff (on wlo1)\n\tSSID: home\n\tfreq: 5180.0\n");
    g.b.ensure_carrier(&carrier()).await.unwrap();
    let text = std::fs::read_to_string(g.t.0.join("run/hostapd.conf")).unwrap();
    assert!(text.contains("hw_mode=a\nchannel=36\n"), "one radio: the network's channel, not the configured one\n{text}");
    g.t.iface(AP_IF, "wifi", "02:ac:11:d1:5f:fd");
    g.r.clear();
    g.b.disable_carrier(&carrier()).await.unwrap();
    let l = g.r.lines();
    assert!(l.contains(&"ip link set lanloomap0 down".to_owned()));
    assert!(!l.iter().any(|x| x.contains("lanloomap0 del")), "deleting it would stall the Wi-Fi connection: {l:#?}");
}

#[tokio::test]
async fn six_ghz_and_a_dying_hostapd_are_reported_without_taking_the_lan_down() {
    let g = rig_with(Some(Sharing { ports: vec!["wlo1".into()], ..hotspot() }));
    g.r.reply("iw dev wlo1 link", "Connected to aa:bb:cc:dd:ee:ff (on wlo1)\n\tfreq: 5955\n");
    g.b.ensure_carrier(&carrier()).await.unwrap();
    let l = g.r.lines();
    assert!(l.iter().any(|x| x.starts_with("spawn dnsmasq")) && !l.iter().any(|x| x.starts_with("spawn hostapd")), "{l:#?}");
    g.t.iface(BRIDGE, "bridge", "02:00:00:00:00:01");
    let st = g.b.lan_status(&lan_spec()).await.unwrap();
    assert_eq!(st.faults, vec![LanFault::MemberMissing("hotspot".into())]);
    assert!(!st.ap_active);

    // the Wi-Fi left 6 GHz; hostapd starts but the driver refuses: reported by the sharing change itself
    g.r.reply("iw dev wlo1 link", "Not connected.\n");
    g.r.dying.lock().unwrap().push("hostapd".into());
    let e = g.b.set_internet_sharing(true, &["wlo1".into()]).await.unwrap_err();
    assert!(e.to_string().contains("hostapd could not start the hotspot on channel 6"), "{e}");
    // …and the repair path tries again, at most as often as the supervisor allows
    g.r.dying.lock().unwrap().clear();
    g.r.clear();
    g.b.repair_lan(&lan_spec(), RepairAction::ReAddMember("hotspot".into())).await.unwrap();
    assert!(g.r.lines().iter().any(|x| x.starts_with("spawn hostapd")));
    assert!(g.b.lan_status(&lan_spec()).await.unwrap().faults.is_empty());
}

#[tokio::test]
async fn sharing_choices_are_validated_persisted_and_applied() {
    let g = rig_with(None);
    assert_eq!(g.b.internet_sharing_on(), Some(true));
    let ports = g.b.sharing_ports();
    assert_eq!(ports.iter().map(|p| (p.ifname.as_str(), p.wifi, p.shared)).collect::<Vec<_>>(), vec![("wlo1", true, false), ("eno1", false, false)]);

    // no password yet: the hotspot cannot be shared to
    let e = g.b.set_internet_sharing(true, &["wlo1".into()]).await.unwrap_err();
    assert!(e.to_string().contains("password"), "{e}");
    assert!(g.b.set_internet_sharing(true, &["eno1; rm -rf /".into()]).await.is_err());

    // routing is off: settings are only saved
    let hs = HotspotSettings { ssid: "loom".into(), channel: 11, security: "WPA2/WPA3 Personal".into(), sharing_on: true };
    assert!(g.b.set_hotspot_settings(&hs, Some("short")).await.is_err());
    assert!(g.b.set_hotspot_settings(&HotspotSettings { security: "Open".into(), ..hs.clone() }, None).await.is_err());
    let a = g.b.set_hotspot_settings(&hs, Some("correct horse")).await.unwrap();
    assert!(!a.restarted);
    let a = g.b.set_internet_sharing(true, &["wlo1".into()]).await.unwrap();
    assert!(!a.restarted && g.r.lines().iter().all(|l| !l.starts_with("spawn")), "nothing starts while routing is off");
    assert_eq!(g.b.hotspot_settings().await.unwrap().unwrap(), hs);
    let saved = Sharing::load(&g.t.0.join("state/sharing.json"));
    assert_eq!((saved.ports, saved.channel, saved.password.as_deref()), (vec!["wlo1".to_owned()], 11, Some("correct horse")));

    // routing on: a change restarts the LAN once
    g.r.reply("iw dev wlo1 link", "Not connected.\n");
    g.b.ensure_carrier(&carrier()).await.unwrap();
    g.t.iface(BRIDGE, "bridge", "02:00:00:00:00:01");
    g.r.clear();
    let a = g.b.set_internet_sharing(true, &["eno1".into(), "wlo1".into()]).await.unwrap();
    assert!(a.restarted && a.back_up);
    let l = g.r.lines();
    assert!(pos(&l, "ip link del lanloom0") < pos(&l, "ip link set eno1 master lanloom0"), "{l:#?}");

    // a new name restarts only the access point
    g.r.clear();
    let a = g.b.set_hotspot_settings(&HotspotSettings { ssid: "loom2".into(), ..hs }, None).await.unwrap();
    assert!(a.restarted && a.back_up);
    let l = g.r.lines();
    assert!(l.iter().any(|x| x.starts_with("spawn hostapd")) && !l.iter().any(|x| x.starts_with("spawn dnsmasq") || x.contains("link del")), "{l:#?}");

    // off: everything goes, the choice of ports is remembered
    let a = g.b.set_internet_sharing(false, &[]).await.unwrap();
    assert!(a.restarted && !a.back_up);
    g.t.remove("sys/class/net/lanloom0");
    assert_eq!(g.b.lan_status(&lan_spec()).await.unwrap().faults, vec![LanFault::SharingOff]);
    assert_eq!(Sharing::load(&g.t.0.join("state/sharing.json")).ports, vec!["eno1".to_owned(), "wlo1".to_owned()]);
}

#[tokio::test]
async fn the_internet_source_is_never_offered_or_bridged() {
    let g = rig_with(Some(Sharing { ports: vec!["eno1".into()], ..Default::default() }));
    g.t.phone(SERIAL, true, PHONE_IF);
    assert!(!g.b.sharing_ports().iter().any(|p| p.ifname == PHONE_IF), "the phone's interface is not a port to share to");
    assert!(!g.b.ethernet_ports().iter().any(|p| p.ifname == PHONE_IF));
    assert_eq!(g.b.usb_phones(), vec![UsbPhone { serial: SERIAL.into(), name: "Nothing A001".into(), tethering: true }]);
    // RNDIS offered but no kernel interface (driver missing): not a usable phone
    g.t.remove(&format!("sys/bus/usb/devices/3-4/3-4:1.0/net/{PHONE_IF}"));
    assert!(!g.b.usb_phones()[0].tethering);
    // eno1 carries the machine's internet (a cable to the home router): bridging it would cut it off
    g.t.routes(&[("eno1", "192.168.1.1", 100)]);
    g.b.ensure_carrier(&carrier()).await.unwrap();
    assert!(!g.r.lines().iter().any(|l| l.contains("eno1 master")), "{:#?}", g.r.lines());
    g.t.iface(BRIDGE, "bridge", "02:00:00:00:00:01");
    assert_eq!(g.b.lan_status(&lan_spec()).await.unwrap().faults, vec![LanFault::MemberMissing("eno1".into())]);
}

fn fw_plan() -> FirewallPlan {
    FirewallPlan {
        lan_ifname: BRIDGE.into(),
        dns_redirect: None,
        nat: Some(NatSpec {
            ext_ifname: PHONE_IF.into(),
            lan_cidrs: vec![(Ipv4Addr::new(192, 168, 2, 0), 24)],
            phone_net: Some((Ipv4Addr::new(10, 114, 54, 0), 24)),
            loop_guard: vec![],
            blocked: vec![],
            mac_shield: Some(vec![]),
        }),
    }
}

#[tokio::test]
async fn firewall_is_one_own_table_plus_dockers_user_chain() {
    let g = rig_with(None);
    g.r.fail("iptables -C", 1); // rules not there yet
    g.b.apply_firewall(&fw_plan()).await.unwrap();
    let l = g.r.lines();
    let nft = &l[pos(&l, "nft -f - <<< ")];
    assert!(nft.contains("table ip lanloom {") && nft.contains("masquerade") && !nft.contains("flush ruleset"));
    assert!(l.contains(&"iptables -I DOCKER-USER 1 -s 192.168.2.0/24 -j ACCEPT".to_owned()));
    assert!(l.contains(&"iptables -I DOCKER-USER 1 -d 192.168.2.0/24 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_owned()));
    assert!(!g.b.firewall_intact().await.unwrap(), "an empty table is not intact");
    g.r.reply("nft list table ip lanloom", "table ip lanloom {\n chain postrouting {\n  oifname \"x\" masquerade\n }\n}\n");
    assert!(g.b.firewall_intact().await.unwrap());
    g.r.fail("nft list table ip lanloom", 1);
    assert!(!g.b.firewall_intact().await.unwrap(), "someone deleted the table");

    g.r.clear();
    g.b.clear_firewall().await.unwrap();
    let l = g.r.lines();
    assert!(l.contains(&"nft delete table ip lanloom".to_owned()));
    assert!(l.contains(&"iptables -D DOCKER-USER -s 192.168.2.0/24 -j ACCEPT".to_owned()));
    assert!(!g.t.0.join("state/docker.journal").exists() && !g.t.0.join("state/firewall.journal").exists());

    // no Docker: its chain is never created
    let g = rig_with(None);
    g.r.fail("iptables -S DOCKER-USER", 1);
    g.b.apply_firewall(&fw_plan()).await.unwrap();
    assert!(!g.r.lines().iter().any(|l| l.starts_with("iptables -I")), "{:#?}", g.r.lines());
    assert!(g.b.restore_stock_firewall().await.is_err());
}

#[tokio::test]
async fn own_network_ports_are_lan_interfaces_of_the_firewall() {
    let g = rig_with(None);
    let mut spec = lan_spec();
    spec.wired_members.push(WiredMember {
        ifname: "eno1".into(),
        service_name: "eno1".into(),
        standalone_addr: (Ipv4Addr::new(10, 9, 0, 1), 24),
        mode: MemberAddrMode::KeepAddrWhileBridged,
    });
    g.b.attach_wired(&spec).await.unwrap();
    g.b.apply_firewall(&fw_plan()).await.unwrap();
    assert!(g.r.lines().iter().any(|l| l.contains("iifname { \\\"lanloom0\\\", \\\"eno1\\\" }") || l.contains("iifname { \"lanloom0\", \"eno1\" }")));
    assert!(!g.r.lines().iter().any(|l| l.contains("eno1 master")), "the port keeps its own network");
    g.b.restore_wired_standalone(&spec).await.unwrap();
    g.r.clear();
    g.b.apply_firewall(&fw_plan()).await.unwrap();
    assert!(!g.r.lines().iter().any(|l| l.contains("eno1")));
}

#[tokio::test]
async fn uplink_route_forwarding_and_crash_recovery() {
    let g = rig_with(None);
    g.t.phone(SERIAL, true, PHONE_IF);
    let spec = UplinkSpec { ifname: PHONE_IF.into(), addr: Ipv4Addr::new(10, 114, 54, 166), prefix: 24, gateway: Ipv4Addr::new(10, 114, 54, 200), dns: vec![], make_primary: true };
    let tok = g.b.install_uplink(&spec).await.unwrap();
    let route = "default via 10.114.54.200 dev enp0s20f0u4 metric 20";
    assert!(g.r.lines().contains(&format!("ip route replace {route}")));
    assert_eq!(std::fs::read_to_string(g.t.0.join("state/uplink.journal")).unwrap(), "enp0s20f0u4 10.114.54.200");
    g.b.remove_uplink(tok).await.unwrap();
    assert!(g.r.lines().contains(&format!("ip route del {route}")));
    assert!(!g.t.0.join("state/uplink.journal").exists());
    assert!(g.b.install_uplink(&UplinkSpec { ifname: "x y".into(), ..spec.clone() }).await.is_err());

    // forwarding: put back to what it was, never switched off for others
    assert_eq!(g.b.ip_forwarding_enabled().await.unwrap(), Some(false));
    g.b.set_ip_forwarding(true).await.unwrap();
    g.b.set_ip_forwarding(true).await.unwrap();
    assert_eq!(g.b.ip_forwarding_enabled().await.unwrap(), Some(true));
    g.b.set_ip_forwarding(false).await.unwrap();
    assert_eq!(g.b.ip_forwarding_enabled().await.unwrap(), Some(false));
    g.t.put("proc/sys/net/ipv4/ip_forward", "1\n"); // Docker had it on
    g.b.set_ip_forwarding(true).await.unwrap();
    g.b.set_ip_forwarding(false).await.unwrap();
    assert_eq!(g.b.ip_forwarding_enabled().await.unwrap(), Some(true), "it was on before us: it stays on");

    // a broker that died mid-run: the next one finds the journals and the bridge
    g.t.put("proc/sys/net/ipv4/ip_forward", "0\n");
    g.b.install_uplink(&spec).await.unwrap();
    g.b.set_ip_forwarding(true).await.unwrap();
    g.b.apply_firewall(&fw_plan()).await.unwrap();
    g.t.iface(BRIDGE, "bridge", "02:00:00:00:00:01");
    g.t.dir("sys/class/net/lanloom0/brif/eno1");
    g.t.put("state/lan.journal", r#"{"members":["eno1"],"pids":[["hostapd",4000000]]}"#);
    let next = LinuxBackend::with(g.r.clone(), g.t.sys(), paths(&g.t), (Ipv4Addr::new(192, 168, 2, 1), 24), Duration::ZERO, Duration::from_millis(5));
    g.r.clear();
    let rep = next.recover_from_crash(false).await.unwrap();
    assert!(rep.removed_stale_uplink && rep.removed_stale_anchor && rep.disabled_stale_carrier && rep.restored_wired_standalone, "{rep:?}");
    let l = g.r.lines();
    for want in [format!("ip route del {route}"), "nft delete table ip lanloom".into(), "ip link set eno1 nomaster".into(), "ip link del lanloom0".into()] {
        assert!(l.contains(&want), "missing {want}: {l:#?}");
    }
    assert_eq!(next.ip_forwarding_enabled().await.unwrap(), Some(false));
    for j in ["uplink.journal", "firewall.journal", "forwarding.journal", "lan.journal"] {
        assert!(!g.t.0.join("state").join(j).exists(), "{j} left behind");
    }
    // nothing to recover: nothing is touched
    g.t.remove("sys/class/net/lanloom0");
    g.r.clear();
    assert_eq!(next.recover_from_crash(false).await.unwrap(), RecoveryReport::default());
    assert!(g.r.lines().is_empty(), "{:#?}", g.r.lines());
}

#[tokio::test]
async fn phone_link_follows_the_kernel_interface() {
    let g = rig_with(None);
    let spec = PhoneLinkSpec::new(SERIAL);
    assert!(matches!(g.b.open_phone_link(&spec).await, Err(BackendError::NotFound(w)) if w == "phone"), "no phone");
    g.t.phone(SERIAL, false, PHONE_IF);
    assert!(g.b.open_phone_link(&spec).await.is_err(), "tethering off: nothing to open");
    g.t.phone(SERIAL, true, PHONE_IF);
    g.t.routes(&[(PHONE_IF, "10.114.54.200", 100)]);
    g.r.reply("ip -4 -o addr show dev enp0s20f0u4", "12: enp0s20f0u4    inet 10.114.54.166/24 scope global\n");
    let link = g.b.open_phone_link(&spec).await.unwrap();
    assert_eq!(link.ifname(), PHONE_IF);
    let mut rx = link.state();
    assert!(
        matches!(&*rx.borrow(), PhoneLinkState::Up { ifname, gateway, prefix: 24, .. } if ifname == PHONE_IF && *gateway == Ipv4Addr::new(10, 114, 54, 200)),
        "{:?}",
        *rx.borrow()
    );
    assert!(link.transferable_fds().unwrap().is_empty(), "the kernel moves the packets");

    // USB blink: held
    g.t.unplug_phone(PHONE_IF);
    tokio::time::timeout(Duration::from_secs(5), rx.changed()).await.unwrap().unwrap();
    assert!(matches!(&*rx.borrow(), PhoneLinkState::Holding { ifname, .. } if ifname == PHONE_IF));
    // back under another name (a different USB port): the link ends so that a fresh one is opened
    g.t.phone(SERIAL, true, "enp0s20f0u2");
    g.r.reply("ip -4 -o addr show dev enp0s20f0u2", "13: enp0s20f0u2    inet 10.114.54.166/24 scope global\n");
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while rx.changed().await.is_ok() {}
    })
    .await;
    assert!(ended.is_ok(), "the watcher ends when the interface name changes");
    g.b.close_phone_link(link).await.unwrap();
}

#[tokio::test]
async fn sources_and_tunnels() {
    let g = rig_with(None);
    assert!(g.b.wifi_uplink().is_none() && !g.b.vpn_primary_active().await.unwrap());
    g.t.routes(&[("wlo1", "192.168.1.1", 600)]);
    g.r.reply("ip -4 -o addr show dev wlo1", "3: wlo1    inet 192.168.1.23/24 scope global dynamic\n");
    assert_eq!(g.b.wifi_uplink(), Some(WifiUplink { ifname: "wlo1".into(), addr: Ipv4Addr::new(192, 168, 1, 23), prefix: 24 }));
    g.t.routes(&[("wlo1", "192.168.1.1", 600), ("tun0", "10.8.0.1", 50)]);
    assert!(g.b.vpn_primary_active().await.unwrap());
    assert_eq!(g.b.interface_bytes("eno1"), Some((1000, 2000)));
    assert!(g.b.interface_ipv4("bad name").is_empty() && g.b.interface_ipv4("nope0").is_empty());
}

#[tokio::test]
async fn power_locks_live_and_die_with_the_broker() {
    let g = rig_with(None);
    let t = g.b.hold_awake("lanloom routing; rm -rf /").unwrap();
    assert!(g.r.lines().contains(&"spawn systemd-inhibit --what=idle --who=Lanloom --why=lanloom routing rm rf  --mode=block cat".to_owned()), "{:#?}", g.r.lines());
    g.b.release_awake(t).unwrap();
    g.b.enable_lid_mode(&LidModeSpec { cutoff_percent: 20 }).await.unwrap();
    g.b.enable_lid_mode(&LidModeSpec { cutoff_percent: 20 }).await.unwrap();
    assert_eq!(g.r.lines().iter().filter(|l| l.contains("--what=handle-lid-switch")).count(), 1, "one lock, however often asked");
    g.b.disable_lid_mode().await.unwrap();
    assert_eq!(g.b.power_facts(), (None, true, false));
}
