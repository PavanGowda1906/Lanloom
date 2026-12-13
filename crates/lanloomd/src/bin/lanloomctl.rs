//! lanloomctl: command-line control of the broker (the menu-bar app's job on macOS; the way to use Lanloom on
//! Linux). Talks the same length-prefixed JSON protocol over the control socket (PLAN.md §5.1).

#[cfg(not(unix))]
fn main() {
    eprintln!("lanloomctl: Unix only");
    std::process::exit(1);
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match ctl::run(args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lanloomctl: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(unix)]
mod ctl {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use router_core::config::{Config, UplinkSource};
    use router_core::faults::{Fault, RouterState};
    use router_core::ipc::{Decoder, RepairKind, Request, Response, Secret, Status, encode};

    const USAGE: &str = "\
usage: lanloomctl [--config FILE] <command>

  status                      what is going on (the default)
  watch                       print the status line whenever something changes
  json                        the full status as JSON
  on | off                    routing on / off
  sharing on <port>...        share the internet to these ports (the Wi-Fi interface = the hotspot)
  sharing off                 stop sharing (this machine stays online through the phone)
  ports                       ports that can be shared to
  hotspot [--ssid NAME] [--password PASS | --password-stdin] [--channel N] [--security wpa2|mixed|wpa3]
                              show or change the hotspot
  devices                     devices on the LAN
  block <mac> | unblock <mac> a device's internet access
  name <mac> [NAME]           name a device (no name = what it calls itself)
  source auto|phone|wifi      where the internet comes from
  lid on|off                  keep running with the lid closed
  repair                      re-apply everything
";

    struct Conn {
        s: UnixStream,
        d: Decoder,
    }

    impl Conn {
        fn open(path: &str) -> Result<Self, String> {
            let s = UnixStream::connect(path).map_err(|e| match e.kind() {
                std::io::ErrorKind::PermissionDenied => {
                    format!("{path}: permission denied (the router is controlled by the user at the console, or root: try sudo)")
                }
                _ => format!("the Lanloom service is not reachable on {path}: {e}"),
            })?;
            s.set_read_timeout(Some(Duration::from_secs(90))).map_err(|e| e.to_string())?;
            Ok(Self { s, d: Decoder::default() })
        }

        fn recv(&mut self) -> Result<Response, String> {
            let mut buf = [0u8; 8192];
            loop {
                if let Some(r) = self.d.next_msg::<Response>().map_err(|e| e.to_string())? {
                    return Ok(r);
                }
                let n = self.s.read(&mut buf).map_err(|e| format!("reading the answer: {e}"))?;
                if n == 0 {
                    return Err("the service closed the connection".into());
                }
                self.d.feed(&buf[..n]);
            }
        }

        fn call(&mut self, req: &Request) -> Result<Response, String> {
            self.s.write_all(&encode(req).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            match self.recv()? {
                Response::Error { message, .. } => Err(message),
                r => Ok(r),
            }
        }

        fn status(&mut self) -> Result<Status, String> {
            match self.call(&Request::GetStatus)? {
                Response::Status(s) | Response::Event(s) => Ok(s),
                other => Err(format!("unexpected answer: {other:?}")),
            }
        }

        fn mutate(&mut self, req: &Request) -> Result<(), String> {
            self.call(req).map(|_| ())
        }
    }

    fn fault_text(f: &Fault) -> String {
        match f {
            Fault::PhoneAbsent => "No phone on USB.".into(),
            Fault::PhoneTetheringOff => "The phone's USB tethering is off (phone: Settings › Hotspot & tethering).".into(),
            Fault::PhoneLinkHolding => "The phone link dropped for a moment; holding on.".into(),
            Fault::PhoneInUse(by) => format!("The phone is in use by {by}."),
            Fault::PhoneLinkError(e) => format!("Phone link: {e}"),
            Fault::SharingOff => "Sharing is off (lanloomctl sharing on <port>).".into(),
            Fault::MemberMissing(m) => format!("Not running on the LAN: {m} (retrying)."),
            Fault::FirewallTampered => "The firewall table was changed by something else; re-applied.".into(),
            Fault::DnsPortBusy(pid) => format!("DNS port in use by pid {pid}."),
            Fault::BatteryCutoff => "Lid-closed mode ended: battery low.".into(),
            Fault::ThermalRevert => "Lid-closed mode ended: the machine is hot.".into(),
            Fault::VpnActive => "A VPN owns this machine's route; shared devices still use the phone.".into(),
            Fault::NoWifiUplink => "Source is Wi-Fi, but this machine is not connected to a Wi-Fi network.".into(),
            Fault::BackendError(e) => e.clone(),
            other => format!("{other:?}"),
        }
    }

    fn bytes(n: u64) -> String {
        match n {
            0..=999_999 => format!("{:.0} kB", n as f64 / 1e3),
            1_000_000..=999_999_999 => format!("{:.1} MB", n as f64 / 1e6),
            _ => format!("{:.2} GB", n as f64 / 1e9),
        }
    }

    fn rate(bps: u64) -> String {
        if bps >= 1_000_000 { format!("{:.1} Mbit/s", bps as f64 / 1e6) } else { format!("{:.0} kbit/s", bps as f64 / 1e3) }
    }

    fn print_status(s: &Status) {
        let state = match &s.state {
            Some(RouterState::Off) | None => "off",
            Some(RouterState::Starting) => "starting",
            Some(RouterState::Running) => "running",
            Some(RouterState::Degraded(_)) => "needs attention",
            Some(RouterState::Stopping) => "stopping",
        };
        println!("Routing:   {} ({state})", if s.enabled { "on" } else { "off" });
        let phone = match (&s.phone, &s.phone_name) {
            (Some(p), name) if p.holding => format!("{} — link dropped, holding ({})", name.as_deref().unwrap_or("phone"), p.ifname),
            (Some(p), name) => format!("{} — {} on {}, gateway {}", name.as_deref().unwrap_or("phone"), p.addr, p.ifname, p.gateway),
            (None, _) if s.phones.iter().any(|p| !p.tethering) => "USB tethering is off".into(),
            (None, _) => "not connected".into(),
        };
        println!("Phone:     {phone}");
        println!("Internet:  {}", match s.active_source.as_deref() {
            Some("phone") => "from the phone",
            Some("wifi") => "from this machine's Wi-Fi",
            _ => "none",
        });
        let shared: Vec<&str> = s.sharing_ports.iter().filter(|p| p.shared).map(|p| p.ifname.as_str()).collect();
        let sharing = match s.sharing_on {
            _ if s.sharing_applying => "applying…".to_owned(),
            Some(true) if shared.is_empty() => "on, no port chosen (lanloomctl sharing on <port>)".to_owned(),
            Some(true) => format!("on → {}", shared.join(", ")),
            _ => "off".to_owned(),
        };
        println!("Sharing:   {sharing}");
        if let Some(e) = &s.sharing_error {
            println!("           last change failed: {e}");
        }
        if let Some(h) = &s.hotspot {
            let on = s.lan.as_ref().is_some_and(|l| l.ap_active);
            println!("Hotspot:   “{}”, {}, channel {} — {}", h.ssid, h.security, h.channel, if on { "on air" } else { "not on air" });
        }
        let online = s.devices.iter().filter(|d| d.online).count();
        println!("Devices:   {online} online, {} known", s.devices.len());
        if let Some(t) = &s.traffic {
            println!("Speed:     ↓ {}  ↑ {}", rate(t.mobile_down_bps), rate(t.mobile_up_bps));
            println!("Data:      {} today, {} this month", bytes(t.today_mobile_bytes), bytes(t.month_mobile_bytes));
        }
        if s.lid_mode {
            println!("Lid mode:  on");
        }
        for f in &s.faults {
            println!("  ! {}", fault_text(f));
        }
    }

    fn print_devices(s: &Status) {
        if s.devices.is_empty() {
            println!("No devices yet.");
            return;
        }
        println!("{:<24} {:<16} {:<18} STATE", "NAME", "ADDRESS", "MAC");
        for d in &s.devices {
            let mut state = vec![if d.online { "online" } else { "away" }, if d.wired { "wired" } else { "wifi" }];
            if d.blocked {
                state.push("blocked");
            }
            println!("{:<24} {:<16} {:<18} {}", d.name, d.ip.as_deref().unwrap_or("-"), d.mac, state.join(", "));
        }
    }

    fn security_name(s: &str) -> Result<&'static str, String> {
        match s.to_ascii_lowercase().as_str() {
            "wpa2" => Ok("WPA2 Personal"),
            "mixed" | "wpa2/wpa3" => Ok("WPA2/WPA3 Personal"),
            "wpa3" => Ok("WPA3 Personal"),
            _ => Err(format!("security {s:?}: use wpa2, mixed or wpa3")),
        }
    }

    fn hotspot(c: &mut Conn, args: &[String]) -> Result<(), String> {
        let st = c.status()?;
        let cur = st.hotspot.clone().ok_or("the hotspot's settings are not readable (are you the user at the console, or root?)")?;
        if args.is_empty() {
            println!("Name:      {}\nSecurity:  {}\nChannel:   {} (when this machine's Wi-Fi is connected, the hotspot uses that network's channel)", cur.ssid, cur.security, cur.channel);
            return Ok(());
        }
        let (mut ssid, mut channel, mut security, mut password) = (cur.ssid, cur.channel, cur.security, None);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut val = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
            match a.as_str() {
                "--ssid" => ssid = val("--ssid")?,
                "--password" => password = Some(val("--password")?),
                "--password-stdin" => {
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
                    password = Some(line.trim_end_matches(['\n', '\r']).to_owned());
                }
                "--channel" => channel = val("--channel")?.parse().map_err(|_| "--channel needs a number")?,
                "--security" => security = security_name(&val("--security")?)?.to_owned(),
                other => return Err(format!("unknown option {other}\n\n{USAGE}")),
            }
        }
        c.mutate(&Request::SetHotspot { ssid, channel, security, password: password.map(Secret) })?;
        println!("Hotspot settings saved.");
        Ok(())
    }

    fn on_off(v: Option<&String>, what: &str) -> Result<bool, String> {
        match v.map(String::as_str) {
            Some("on") => Ok(true),
            Some("off") => Ok(false),
            _ => Err(format!("{what} on|off")),
        }
    }

    pub fn run(mut args: Vec<String>) -> Result<(), String> {
        let mut config = None;
        if args.first().map(String::as_str) == Some("--config") {
            if args.len() < 2 {
                return Err("--config needs a file".into());
            }
            config = Some(args.remove(1));
            args.remove(0);
        }
        let cmd = args.first().cloned().unwrap_or_else(|| "status".into());
        if matches!(cmd.as_str(), "help" | "-h" | "--help") {
            print!("{USAGE}");
            return Ok(());
        }
        let path = config.unwrap_or_else(|| if cfg!(target_os = "linux") { lanloomd::LINUX_CONFIG.into() } else { "/Library/Application Support/Lanloom/config.toml".into() });
        let cfg = if std::path::Path::new(&path).exists() { Config::load(std::path::Path::new(&path)).map_err(|e| format!("{path}: {e}"))? } else { Config::default() };
        // Reading works for everyone on the status socket (others see only whether the router runs); changes and
        // the full picture need the control socket.
        let open = |mutating: bool| match Conn::open(&cfg.ipc.ctl_socket) {
            Ok(c) => Ok(c),
            Err(e) if mutating => Err(e),
            Err(_) => Conn::open(&cfg.ipc.status_socket),
        };
        let rest = &args[args.len().min(1)..];
        match cmd.as_str() {
            "status" => print_status(&open(false)?.status()?),
            "json" => println!("{}", serde_json::to_string_pretty(&open(false)?.status()?).map_err(|e| e.to_string())?),
            "devices" => print_devices(&open(false)?.status()?),
            "ports" => {
                for p in open(false)?.status()?.sharing_ports {
                    let mut notes = vec![p.name.clone()];
                    if p.shared {
                        notes.push("shared".into());
                    }
                    if !p.present {
                        notes.push("unplugged".into());
                    }
                    println!("{:<16} {}", p.ifname, notes.join(", "));
                }
            }
            "watch" => {
                let mut c = open(false)?;
                c.s.set_read_timeout(None).map_err(|e| e.to_string())?;
                c.s.write_all(&encode(&Request::Subscribe).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                let mut last = String::new();
                loop {
                    if let Response::Status(s) | Response::Event(s) = c.recv()? {
                        let line = lanloomd::status_line(&s);
                        if line != last {
                            println!("{line}");
                            last = line;
                        }
                    }
                }
            }
            "on" | "off" => {
                open(true)?.mutate(&Request::SetEnabled { enabled: cmd == "on" })?;
                println!("Routing {cmd}.");
            }
            "sharing" => {
                let on = on_off(rest.first(), "sharing")?;
                let mut c = open(true)?;
                let ports: Vec<String> = rest[1..].to_vec();
                let ports = if on && ports.is_empty() {
                    // "sharing on" alone: the ports chosen last time
                    c.status()?.sharing_ports.into_iter().filter(|p| p.shared).map(|p| p.ifname).collect()
                } else {
                    ports
                };
                c.mutate(&Request::SetSharing { enabled: on, ports })?;
                // the change runs in the background: wait for its result
                for _ in 0..120 {
                    std::thread::sleep(Duration::from_millis(500));
                    let s = c.status()?;
                    if !s.sharing_applying {
                        return match s.sharing_error {
                            Some(e) => Err(e),
                            None => {
                                println!("Sharing {}.", if on { "on" } else { "off" });
                                Ok(())
                            }
                        };
                    }
                }
                return Err("still applying; see lanloomctl status".into());
            }
            "hotspot" => hotspot(&mut open(true)?, rest)?,
            "block" | "unblock" => {
                let mac = rest.first().ok_or("which device? (lanloomctl devices)")?.clone();
                open(true)?.mutate(&Request::SetDeviceBlocked { mac, blocked: cmd == "block" })?;
            }
            "name" => {
                let mac = rest.first().ok_or("which device? (lanloomctl devices)")?.clone();
                let name = (rest.len() > 1).then(|| rest[1..].join(" "));
                open(true)?.mutate(&Request::SetDeviceName { mac, name })?;
            }
            "source" => {
                let source = match rest.first().map(String::as_str) {
                    Some("auto") => UplinkSource::Auto,
                    Some("phone") => UplinkSource::Phone,
                    Some("wifi") => UplinkSource::Wifi,
                    _ => return Err("source auto|phone|wifi".into()),
                };
                let mut c = open(true)?;
                let mut settings = c.status()?.settings.ok_or("the settings are not readable")?;
                settings.uplink_source = source;
                c.mutate(&Request::SetSettings { settings })?;
            }
            "lid" => {
                let enabled = on_off(rest.first(), "lid")?;
                open(true)?.mutate(&Request::SetLidMode { enabled })?;
            }
            "repair" => open(true)?.mutate(&Request::Repair { action: RepairKind::All })?,
            other => return Err(format!("unknown command {other}\n\n{USAGE}")),
        }
        Ok(())
    }
}
