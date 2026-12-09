//! Broker → data plane handoff with the real binary: DNS sockets passed over SCM_RIGHTS at fd 3, Init message,
//! local zone answered, phone-DNS update accepted, clean shutdown. Unprivileged (drop_privileges is a no-op).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::net::{Ipv4Addr, UdpSocket};
use std::str::FromStr;
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, Query};
use hickory_proto::rr::{Name, RData, RecordType};
use lanloomd::dpctl::DataplaneProc;
use router_core::config::Config;
use router_core::supervisor::DataPlane;

#[test]
fn dataplane_serves_dns_on_passed_socket() {
    let mut cfg = Config::default();
    cfg.dns.listen = Ipv4Addr::LOCALHOST;
    cfg.dns.port = 0;
    cfg.dns.fallback_port = 0;
    cfg.dns.upstreams = vec![]; // local zone only, no network
    cfg.dns.local_records = vec![router_core::config::LocalRecord { name: "deb".into(), addr: Ipv4Addr::new(192, 168, 2, 250) }];
    cfg.dataplane.binary = env!("CARGO_BIN_EXE_lanloom-dataplane").into();
    let mut dp = DataplaneProc::new(cfg);
    let mut q = Message::new();
    q.set_id(7);
    q.set_message_type(MessageType::Query);
    q.add_query(Query::query(Name::from_str("deb.lan.").unwrap(), RecordType::A));
    let c = UdpSocket::bind("127.0.0.1:0").unwrap();
    c.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    // Seen here on the first launch of a freshly linked, unsigned binary: every UDP recv fails with EINVAL, while the
    // next launch of the same binary is fine. Suspected (not proven) cause: the Application Firewall, which is on for
    // this Mac. So one respawn is allowed; production installs sign the binary and allow it (scripts/install.sh).
    let mut answer = None;
    let mut port = 0;
    for launch in 1..=2 {
        let o = dp.ensure(&mut || Ok(Vec::new()));
        assert!(o.running && o.error.is_none(), "{o:?}");
        port = o.dns_port.expect("dns port");
        eprintln!("handoff test: data plane DNS on 127.0.0.1:{port} (launch {launch})");
        assert_ne!(port, 0);
        dp.set_phone_dns(vec![Ipv4Addr::new(10, 136, 188, 61)]);
        for _ in 0..20 {
            c.send_to(&q.to_vec().unwrap(), ("127.0.0.1", port)).unwrap();
            let mut b = [0u8; 512];
            if let Ok(n) = c.recv(&mut b) {
                answer = Some(Message::from_vec(&b[..n]).unwrap());
                break;
            }
        }
        if answer.is_some() {
            break;
        }
        dp.stop();
    }
    let Some(m) = answer else {
        let who = std::process::Command::new("lsof").args(["-nP", &format!("-iUDP:{port}")]).output();
        let who = who.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        panic!("data plane did not answer on 127.0.0.1:{port} after a respawn; UDP holders:\n{who}");
    };
    let ips: Vec<Ipv4Addr> = m.answers().iter().filter_map(|r| if let RData::A(a) = r.data() { Some(a.0) } else { None }).collect();
    assert_eq!(ips, vec![Ipv4Addr::new(192, 168, 2, 250)]);
    dp.stop();
}
