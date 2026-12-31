//! Does anything come back from the internet through the phone? The phone link is up as soon as the phone hands out an
//! address; a phone without mobile data (no signal, balance used up, data switched off) does that too. Shown and told,
//! nothing more: no decision hangs on it.
//!
//! Pure: the broker core makes the attempt (a TCP connection to the DNS servers in use; nothing is sent or read on it)
//! and feeds the result in.

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::time::Instant;

/// While it works.
pub const EVERY: Duration = Duration::from_secs(60);
/// After an attempt without an answer.
pub const AGAIN: Duration = Duration::from_secs(10);
/// This many in a row before it is believed: a saturated or weak link misses one now and then.
pub const MISSES: u32 = 3;
/// More than this received through the phone since the last attempt is an answer too, whatever the attempt says.
pub const TRAFFIC: u64 = 50_000;

#[derive(Debug, Default)]
pub struct Internet {
    next: Option<Instant>,
    checking: bool,
    misses: u32,
    /// Bytes received through the phone when the last attempt ended.
    received: Option<u64>,
    /// The phone link was gone since the attempt began: its result says nothing about the link there is now.
    outdated: bool,
}

impl Internet {
    /// Start an attempt now? (`true` = it is counted as started.)
    pub fn start(&mut self, now: Instant, link_up: bool) -> bool {
        if !link_up {
            *self = Self { checking: self.checking, outdated: self.checking, ..Self::default() };
            return false;
        }
        if self.checking || self.next.is_some_and(|t| now < t) {
            return false;
        }
        self.checking = true;
        true
    }

    /// The attempt ended. `reached`: `None` = could not try. `received`: bytes received through the phone so far.
    /// Returns true when `offline` changed.
    pub fn done(&mut self, now: Instant, reached: Option<bool>, received: Option<u64>) -> bool {
        self.checking = false;
        if std::mem::take(&mut self.outdated) {
            return false;
        }
        let was = self.offline();
        let traffic = matches!((self.received, received), (Some(a), Some(b)) if b.saturating_sub(a) > TRAFFIC);
        self.received = received;
        self.misses = if reached == Some(false) && !traffic { self.misses.saturating_add(1) } else { 0 };
        self.next = Some(now + if self.misses > 0 { AGAIN } else { EVERY });
        was != self.offline()
    }

    /// The phone is connected, but nothing comes back from the internet.
    pub fn offline(&self) -> bool {
        self.misses >= MISSES
    }
}

/// Always tried as well: a DNS server may answer only inside its own network (a provider's, a VPN's), and its silence
/// through the phone would look like "no internet".
const ANYWHERE: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];

/// The servers to try: two of the DNS servers in use, as long as they are on the internet, and `ANYWHERE`.
pub fn targets(upstreams: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let shared = |a: &Ipv4Addr| a.octets()[0] == 100 && a.octets()[1] & 0xc0 == 64; // 100.64.0.0/10
    let inside = |a: &Ipv4Addr| {
        a.is_private() || a.is_loopback() || a.is_link_local() || a.is_unspecified() || a.is_multicast() || a.is_broadcast() || shared(a)
    };
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for a in upstreams.iter().filter(|a| !inside(a)).take(2).chain(&ANYWHERE) {
        if !out.contains(a) {
            out.push(*a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn believed_after_three_misses_and_over_at_the_first_answer() {
        let (mut i, t0) = (Internet::default(), Instant::now());
        let t = |s: u64| t0 + Duration::from_secs(s);
        assert!(i.start(t(0), true), "right when the link comes up");
        assert!(!i.start(t(1), true), "one at a time");
        assert!(!i.done(t(1), Some(true), Some(1000)));
        assert!(!i.start(t(60), true) && i.start(t(61), true));
        assert!(!i.done(t(66), Some(false), Some(2000)));
        assert!(!i.start(t(75), true) && i.start(t(76), true), "sooner after a miss");
        assert!(!i.done(t(81), Some(false), Some(3000)));
        assert!(i.start(t(91), true) && i.done(t(96), Some(false), Some(4000)) && i.offline());
        assert!(i.start(t(106), true) && !i.done(t(111), Some(false), Some(5000)), "said once");
        assert!(i.start(t(121), true) && i.done(t(121), Some(true), Some(6000)) && !i.offline());
    }

    #[test]
    fn a_busy_link_is_not_an_offline_one_and_a_new_link_starts_afresh() {
        let (mut i, t0) = (Internet::default(), Instant::now());
        let t = |s: u64| t0 + Duration::from_secs(s);
        for k in 0..10 {
            assert!(i.start(t(k * 100), true));
            i.done(t(k * 100 + 5), Some(false), Some(k * 1_000_000));
            assert!(!i.offline(), "attempts time out, but the traffic flows");
        }
        for k in 0..3 {
            i.start(t(2000 + k * 100), true);
            i.done(t(2005 + k * 100), Some(false), Some(9_000_000));
        }
        assert!(i.offline());
        // the phone is swapped while an attempt runs: its result is about the old one
        assert!(i.start(t(3000), true));
        assert!(!i.start(t(3001), false) && !i.offline());
        assert!(!i.start(t(3002), true), "the old attempt is still running");
        assert!(!i.done(t(3005), Some(false), Some(0)) && !i.offline());
        assert!(i.start(t(3006), true));
        // cannot be tried here: never offline
        for k in 0..5 {
            i.done(t(4000 + k * 100), None, None);
            assert!(!i.offline() && i.start(t(4100 + k * 100), true));
        }
    }

    #[test]
    fn only_servers_on_the_internet_are_tried() {
        let ip = Ipv4Addr::new;
        assert_eq!(targets(&[ip(1, 1, 1, 1), ip(192, 168, 1, 53), ip(9, 9, 9, 9), ip(127, 0, 0, 1)]), [ip(1, 1, 1, 1), ip(9, 9, 9, 9)]);
        // a DNS server that only answers inside some network (a provider's, a VPN's) says nothing about the internet
        assert_eq!(targets(&[ip(203, 0, 113, 7)]), [ip(203, 0, 113, 7), ip(1, 1, 1, 1), ip(9, 9, 9, 9)]);
        assert_eq!(targets(&[ip(100, 100, 100, 100), ip(192, 168, 0, 1)]), [ip(1, 1, 1, 1), ip(9, 9, 9, 9)]);
        assert_eq!(targets(&[ip(8, 8, 8, 8), ip(8, 8, 4, 4), ip(1, 1, 1, 1), ip(9, 9, 9, 9), ip(4, 4, 4, 4)]).len(), 4);
    }
}
