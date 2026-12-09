//! Is a hotspot device still connected? (pure)
//!
//! Every `PROBE_EVERY` the broker ARP-probes devices it knows an address for (up to three asks within ~2.4 s, so a
//! dozing phone gets several chances). A device is present while, within `AWAY_AFTER`, it either answered ARP or
//! sent traffic through the bridge (its bridge entry was refreshed in the last few seconds). Either signal alone
//! has failed somewhere: dozing phones skip ARP rounds (seen live: 0/2 and 1/2 rounds), and one live run suggested
//! a bridge entry stays fresh after Wi-Fi is switched off (unproven; the broker logs both signals per device each
//! round so it can be settled). Devices that cannot be probed, and systems where probing is unavailable, follow the
//! bridge list.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

pub const PROBE_EVERY: Duration = Duration::from_secs(10);
pub const AWAY_AFTER: Duration = Duration::from_secs(25);
/// A probed device's bridge entry counts as presence only when refreshed this recently.
pub const FRESH_TRAFFIC: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub struct Presence {
    last_seen: HashMap<[u8; 6], Instant>,
    probing: bool,
    /// Devices the last probe asked (only these are judged by probe answers; others by the bridge list).
    probed: std::collections::HashSet<[u8; 6]>,
}

impl Presence {
    /// Bridge address-cache entries (mac, seconds since its last traffic).
    pub fn observe_bridge(&mut self, now: Instant, clients: &[([u8; 6], u32)]) {
        for (mac, idle) in clients {
            // for a probed device only a just-refreshed entry counts (fresh traffic), not an entry's mere presence
            if self.probing && self.probed.contains(mac) && Duration::from_secs(u64::from(*idle)) > FRESH_TRAFFIC {
                continue;
            }
            let t = now.checked_sub(Duration::from_secs(u64::from(*idle))).unwrap_or(now);
            let e = self.last_seen.entry(*mac).or_insert(t);
            if t > *e {
                *e = t;
            }
        }
    }

    /// ARP probe result: the devices asked, and `None` = probing unavailable on this system, or who answered.
    pub fn observe_probe(&mut self, now: Instant, asked: &[[u8; 6]], answered: Option<&[[u8; 6]]>) {
        match answered {
            None => self.probing = false,
            Some(macs) => {
                self.probing = true;
                self.probed = asked.iter().copied().collect();
                for m in macs {
                    self.last_seen.insert(*m, now);
                }
            }
        }
    }

    /// Present now? Unknown devices are not.
    pub fn online(&self, now: Instant, mac: &[u8; 6], in_bridge_cache: bool) -> bool {
        if !self.probing || !self.probed.contains(mac) {
            // not probed (no DHCP lease, e.g. a static wired host) or probing unavailable: the bridge decides
            return in_bridge_cache;
        }
        self.last_seen.get(mac).is_some_and(|t| now.saturating_duration_since(*t) < AWAY_AFTER)
    }

    /// Forget devices not seen for a day (bounded memory).
    pub fn prune(&mut self, now: Instant) {
        self.last_seen.retain(|_, t| now.saturating_duration_since(*t) < Duration::from_secs(86_400));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: [u8; 6] = [2, 0, 0, 0, 0, 1];

    #[test]
    fn present_while_it_answers_arp_or_sends_traffic_away_when_both_stop() {
        let t = Instant::now();
        let mut p = Presence::default();
        p.observe_bridge(t, &[(A, 0)]); // joins: seen on the bridge before its first probe
        assert!(p.online(t, &A, true));
        p.observe_probe(t, &[A], Some(&[A]));
        // asleep: no traffic for minutes, answers ARP but misses every third round
        for i in 1..=20u64 {
            let now = t + PROBE_EVERY * i as u32;
            p.observe_bridge(now, &[(A, (PROBE_EVERY.as_secs() * i) as u32)]);
            let answered: &[[u8; 6]] = if i % 3 == 0 { &[] } else { &[A] };
            p.observe_probe(now, &[A], Some(answered));
            assert!(p.online(now, &A, true), "asleep but answering ARP at probe {i}");
        }
        // busy but skipping ARP (seen live: 0/2 rounds): its traffic keeps it present
        let busy = t + PROBE_EVERY * 20;
        for i in 1..=6u64 {
            let now = busy + PROBE_EVERY * i as u32;
            p.observe_bridge(now, &[(A, 1)]);
            p.observe_probe(now, &[A], Some(&[]));
            assert!(p.online(now, &A, true), "sending traffic, no ARP answers, round {i}");
        }
        // leaves: no ARP answers, no new traffic (the entry ages) → away after AWAY_AFTER
        let left = busy + PROBE_EVERY * 6;
        for i in 1..=3u64 {
            let now = left + PROBE_EVERY * i as u32;
            p.observe_bridge(now, &[(A, (PROBE_EVERY.as_secs() * i) as u32)]);
            p.observe_probe(now, &[A], Some(&[]));
            assert_eq!(p.online(now, &A, true), i < 3, "gone at the third silent round (round {i})");
        }
        // back
        let back = left + Duration::from_secs(120);
        p.observe_probe(back, &[A], Some(&[A]));
        assert!(p.online(back, &A, true));
    }

    #[test]
    fn without_probing_the_bridge_cache_decides() {
        let t = Instant::now();
        let mut p = Presence::default();
        p.observe_probe(t, &[A], None);
        assert!(p.online(t, &A, true));
        assert!(!p.online(t, &A, false));
    }

    #[test]
    fn devices_that_are_not_probed_follow_the_bridge_list() {
        let t = Instant::now();
        let mut p = Presence::default();
        p.observe_probe(t, &[], Some(&[])); // probing works, but this device has no lease → never asked
        let later = t + Duration::from_secs(600);
        assert!(p.online(later, &A, true), "static host still in the bridge list: present");
        assert!(!p.online(later, &A, false));
    }

    #[test]
    fn prune_forgets_old_devices() {
        let t = Instant::now();
        let mut p = Presence::default();
        p.observe_bridge(t, &[(A, 0)]);
        p.prune(t + Duration::from_secs(90_000));
        p.observe_probe(t + Duration::from_secs(90_000), &[A], Some(&[]));
        assert!(!p.online(t + Duration::from_secs(90_000), &A, true));
    }
}
