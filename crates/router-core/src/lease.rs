//! Session lease: the router runs only while the app holds a lease (PLAN.md §4.4).
//! Heartbeat every 5 s; on socket EOF or missed heartbeats a 15 s grace lets a relaunch reattach without flapping.

use std::time::{Duration, Instant};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const GRACE: Duration = Duration::from_secs(15);

pub type ConnId = u64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseError {
    #[error("lease held by another live client")]
    HeldByOther,
    #[error("not the lease holder")]
    NotHolder,
}

#[derive(Debug, Clone, Default)]
pub struct Lease {
    holder: Option<ConnId>,
    last_beat: Option<Instant>,
    disconnected_at: Option<Instant>,
}

impl Lease {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new client may take over a lease whose holder disconnected or went silent (relaunch within grace).
    pub fn acquire(&mut self, conn: ConnId, now: Instant) -> Result<(), LeaseError> {
        if let Some(h) = self.holder
            && h != conn
            && self.disconnected_at.is_none()
            && self.alive(now)
        {
            return Err(LeaseError::HeldByOther);
        }
        self.holder = Some(conn);
        self.last_beat = Some(now);
        self.disconnected_at = None;
        Ok(())
    }

    pub fn heartbeat(&mut self, conn: ConnId, now: Instant) -> Result<(), LeaseError> {
        if self.holder != Some(conn) {
            return Err(LeaseError::NotHolder);
        }
        self.last_beat = Some(now);
        Ok(())
    }

    /// Clean quit: immediate Stop.
    pub fn release(&mut self, conn: ConnId) -> Result<(), LeaseError> {
        if self.holder != Some(conn) {
            return Err(LeaseError::NotHolder);
        }
        *self = Self::default();
        Ok(())
    }

    /// Socket EOF (crash / force quit): start the grace period.
    pub fn disconnected(&mut self, conn: ConnId, now: Instant) {
        if self.holder == Some(conn) && self.disconnected_at.is_none() {
            self.disconnected_at = Some(now);
        }
    }

    fn alive(&self, now: Instant) -> bool {
        self.last_beat.is_some_and(|b| now.saturating_duration_since(b) < GRACE)
    }

    pub fn held(&self, now: Instant) -> bool {
        if self.holder.is_none() {
            return false;
        }
        if let Some(d) = self.disconnected_at {
            return now.saturating_duration_since(d) < GRACE;
        }
        self.alive(now)
    }

    /// When `held` turns false without any further input (heartbeats stop / grace after EOF ends). `None` when not
    /// held. The broker sleeps until then instead of polling.
    pub fn expires_at(&self, now: Instant) -> Option<Instant> {
        if !self.held(now) {
            return None;
        }
        match self.disconnected_at {
            Some(d) => Some(d + GRACE),
            None => self.last_beat.map(|b| b + GRACE),
        }
    }

    pub fn holder(&self) -> Option<ConnId> {
        self.holder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle() {
        let t0 = Instant::now();
        let mut l = Lease::new();
        assert!(!l.held(t0));
        l.acquire(1, t0).unwrap();
        assert!(l.held(t0));
        assert_eq!(l.acquire(2, t0), Err(LeaseError::HeldByOther));
        l.heartbeat(1, t0 + Duration::from_secs(5)).unwrap();
        assert!(l.held(t0 + Duration::from_secs(19)));
        assert!(!l.held(t0 + Duration::from_secs(21)), "missed heartbeats -> lost");
        l.release(1).unwrap();
        assert!(l.holder().is_none());
    }

    #[test]
    fn expiry_deadline_matches_held() {
        let t0 = Instant::now();
        let mut l = Lease::new();
        assert_eq!(l.expires_at(t0), None);
        l.acquire(1, t0).unwrap();
        l.heartbeat(1, t0 + Duration::from_secs(5)).unwrap();
        let e = l.expires_at(t0 + Duration::from_secs(6)).unwrap();
        assert_eq!(e, t0 + Duration::from_secs(20));
        assert!(l.held(e - Duration::from_millis(1)) && !l.held(e));
        l.disconnected(1, t0 + Duration::from_secs(7));
        assert_eq!(l.expires_at(t0 + Duration::from_secs(8)), Some(t0 + Duration::from_secs(22)));
        assert_eq!(l.expires_at(t0 + Duration::from_secs(22)), None);
    }

    #[test]
    fn crash_grace_and_reattach() {
        let t0 = Instant::now();
        let mut l = Lease::new();
        l.acquire(1, t0).unwrap();
        l.disconnected(1, t0 + Duration::from_secs(1));
        assert!(l.held(t0 + Duration::from_secs(15)));
        // relaunch within grace reattaches with a new connection
        l.acquire(2, t0 + Duration::from_secs(10)).unwrap();
        assert!(l.held(t0 + Duration::from_secs(20)));
        // crash again, no relaunch: lost after 15 s
        l.disconnected(2, t0 + Duration::from_secs(20));
        assert!(!l.held(t0 + Duration::from_secs(36)));
    }

    #[test]
    fn clean_release_is_immediate() {
        let t0 = Instant::now();
        let mut l = Lease::new();
        l.acquire(7, t0).unwrap();
        l.release(7).unwrap();
        assert!(!l.held(t0));
        assert_eq!(l.heartbeat(7, t0), Err(LeaseError::NotHolder));
    }
}
