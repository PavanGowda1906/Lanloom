//! Read-only facts from `/sys` and `/proc` (no device is ever opened, PLAN.md O-R1), plus the parsers for the
//! few command outputs the backend reads. The root is a parameter so tests run against a made-up tree.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// RNDIS communications interface class triples seen in the wild (same list as the macOS phone link).
const RNDIS_COMM: [(u8, u8, u8); 3] = [(0xE0, 0x01, 0x03), (0x02, 0x02, 0xFF), (0xEF, 0x04, 0x01)];
const ADB: (u8, u8, u8) = (0xFF, 0x42, 0x01);
/// Still image / MTP: what an Android phone shows with tethering off.
const MTP: (u8, u8, u8) = (0x06, 0x01, 0x01);

#[derive(Debug, Clone)]
pub struct Sys {
    root: PathBuf,
}

impl Default for Sys {
    fn default() -> Self {
        Self { root: PathBuf::from("/") }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub serial: String,
    pub name: String,
    /// An RNDIS interface is exposed (USB tethering is on).
    pub tethering: bool,
    /// Looks like a phone (adb or MTP interface), tethering or not.
    pub phone_like: bool,
    /// The network interface the kernel's driver created for it.
    pub ifname: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoute {
    pub ifname: String,
    pub gateway: Ipv4Addr,
    pub metric: u32,
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned())
}

fn dirs(p: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(p).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    v.sort();
    v
}

fn hex8(p: &Path) -> Option<u8> {
    u8::from_str_radix(&read(p)?, 16).ok()
}

impl Sys {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }

    fn net(&self, ifname: &str) -> PathBuf {
        self.path("sys/class/net").join(ifname)
    }

    pub fn iface_exists(&self, ifname: &str) -> bool {
        !ifname.is_empty() && self.net(ifname).exists()
    }

    pub fn ifaces(&self) -> Vec<String> {
        dirs(&self.path("sys/class/net"))
    }

    pub fn operstate(&self, ifname: &str) -> Option<String> {
        read(&self.net(ifname).join("operstate"))
    }

    pub fn mac(&self, ifname: &str) -> Option<String> {
        read(&self.net(ifname).join("address"))
    }

    pub fn is_wifi(&self, ifname: &str) -> bool {
        self.net(ifname).join("phy80211").exists() || self.net(ifname).join("wireless").exists()
    }

    /// The kernel driver behind an interface (`rndis_host`, `r8169`, …).
    pub fn driver(&self, ifname: &str) -> Option<String> {
        let link = std::fs::read_link(self.net(ifname).join("device/driver")).ok()?;
        link.file_name().and_then(|n| n.to_str()).map(str::to_owned)
    }

    /// A physical Ethernet-type port: has a device behind it, is not Wi-Fi, not a bridge.
    pub fn is_ethernet(&self, ifname: &str) -> bool {
        let d = self.net(ifname);
        d.join("device").exists()
            && read(&d.join("type")).as_deref() == Some("1")
            && !self.is_wifi(ifname)
            && !d.join("bridge").exists()
    }

    /// Interfaces enslaved to a bridge.
    pub fn bridge_members(&self, bridge: &str) -> Vec<String> {
        dirs(&self.net(bridge).join("brif"))
    }

    /// (bytes in, bytes out) since the interface was created.
    pub fn bytes(&self, ifname: &str) -> Option<(u64, u64)> {
        let s = self.net(ifname).join("statistics");
        Some((read(&s.join("rx_bytes"))?.parse().ok()?, read(&s.join("tx_bytes"))?.parse().ok()?))
    }

    /// USB devices with a serial number that are, or could be, a tethering phone. Reads sysfs attributes only.
    pub fn usb_devices(&self) -> Vec<UsbDevice> {
        let base = self.path("sys/bus/usb/devices");
        let mut out = Vec::new();
        for dev in dirs(&base) {
            if dev.contains(':') || dev.starts_with("usb") {
                continue; // interfaces and root hubs
            }
            let d = base.join(&dev);
            let Some(serial) = read(&d.join("serial")).filter(|s| !s.is_empty()) else { continue };
            let (mut tethering, mut phone_like, mut ifname) = (false, false, None);
            for intf in dirs(&d).into_iter().filter(|n| n.starts_with(&format!("{dev}:"))) {
                let i = d.join(&intf);
                let (Some(c), Some(s), Some(p)) =
                    (hex8(&i.join("bInterfaceClass")), hex8(&i.join("bInterfaceSubClass")), hex8(&i.join("bInterfaceProtocol")))
                else {
                    continue;
                };
                if RNDIS_COMM.contains(&(c, s, p)) {
                    tethering = true;
                    if ifname.is_none() {
                        ifname = dirs(&i.join("net")).into_iter().next();
                    }
                }
                if (c, s, p) == ADB || (c, s, p) == MTP {
                    phone_like = true;
                }
            }
            if !tethering && !phone_like {
                continue;
            }
            let name = match (read(&d.join("manufacturer")), read(&d.join("product"))) {
                (Some(m), Some(p)) if !p.starts_with(&m) => format!("{m} {p}"),
                (_, Some(p)) => p,
                (Some(m), None) => m,
                (None, None) => serial.clone(),
            };
            out.push(UsbDevice { serial, name, tethering, phone_like, ifname });
        }
        out
    }

    /// IPv4 default routes in the main table (`/proc/net/route`).
    pub fn default_routes(&self) -> Vec<DefaultRoute> {
        read(&self.path("proc/net/route")).map(|t| parse_default_routes(&t)).unwrap_or_default()
    }

    /// The neighbour table: (interface, IPv4, MAC) of complete entries.
    pub fn arp(&self) -> Vec<(String, Ipv4Addr, [u8; 6])> {
        read(&self.path("proc/net/arp")).map(|t| parse_arp(&t)).unwrap_or_default()
    }

    pub fn ip_forward(&self) -> Option<bool> {
        read(&self.path("proc/sys/net/ipv4/ip_forward")).map(|v| v != "0")
    }

    pub fn set_ip_forward(&self, on: bool) -> std::io::Result<()> {
        std::fs::write(self.path("proc/sys/net/ipv4/ip_forward"), if on { "1\n" } else { "0\n" })
    }

    /// (battery percent, on external power). No battery = a desktop: always "on AC".
    pub fn power(&self) -> (Option<u8>, bool) {
        let base = self.path("sys/class/power_supply");
        let (mut battery, mut online) = (None, false);
        for s in dirs(&base) {
            let d = base.join(&s);
            match read(&d.join("type")).as_deref() {
                Some("Battery") if read(&d.join("scope")).as_deref() != Some("Device") => {
                    if battery.is_none() {
                        battery = read(&d.join("capacity")).and_then(|c| c.parse::<u8>().ok()).map(|c| c.min(100));
                    }
                }
                Some("Mains" | "USB" | "USB_C" | "USB_PD" | "Wireless") => {
                    online |= read(&d.join("online")).as_deref() == Some("1");
                }
                _ => {}
            }
        }
        (battery, battery.is_none() || online)
    }

    /// uid of the user at the local console (the active session on seat0), from logind's seat file.
    pub fn console_uid(&self) -> Option<u32> {
        parse_seat_uid(&read(&self.path("run/systemd/seats/seat0"))?)
    }
}

pub fn parse_seat_uid(text: &str) -> Option<u32> {
    text.lines().find_map(|l| l.strip_prefix("ACTIVE_UID=")).and_then(|v| v.trim().parse().ok())
}

pub fn parse_default_routes(text: &str) -> Vec<DefaultRoute> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        // Iface Destination Gateway Flags RefCnt Use Metric Mask …
        if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" {
            continue;
        }
        let (Ok(gw), Ok(flags), Ok(metric)) = (u32::from_str_radix(f[2], 16), u16::from_str_radix(f[3], 16), f[6].parse()) else {
            continue;
        };
        if flags & 0x1 == 0 {
            continue; // not up
        }
        // the kernel prints the address in host byte order of a network-order word: swap it back
        out.push(DefaultRoute { ifname: f[0].to_owned(), gateway: Ipv4Addr::from(gw.swap_bytes()), metric });
    }
    out
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0;
    for p in s.split(':') {
        if n == 6 || p.len() != 2 {
            return None;
        }
        out[n] = u8::from_str_radix(p, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

pub fn parse_arp(text: &str) -> Vec<(String, Ipv4Addr, [u8; 6])> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        // IP address, HW type, Flags, HW address, Mask, Device
        if f.len() < 6 || u8::from_str_radix(f[2].trim_start_matches("0x"), 16).map(|fl| fl & 0x2 == 0).unwrap_or(true) {
            continue; // incomplete entry
        }
        if let (Ok(ip), Some(mac)) = (f[0].parse(), parse_mac(f[3]))
            && mac != [0; 6]
        {
            out.push((f[5].to_owned(), ip, mac));
        }
    }
    out
}

/// `ip -4 -o addr show`: (interface, address, prefix) per line.
pub fn parse_ip_addrs(text: &str) -> Vec<(String, Ipv4Addr, u8)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // "12: enp0s20f0u4    inet 10.114.54.166/24 brd … scope global …"
        let Some(i) = f.iter().position(|w| *w == "inet") else { continue };
        let (Some(ifname), Some(cidr)) = (f.get(1), f.get(i + 1)) else { continue };
        let Some((a, p)) = cidr.split_once('/') else { continue };
        if let (Ok(a), Ok(p)) = (a.parse(), p.parse()) {
            out.push((ifname.trim_end_matches(':').to_owned(), a, p));
        }
    }
    out
}

/// `bridge -s fdb show br X`: learned (not permanent) entries as (MAC, port, seconds since last seen).
pub fn parse_fdb(text: &str) -> Vec<([u8; 6], String, u32)> {
    let mut out: Vec<([u8; 6], String, u32)> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.contains(&"permanent") || f.contains(&"self") {
            continue;
        }
        let (Some(mac), Some(d)) = (f.first().and_then(|m| parse_mac(m)), f.iter().position(|w| *w == "dev")) else { continue };
        let Some(port) = f.get(d + 1) else { continue };
        if mac[0] & 1 == 1 {
            continue; // multicast
        }
        // "used <since used>/<since updated>": the second is when traffic from it was last seen
        let idle = f
            .iter()
            .position(|w| *w == "used")
            .and_then(|i| f.get(i + 1))
            .and_then(|u| u.split_once('/'))
            .and_then(|(_, upd)| upd.parse().ok())
            .unwrap_or(0);
        if !out.iter().any(|e| e.0 == mac) {
            out.push((mac, (*port).to_owned(), idle));
        }
    }
    out
}

/// `iw dev X link`: the frequency (MHz) of the network the interface is connected to.
pub fn parse_link_freq(text: &str) -> Option<u32> {
    if !text.trim_start().starts_with("Connected") {
        return None;
    }
    let v = text.lines().find_map(|l| l.trim().strip_prefix("freq:"))?.trim();
    v.split('.').next()?.parse().ok()
}

/// `iw reg get`: the first two-letter country (not the world domain "00").
pub fn parse_country(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("country "))
        .filter_map(|r| r.split(':').next())
        .map(str::trim)
        .find(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()))
        .map(str::to_owned)
}

/// `resolvectl dns IF`: the IPv4 servers on the line.
pub fn parse_resolvectl_dns(text: &str) -> Vec<Ipv4Addr> {
    text.split_once("):").map(|(_, r)| r).unwrap_or(text).split_whitespace().filter_map(|w| w.parse().ok()).collect()
}

#[cfg(test)]
pub mod testtree {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    /// A scratch `/` for one test.
    pub struct Tree(pub PathBuf);

    impl Default for Tree {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Tree {
        pub fn new() -> Self {
            let p = std::env::temp_dir().join(format!("lanloom-linux-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tree(p)
        }
        pub fn sys(&self) -> Sys {
            Sys::at(&self.0)
        }
        pub fn put(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        pub fn dir(&self, rel: &str) {
            std::fs::create_dir_all(self.0.join(rel)).unwrap();
        }
        pub fn remove(&self, rel: &str) {
            let p = self.0.join(rel);
            let _ = std::fs::remove_dir_all(&p);
            let _ = std::fs::remove_file(&p);
        }
        /// A network interface: `kind` is "eth", "wifi" or "bridge".
        pub fn iface(&self, name: &str, kind: &str, mac: &str) {
            let b = format!("sys/class/net/{name}");
            self.put(&format!("{b}/address"), mac);
            self.put(&format!("{b}/operstate"), "up");
            self.put(&format!("{b}/type"), "1");
            self.put(&format!("{b}/statistics/rx_bytes"), "1000");
            self.put(&format!("{b}/statistics/tx_bytes"), "2000");
            match kind {
                "wifi" => {
                    self.dir(&format!("{b}/phy80211"));
                    self.dir(&format!("{b}/device"));
                }
                "bridge" => {
                    self.dir(&format!("{b}/bridge"));
                    self.dir(&format!("{b}/brif"));
                }
                _ => self.dir(&format!("{b}/device")),
            }
        }
        /// An Android phone on USB port `3-4`; with tethering it has an RNDIS pair and the interface `ifname`.
        pub fn phone(&self, serial: &str, tethering: bool, ifname: &str) {
            let d = "sys/bus/usb/devices/3-4";
            self.remove(d);
            self.put(&format!("{d}/serial"), serial);
            self.put(&format!("{d}/manufacturer"), "Nothing");
            self.put(&format!("{d}/product"), "A001");
            let intf = |n: u8, c: &str, s: &str, p: &str| {
                let i = format!("{d}/3-4:1.{n}");
                self.put(&format!("{i}/bInterfaceClass"), c);
                self.put(&format!("{i}/bInterfaceSubClass"), s);
                self.put(&format!("{i}/bInterfaceProtocol"), p);
            };
            if tethering {
                intf(0, "e0", "01", "03");
                intf(1, "0a", "00", "00");
                intf(2, "ff", "42", "01");
                self.dir(&format!("{d}/3-4:1.0/net/{ifname}"));
                self.iface(ifname, "eth", "46:a6:4d:cd:a9:f7");
            } else {
                intf(0, "06", "01", "01");
                intf(1, "ff", "42", "01");
                self.remove(&format!("sys/class/net/{ifname}"));
            }
        }
        pub fn unplug_phone(&self, ifname: &str) {
            self.remove("sys/bus/usb/devices/3-4");
            self.remove(&format!("sys/class/net/{ifname}"));
        }
        pub fn routes(&self, rows: &[(&str, &str, u32)]) {
            let mut t = String::from("Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n");
            for (ifn, gw, metric) in rows {
                let g: Ipv4Addr = gw.parse().unwrap();
                t.push_str(&format!("{ifn}\t00000000\t{:08X}\t0003\t0\t0\t{metric}\t00000000\t0\t0\t0\n", u32::from(g).swap_bytes()));
            }
            self.put("proc/net/route", &t);
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testtree::Tree;
    use super::*;

    #[test]
    fn finds_the_tethering_phone_without_opening_it() {
        let t = Tree::new();
        t.phone("00209657B001161", true, "enp0s20f0u4");
        // a USB Ethernet adapter and a keyboard are not phones
        t.put("sys/bus/usb/devices/1-2/serial", "ADAPTER1");
        t.put("sys/bus/usb/devices/1-2/1-2:1.0/bInterfaceClass", "02");
        t.put("sys/bus/usb/devices/1-2/1-2:1.0/bInterfaceSubClass", "06");
        t.put("sys/bus/usb/devices/1-2/1-2:1.0/bInterfaceProtocol", "00");
        t.put("sys/bus/usb/devices/usb1/serial", "0000:00:14.0");
        let d = t.sys().usb_devices();
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].serial, "00209657B001161");
        assert_eq!(d[0].name, "Nothing A001");
        assert!(d[0].tethering && d[0].phone_like);
        assert_eq!(d[0].ifname.as_deref(), Some("enp0s20f0u4"));

        t.phone("00209657B001161", false, "enp0s20f0u4");
        let d = t.sys().usb_devices();
        assert!(!d[0].tethering && d[0].phone_like && d[0].ifname.is_none(), "tethering off: still a phone");
    }

    #[test]
    fn interface_kinds() {
        let t = Tree::new();
        t.iface("eno1", "eth", "24:fb:e3:3b:94:6d");
        t.iface("wlo1", "wifi", "c6:ac:11:d1:5f:fd");
        t.iface("lanloom0", "bridge", "02:00:00:00:00:01");
        t.dir("sys/class/net/lanloom0/brif/eno1");
        let s = t.sys();
        assert!(s.is_ethernet("eno1") && !s.is_ethernet("wlo1") && !s.is_ethernet("lanloom0") && !s.is_ethernet("nope"));
        assert!(s.is_wifi("wlo1") && !s.is_wifi("eno1"));
        assert_eq!(s.bridge_members("lanloom0"), vec!["eno1"]);
        assert_eq!(s.bytes("eno1"), Some((1000, 2000)));
        assert_eq!(s.bytes("nope"), None);
    }

    #[test]
    fn default_routes_and_gateway_byte_order() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                    enp0s20f0u4\t00000000\tC836720A\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                    enp0s20f0u4\t0036720A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        let r = parse_default_routes(text);
        assert_eq!(r, vec![DefaultRoute { ifname: "enp0s20f0u4".into(), gateway: Ipv4Addr::new(10, 114, 54, 200), metric: 100 }]);
        let t = Tree::new();
        t.routes(&[("wlo1", "192.168.1.1", 600)]);
        assert_eq!(t.sys().default_routes()[0].gateway, Ipv4Addr::new(192, 168, 1, 1));
    }

    #[test]
    fn command_output_parsers() {
        let a = parse_ip_addrs(
            "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n12: enp0s20f0u4    inet 10.114.54.166/24 brd 10.114.54.255 scope global dynamic\n",
        );
        assert_eq!(a[1], ("enp0s20f0u4".to_owned(), Ipv4Addr::new(10, 114, 54, 166), 24));
        let f = parse_fdb(
            "02:ac:11:d1:5f:fd dev lanloomap0 vlan 1 used 0/0 master lanloom0 permanent\n\
             a2:0b:c3:04:e5:06 dev lanloomap0 used 12/3 master lanloom0\n\
             33:33:00:00:00:01 dev lanloom0 self permanent\n\
             10:20:30:40:50:60 dev eno1 used 100/40 master lanloom0 \n",
        );
        assert_eq!(f, vec![([0xa2, 0x0b, 0xc3, 0x04, 0xe5, 0x06], "lanloomap0".to_owned(), 3), ([0x10, 0x20, 0x30, 0x40, 0x50, 0x60], "eno1".to_owned(), 40)]);
        assert_eq!(parse_link_freq("Connected to aa:bb:cc:dd:ee:ff (on wlo1)\n\tSSID: home\n\tfreq: 5180.0\n"), Some(5180));
        assert_eq!(parse_link_freq("Not connected.\n"), None);
        assert_eq!(parse_country("global\ncountry 00: DFS-UNSET\n\nphy#0\ncountry IN: DFS-JP\n").as_deref(), Some("IN"));
        assert_eq!(parse_country("country 00: DFS-UNSET\n"), None);
        assert_eq!(
            parse_resolvectl_dns("Link 12 (enp0s20f0u4): 10.114.54.200 2409:40f2:205e:f67a::48\n"),
            vec![Ipv4Addr::new(10, 114, 54, 200)]
        );
        let arp = parse_arp(
            "IP address       HW type     Flags       HW address            Mask     Device\n\
             192.168.2.17     0x1         0x2         a2:0b:c3:04:e5:06     *        lanloom0\n\
             192.168.2.99     0x1         0x0         00:00:00:00:00:00     *        lanloom0\n",
        );
        assert_eq!(arp, vec![("lanloom0".to_owned(), Ipv4Addr::new(192, 168, 2, 17), [0xa2, 0x0b, 0xc3, 0x04, 0xe5, 0x06])]);
        assert_eq!(parse_seat_uid("# private\nIS_SEAT0=1\nACTIVE=1\nACTIVE_UID=1000\n"), Some(1000));
        assert_eq!(parse_seat_uid("IS_SEAT0=1\n"), None);
    }

    #[test]
    fn power_supply() {
        let t = Tree::new();
        assert_eq!(t.sys().power(), (None, true), "desktop: no battery");
        t.put("sys/class/power_supply/BAT0/type", "Battery");
        t.put("sys/class/power_supply/BAT0/capacity", "57");
        t.put("sys/class/power_supply/AC/type", "Mains");
        t.put("sys/class/power_supply/AC/online", "0");
        // a wireless mouse's battery is not this machine's
        t.put("sys/class/power_supply/hidpp_battery_0/type", "Battery");
        t.put("sys/class/power_supply/hidpp_battery_0/scope", "Device");
        t.put("sys/class/power_supply/hidpp_battery_0/capacity", "5");
        assert_eq!(t.sys().power(), (Some(57), false));
        t.put("sys/class/power_supply/AC/online", "1");
        assert_eq!(t.sys().power(), (Some(57), true));
    }
}
