//! Broken and hostile data for the broker's own parsers: messages from other programs on the Mac, and the lease file
//! (device names in it come straight from the devices). Seeded, so a failure repeats. GARBAGE_ROUNDS=n for more.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use router_core::devices;
use router_core::ipc::{Decoder, FrameError, MAX_FRAME, RepairKind, Request, Secret, encode};
use router_core::leases;

fn rounds() -> u64 {
    std::env::var("GARBAGE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(40_000)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn damage(&mut self, b: &mut Vec<u8>) {
        for _ in 0..=self.below(3) {
            let at = self.below(b.len());
            match self.below(5) {
                _ if b.is_empty() => return,
                0 => b[at] ^= 1 << self.below(8),
                1 => b[at] = self.next() as u8,
                2 => b.truncate(at),
                3 => drop(b.drain(at..(at + 1 + self.below(6)).min(b.len()))),
                _ => {
                    let part = b[at..].to_vec();
                    b.extend_from_slice(&part);
                }
            }
        }
    }
}

fn requests() -> Vec<Request> {
    vec![
        Request::Hello { version: 1 },
        Request::Heartbeat,
        Request::SetEnabled { enabled: true },
        Request::Repair { action: RepairKind::All },
        Request::SetDeviceName { mac: "02:4f:52:24:37:01".into(), name: Some("J6 \u{1F6F0} \"x\"\n".into()) },
        Request::SetHotspot { ssid: "void".into(), channel: 6, security: "WPA2".into(), password: Some(Secret("not-a-real-one".into())) },
        Request::SetSharing { enabled: true, ports: vec!["Wi-Fi".into(), "USB 10/100 LAN".into()] },
        Request::GetStatus,
    ]
}

/// Messages arrive whole however the bytes are cut, up to the first damaged one.
#[test]
fn messages_in_any_pieces_and_damaged() {
    let (mut r, all) = (Rng(1), requests());
    for round in 0..rounds() / 10 {
        let mut d = Decoder::default();
        let (mut bytes, mut want) = (Vec::new(), Vec::new());
        for _ in 0..r.below(6) {
            let m = all[r.below(all.len())].clone();
            bytes.extend(encode(&m).unwrap());
            want.push(m);
        }
        let intact = bytes.len();
        let mut tail = encode(&all[r.below(all.len())]).unwrap();
        r.damage(&mut tail);
        bytes.extend(tail);
        let (mut got, mut fed, mut broken) = (Vec::new(), 0, false);
        while fed < bytes.len() && !broken {
            let n = (1 + r.below(40)).min(bytes.len() - fed);
            d.feed(&bytes[fed..fed + n]);
            fed += n;
            for turn in 0.. {
                assert!(turn <= bytes.len(), "round {round}: never ends");
                match d.next_msg::<Request>() {
                    Ok(Some(m)) => got.push(m),
                    Ok(None) => break,
                    // (the server closes the connection)
                    Err(FrameError::Json(_) | FrameError::TooLarge(_)) => {
                        broken = true;
                        break;
                    }
                }
            }
        }
        assert!(got.len() >= want.len() && got[..want.len()] == want[..], "round {round}: {intact} good bytes gave {got:?}");
    }
}

/// Deeply nested or huge messages: refused, no crash (a stack overflow would take the whole broker down).
#[test]
fn absurd_messages_are_refused() {
    for body in ["[".repeat(MAX_FRAME), "{\"op\":".repeat(MAX_FRAME / 6), format!("{{\"op\":\"get_status\",\"x\":{}", "[".repeat(60_000))] {
        let mut d = Decoder::default();
        d.feed(&(body.len() as u32).to_le_bytes());
        d.feed(body.as_bytes());
        assert!(matches!(d.next_msg::<Request>(), Err(FrameError::Json(_))));
    }
    for len in [MAX_FRAME as u32 + 1, 0x7fff_ffff, u32::MAX] {
        let mut d = Decoder::default();
        d.feed(&len.to_le_bytes());
        assert!(matches!(d.next_msg::<Request>(), Err(FrameError::TooLarge(_))), "before any of it is stored");
    }
}

#[test]
fn lease_file_and_device_names() {
    let good = "{\n\tname=Galaxy-J6\n\tip_address=192.168.2.3\n\thw_address=1,2:4f:52:24:37:1\n\tidentifier=1,2:4f:52:24:37:1\n\tlease=0x693c1b2a\n}\n\
                {\n\tname=deb \u{1F6F0}\n\tip_address=192.168.2.250\n\thw_address=1,d8:43:ae:1:2:3\n\tlease=0x693c1b2b\n}\n";
    assert_eq!(leases::parse(good).len(), 2);
    let mut r = Rng(2);
    for round in 0..rounds() {
        let mut b = good.as_bytes().to_vec();
        r.damage(&mut b);
        let text = String::from_utf8_lossy(&b);
        let found = leases::parse(&text);
        assert!(found.len() <= text.matches('}').count(), "round {round}");
        for e in &found {
            let name = e.name.as_deref().unwrap_or_default();
            if let Some(n) = devices::clean_name(name) {
                assert!(n.chars().count() <= devices::MAX_NAME && !n.chars().any(char::is_control), "round {round}: {n:?}");
            }
            if let Some(l) = devices::dns_label(name) {
                assert!(!l.is_empty() && l.len() <= 63 && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'), "round {round}: {l:?}");
            }
            assert_eq!(devices::parse_mac(&devices::mac_str(&e.mac)), Some(e.mac));
        }
        let _ = leases::guarded_ips(&found, &[[2, 0x4f, 0x52, 0x24, 0x37, 1]]);
    }
}
