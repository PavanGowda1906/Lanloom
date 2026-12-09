//! Data usage and live speed (pure): byte counters sampled every couple of seconds → rates and per-day totals.
//! "Mobile data" is everything through the phone link (the Mac and the hotspot); "hotspot" is what the hotspot's
//! devices moved. Counters that go backwards (interface re-created, e.g. after a USB re-plug) count from zero.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ipc::{DayView, TrafficView};

/// Days of history kept.
pub const KEEP_DAYS: usize = 62;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Day {
    pub mobile_down: u64,
    pub mobile_up: u64,
    pub hotspot_down: u64,
    pub hotspot_up: u64,
}

impl Day {
    pub fn mobile(&self) -> u64 {
        self.mobile_down.saturating_add(self.mobile_up)
    }
    pub fn hotspot(&self) -> u64 {
        self.hotspot_down.saturating_add(self.hotspot_up)
    }
}

/// Per-day totals, keyed `YYYY-MM-DD` (local time), persisted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub days: BTreeMap<String, Day>,
}

impl Usage {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Atomic write (temp + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    fn prune(&mut self) {
        while self.days.len() > KEEP_DAYS {
            let Some(first) = self.days.keys().next().cloned() else { break };
            self.days.remove(&first);
        }
    }
}

/// One interface's counters at a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub rx: u64,
    pub tx: u64,
}

fn delta(prev: u64, cur: u64) -> u64 {
    if cur >= prev { cur - prev } else { cur }
}

/// Live rates + accounting. `observe` is called with the phone link's and the bridge's counters (`None` when the
/// interface does not exist) and the seconds since the previous call.
#[derive(Debug, Default)]
pub struct Meter {
    phone: Option<(String, Sample)>,
    bridge: Option<(String, Sample)>,
    /// bits per second: mobile down/up, hotspot down/up
    rates: [u64; 4],
    pub usage: Usage,
    dirty: bool,
}

impl Meter {
    pub fn new(usage: Usage) -> Self {
        Self { usage, ..Default::default() }
    }

    /// Returns true when the visible numbers changed.
    pub fn observe(&mut self, today: &str, secs: f64, phone: Option<(&str, Sample)>, bridge: Option<(&str, Sample)>) -> bool {
        let before = self.rates;
        let rate = |d: u64| if secs > 0.0 { ((d as f64) * 8.0 / secs) as u64 } else { 0 };
        let step = |prev: &Option<(String, Sample)>, cur: Option<(&str, Sample)>| -> (u64, u64) {
            match (prev, cur) {
                // same interface: the difference; a renamed/new interface starts a fresh baseline
                (Some((pn, p)), Some((cn, c))) if pn == cn => (delta(p.rx, c.rx), delta(p.tx, c.tx)),
                _ => (0, 0),
            }
        };
        let (m_rx, m_tx) = step(&self.phone, phone);
        let (b_rx, b_tx) = step(&self.bridge, bridge);
        self.phone = phone.map(|(n, s)| (n.to_owned(), s));
        self.bridge = bridge.map(|(n, s)| (n.to_owned(), s));
        // phone link: rx = downloaded from the phone; bridge: tx = sent to hotspot devices (their download)
        self.rates = [rate(m_rx), rate(m_tx), rate(b_tx), rate(b_rx)];
        if m_rx + m_tx + b_rx + b_tx > 0 {
            let d = self.usage.days.entry(today.to_owned()).or_default();
            d.mobile_down = d.mobile_down.saturating_add(m_rx);
            d.mobile_up = d.mobile_up.saturating_add(m_tx);
            d.hotspot_down = d.hotspot_down.saturating_add(b_tx);
            d.hotspot_up = d.hotspot_up.saturating_add(b_rx);
            self.usage.prune();
            self.dirty = true;
        }
        self.rates != before || m_rx + m_tx + b_rx + b_tx > 0
    }

    /// Take the "needs saving" flag.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn view(&self, today: &str) -> TrafficView {
        let month = &today[..today.len().min(7)];
        let t = self.usage.days.get(today).copied().unwrap_or_default();
        let month_mobile = self.usage.days.iter().filter(|(k, _)| k.starts_with(month)).map(|(_, d)| d.mobile()).sum();
        let days = self
            .usage
            .days
            .iter()
            .rev()
            .take(7)
            .map(|(k, d)| DayView { date: k.clone(), mobile_bytes: d.mobile(), hotspot_bytes: d.hotspot() })
            .collect();
        TrafficView {
            mobile_down_bps: self.rates[0],
            mobile_up_bps: self.rates[1],
            hotspot_down_bps: self.rates[2],
            hotspot_up_bps: self.rates[3],
            today_mobile_bytes: t.mobile(),
            today_hotspot_bytes: t.hotspot(),
            month_mobile_bytes: month_mobile,
            days,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(rx: u64, tx: u64) -> Sample {
        Sample { rx, tx }
    }

    #[test]
    fn rates_and_daily_totals() {
        let mut m = Meter::default();
        assert!(!m.observe("2026-12-08", 2.0, Some(("feth0", s(1000, 500))), None), "first sample = baseline only");
        m.observe("2026-12-08", 2.0, Some(("feth0", s(1000 + 2_500_000, 500 + 250_000))), Some(("bridge100", s(0, 0))));
        let v = m.view("2026-12-08");
        assert_eq!(v.mobile_down_bps, 10_000_000, "2.5 MB in 2 s = 10 Mbit/s");
        assert_eq!(v.mobile_up_bps, 1_000_000);
        assert_eq!(v.today_mobile_bytes, 2_750_000);
        m.observe("2026-12-08", 2.0, Some(("feth0", s(2_501_000, 250_500))), Some(("bridge100", s(100_000, 2_000_000))));
        let v = m.view("2026-12-08");
        assert_eq!((v.hotspot_down_bps, v.hotspot_up_bps), (8_000_000, 400_000));
        assert_eq!(v.today_hotspot_bytes, 2_100_000);
        assert_eq!(v.mobile_down_bps, 0, "idle");
    }

    #[test]
    fn counter_reset_and_interface_change_never_go_negative_or_double_count() {
        let mut m = Meter::default();
        m.observe("2026-12-08", 2.0, Some(("feth0", s(9_000_000, 0))), None);
        m.observe("2026-12-08", 2.0, Some(("feth0", s(1_000, 0))), None); // re-created interface counts from 0
        assert_eq!(m.view("2026-12-08").today_mobile_bytes, 1_000);
        m.observe("2026-12-08", 2.0, Some(("feth2", s(5_000_000, 0))), None); // different interface: new baseline
        assert_eq!(m.view("2026-12-08").today_mobile_bytes, 1_000);
        m.observe("2026-12-08", 2.0, None, None); // phone unplugged
        m.observe("2026-12-08", 2.0, Some(("feth2", s(5_000_100, 0))), None);
        assert_eq!(m.view("2026-12-08").today_mobile_bytes, 1_000, "after a gap the first sample is a baseline");
    }

    #[test]
    fn days_roll_over_month_total_and_history_is_bounded() {
        let mut m = Meter::default();
        for day in 1..=70u32 {
            let date = if day <= 31 { format!("2026-10-{day:02}") } else if day <= 61 { format!("2026-11-{:02}", day - 31) } else { format!("2026-12-{:02}", day - 61) };
            m.observe(&date, 1.0, Some(("feth0", s(u64::from(day) * 1000, 0))), None);
            m.observe(&date, 1.0, Some(("feth0", s(u64::from(day) * 1000 + 100, 0))), None);
        }
        assert_eq!(m.usage.days.len(), KEEP_DAYS);
        let v = m.view("2026-12-09");
        assert_eq!(v.days.len(), 7);
        assert_eq!(v.days[0].date, "2026-12-09");
        assert!(v.month_mobile_bytes > 0 && v.month_mobile_bytes < 10 * 1100);
        assert!(m.take_dirty() && !m.take_dirty());
    }

    #[test]
    fn usage_file_roundtrip_and_corruption() {
        let dir = std::env::temp_dir().join(format!("lanloom-usage-{}", std::process::id()));
        let p = dir.join("usage.json");
        let mut u = Usage::default();
        u.days.insert("2026-12-08".into(), Day { mobile_down: 5, ..Default::default() });
        u.save(&p).unwrap();
        assert_eq!(Usage::load(&p), u);
        std::fs::write(&p, "garbage").unwrap();
        assert_eq!(Usage::load(&p), Usage::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}
