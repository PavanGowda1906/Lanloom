//! nusb transports for the engine (macOS). PLAN.md O-R1…O-R3:
//! - candidates come from the IORegistry via `nusb::list_devices` (no open) and must match the pinned serial and
//!   expose an RNDIS comm + CDC data pair (`discover::classify`); nothing else is ever opened;
//! - open = `USBDeviceOpen` (non-seize, nusb), then claim **only** the comm and data interfaces;
//! - EP0 class requests go through the claimed comm `Interface` (`control_out`/`control_in`, recipient
//!   Interface, `wIndex` = comm interface); no device-level control, reset, set_configuration or detach;
//! - bulk IN keeps a pool of transfers in flight; bulk OUT keeps a small window; interrupt IN = notifications.

use std::io;
use std::pin::Pin;
use std::time::Duration;

use futures_core::Stream;
use nusb::descriptors::TransferType;
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Interrupt, Out, Recipient};
use nusb::{Endpoint, Interface};

use super::control::{ControlChannel, HOST_MAX_TRANSFER};
use super::discover::{self, Skip};
use super::engine::{BulkIn, BulkOut, DeviceSource, Notify, Session, SourceEvent};
use super::rndis;

const CTL_TIMEOUT: Duration = Duration::from_secs(5);
/// IN transfers kept queued: enough that a download burst never waits on a USB round trip (32 × ~16 KB).
const RX_POOL: usize = 32;
/// OUT transfers in flight before `send` waits (the wait blocks the shared data loop, so keep it roomy).
const TX_WINDOW: usize = 8;

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

pub struct NusbCtl {
    iface: Interface,
    comm: u16,
}

impl ControlChannel for NusbCtl {
    async fn send(&mut self, msg: &[u8]) -> io::Result<()> {
        let req = ControlOut {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request: rndis::REQ_SEND_ENCAPSULATED_COMMAND,
            value: 0,
            index: self.comm,
            data: msg,
        };
        self.iface.control_out(req, CTL_TIMEOUT).await.map_err(io_err)
    }

    async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let req = ControlIn {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request: rndis::REQ_GET_ENCAPSULATED_RESPONSE,
            value: 0,
            index: self.comm,
            length: 1025,
        };
        self.iface.control_in(req, CTL_TIMEOUT).await.map_err(io_err)
    }
}

pub struct NusbIn {
    ep: Endpoint<Bulk, In>,
    size: usize,
}

impl NusbIn {
    fn new(mut ep: Endpoint<Bulk, In>, device_max: usize) -> Self {
        let mps = ep.max_packet_size().max(64);
        let size = device_max.max(mps).div_ceil(mps) * mps;
        while ep.pending() < RX_POOL {
            let b = ep.allocate(size);
            ep.submit(b);
        }
        Self { ep, size }
    }
}

impl BulkIn for NusbIn {
    async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let c = self.ep.next_complete().await;
        c.status.map_err(io_err)?;
        let n = c.actual_len.min(c.buffer.len());
        let data = c.buffer[..n].to_vec();
        let b = self.ep.allocate(self.size);
        self.ep.submit(b);
        Ok(data)
    }
}

pub struct NusbOut {
    ep: Endpoint<Bulk, Out>,
}

impl BulkOut for NusbOut {
    async fn send(&mut self, transfer: Vec<u8>) -> io::Result<()> {
        while self.ep.pending() >= TX_WINDOW {
            self.ep.next_complete().await.status.map_err(io_err)?;
        }
        let mps = self.ep.max_packet_size().max(1);
        let zlp = !transfer.is_empty() && transfer.len().is_multiple_of(mps);
        self.ep.submit(transfer.into());
        if zlp {
            let empty = self.ep.allocate(0);
            self.ep.submit(empty);
        }
        Ok(())
    }
}

pub struct NusbNotify {
    ep: Option<Endpoint<Interrupt, In>>,
}

impl Notify for NusbNotify {
    async fn wait(&mut self) -> io::Result<()> {
        let Some(ep) = self.ep.as_mut() else { return std::future::pending().await };
        if ep.pending() == 0 {
            // IN transfers must request a non-zero multiple of the endpoint's max packet size (nusb contract).
            let b = ep.allocate(ep.max_packet_size().max(8));
            ep.submit(b);
        }
        let c = ep.next_complete().await;
        c.status.map_err(io_err)
    }
}

pub type NusbSession = Session<NusbCtl, NusbIn, NusbOut, NusbNotify>;

/// Finds, pins and opens the phone. Hotplug-driven with a slow rescan fallback.
pub struct NusbSource {
    serial: String,
    watch: Option<nusb::hotplug::HotplugWatch>,
    last: Option<Presence>,
    /// After a hotplug event the interfaces may register a moment later: rescan fast for a while.
    burst_until: Option<tokio::time::Instant>,
    /// A failed open/claim: no new attempt before this (kept in `self`, so it holds even if a caller drops `next`).
    retry_at: Option<tokio::time::Instant>,
    retry_backoff: Duration,
    /// The last failure logged at WARN (the same failure repeating is logged at DEBUG).
    last_failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Presence {
    Absent,
    TetheringOff,
    /// Open/claim refused because another program holds the interface (holder, as shown to the user).
    InUse(String),
    Failed,
}

/// Why an open/claim failed.
enum OpenFail {
    /// `kIOReturnExclusiveAccess`: someone else has the device or interface.
    Busy(String),
    Other(String),
}

fn open_fail(e: nusb::Error) -> OpenFail {
    if e.kind() == nusb::ErrorKind::Busy { OpenFail::Busy(e.to_string()) } else { OpenFail::Other(e.to_string()) }
}

/// Retry spacing after a failed open. Right after a blink the first open often fails while the phone is still
/// enumerating (live T-R3), so other failures retry fast; a holder that is another program stays for minutes, so busy
/// retries back off to a few seconds (each attempt opens the device: never hammer it).
pub const RETRY_OTHER: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(2));
pub const RETRY_BUSY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(5));

/// Next retry delay: the floor on the first failure of a kind, then doubling up to the cap.
pub fn next_backoff(prev: Duration, (floor, cap): (Duration, Duration)) -> Duration {
    if prev < floor { floor } else { (prev * 2).min(cap) }
}

impl NusbSource {
    pub fn new(serial: impl Into<String>) -> Self {
        Self {
            serial: serial.into(),
            watch: nusb::watch_devices().ok(),
            last: None,
            burst_until: None,
            retry_at: None,
            retry_backoff: Duration::ZERO,
            last_failure: None,
        }
    }

    async fn wait_change(&mut self) {
        let now = tokio::time::Instant::now();
        let fast = self.burst_until.is_some_and(|t| now < t);
        let rescan = tokio::time::sleep(if fast { Duration::from_millis(100) } else { Duration::from_secs(2) });
        match self.watch.as_mut() {
            Some(w) => {
                let ev = std::future::poll_fn(|cx| Pin::new(&mut *w).poll_next(cx));
                tokio::select! {
                    ev = ev => {
                        if ev.is_some() {
                            self.burst_until = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        } else {
                            // The hotplug stream ended: an ended stream is always ready, which would spin this loop.
                            tracing::warn!("USB hotplug watch ended; rescanning every 2 s");
                            self.watch = None;
                        }
                    }
                    _ = rescan => {}
                }
            }
            None => rescan.await,
        }
    }

    /// Log a failure when it starts or changes; the same one repeating goes to DEBUG.
    fn note_failure(&mut self, msg: String) {
        if self.last_failure.as_ref() != Some(&msg) {
            tracing::warn!("{msg}");
            self.last_failure = Some(msg);
        } else {
            tracing::debug!("{msg}");
        }
    }

    async fn try_open(&self, info: nusb::DeviceInfo, c: &discover::Candidate) -> Result<NusbSession, OpenFail> {
        let dev = info.open().await.map_err(open_fail)?;
        let comm = dev.claim_interface(c.comm_interface).await.map_err(open_fail)?;
        let data = dev.claim_interface(c.data_interface).await.map_err(open_fail)?;
        let mut notify_ep = None;
        if let Some(d) = comm.descriptor() {
            for e in d.endpoints() {
                if e.transfer_type() == TransferType::Interrupt && e.address() & 0x80 != 0 {
                    notify_ep = comm.endpoint::<Interrupt, In>(e.address()).ok();
                }
            }
        }
        let (mut bulk_in, mut bulk_out) = (None, None);
        if let Some(d) = data.descriptor() {
            for e in d.endpoints() {
                if e.transfer_type() != TransferType::Bulk {
                    continue;
                }
                if e.address() & 0x80 != 0 {
                    bulk_in = Some(data.endpoint::<Bulk, In>(e.address()).map_err(open_fail)?);
                } else {
                    bulk_out = Some(data.endpoint::<Bulk, Out>(e.address()).map_err(open_fail)?);
                }
            }
        }
        let (Some(bi), Some(bo)) = (bulk_in, bulk_out) else {
            return Err(OpenFail::Other("RNDIS data interface without bulk endpoints".into()));
        };
        Ok(Session {
            ctl: NusbCtl { iface: comm, comm: u16::from(c.comm_interface) },
            rx: NusbIn::new(bi, HOST_MAX_TRANSFER as usize),
            tx: NusbOut { ep: bo },
            notify: NusbNotify { ep: notify_ep },
        })
    }
}

impl DeviceSource for NusbSource {
    type Session = NusbSession;

    async fn next(&mut self) -> SourceEvent<NusbSession> {
        loop {
            if let Some(t) = self.retry_at {
                tokio::time::sleep_until(t).await; // cleared only after the wait: a dropped call keeps the pace
                self.retry_at = None;
            }
            let mut presence = Presence::Absent;
            let mut activated = false;
            if let Ok(list) = nusb::list_devices().await {
                for info in list {
                    let ifs: Vec<(u8, u8, u8, u8)> = info
                        .interfaces()
                        .map(|i| (i.interface_number(), i.class(), i.subclass(), i.protocol()))
                        .collect();
                    let ids = (info.vendor_id(), info.product_id(), info.location_id());
                    match discover::classify(&self.serial, info.serial_number(), ids, &ifs) {
                        Ok(c) => {
                            let entry = info.registry_entry_id();
                            match self.try_open(info, &c).await {
                                Ok(s) => {
                                    if self.last_failure.take().is_some() {
                                        tracing::info!("opened {} after earlier failures", self.serial);
                                    }
                                    self.last = None;
                                    self.retry_backoff = Duration::ZERO;
                                    return SourceEvent::Attached(s);
                                }
                                Err(OpenFail::Busy(e)) => match super::owner::exclusive_owner(entry, c.comm_interface) {
                                    // our previous session's handle, still being released: retry fast, blame no one
                                    Some(h) if h.is_self() => {
                                        self.note_failure(format!("open/claim {}: still held by our last session ({e})", self.serial));
                                        presence = Presence::Failed;
                                    }
                                    h => {
                                        let by = h.map(|h| h.shown).unwrap_or_else(|| "another program".to_owned());
                                        self.note_failure(format!(
                                            "phone {} is in use by {by} ({e}): it holds the phone's USB tethering, so \
                                             Lanloom cannot use it; retrying every few seconds",
                                            self.serial
                                        ));
                                        presence = Presence::InUse(by);
                                    }
                                },
                                Err(OpenFail::Other(e)) => {
                                    self.note_failure(format!("open/claim {}: {e}", self.serial));
                                    presence = Presence::Failed;
                                }
                            }
                        }
                        Err(Skip::NoRndis) if info.serial_number() == Some(self.serial.as_str()) => {
                            presence = Presence::TetheringOff;
                            // replugged, and macOS left it unconfigured: tethering may well be on
                            if discover::needs_activation(&info) {
                                activated = tokio::task::spawn_blocking(move || discover::activate(&info)).await.unwrap_or(false);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            if activated {
                tokio::time::sleep(Duration::from_millis(100)).await; // its interfaces register just after
                continue;
            }
            let kind = match &presence {
                Presence::InUse(_) => Some(RETRY_BUSY),
                Presence::Failed => Some(RETRY_OTHER),
                Presence::Absent | Presence::TetheringOff => None,
            };
            match kind {
                Some(k) => {
                    self.retry_backoff = next_backoff(self.retry_backoff, k);
                    self.retry_at = Some(tokio::time::Instant::now() + self.retry_backoff);
                }
                None => {
                    self.retry_backoff = Duration::ZERO;
                    self.last_failure = None;
                }
            }
            if self.last.as_ref() != Some(&presence) {
                self.last = Some(presence.clone());
                match presence {
                    Presence::Absent => return SourceEvent::Absent,
                    Presence::TetheringOff => return SourceEvent::TetheringOff,
                    Presence::InUse(by) => return SourceEvent::InUse(by),
                    Presence::Failed => {}
                }
            }
            if kind.is_none() {
                self.wait_change().await;
            }
        }
    }
}

/// T-R0 probe: can this process open and claim the pinned phone's RNDIS comm interface? Claims for an instant and
/// releases (drop). Never touches any other interface or device.
pub async fn probe_claim(serial: &str) -> Result<String, String> {
    let list = nusb::list_devices().await.map_err(|e| e.to_string())?;
    for info in list {
        let ifs: Vec<(u8, u8, u8, u8)> =
            info.interfaces().map(|i| (i.interface_number(), i.class(), i.subclass(), i.protocol())).collect();
        if let Ok(c) = discover::classify(serial, info.serial_number(), (info.vendor_id(), info.product_id(), info.location_id()), &ifs) {
            let dev = info.open().await.map_err(|e| format!("open: {e}"))?;
            let iface = dev.claim_interface(c.comm_interface).await.map_err(|e| format!("claim comm: {e}"))?;
            drop(iface);
            return Ok(format!("opened {serial} and claimed RNDIS comm interface {} (released)", c.comm_interface));
        }
    }
    Err(format!("no RNDIS candidate with serial {serial} (is USB tethering on?)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_and_stay_bounded() {
        let mut d = Duration::ZERO;
        let mut seen = Vec::new();
        for _ in 0..6 {
            d = next_backoff(d, RETRY_BUSY);
            seen.push(d.as_secs());
        }
        assert_eq!(seen, [1, 2, 4, 5, 5, 5]);
        // switching to a fast-retry failure keeps the current (already slow) pace, never speeds up past the cap
        assert_eq!(next_backoff(Duration::from_secs(5), RETRY_OTHER), Duration::from_secs(2));
        assert_eq!(next_backoff(Duration::ZERO, RETRY_OTHER), Duration::from_millis(100));
    }
}
