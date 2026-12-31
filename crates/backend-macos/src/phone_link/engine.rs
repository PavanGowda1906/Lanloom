//! Phone-link engine (PLAN.md §2.5): RNDIS data path + `Link` supervisor, generic over its transports so the same
//! code runs in the broker or the data plane (§7 Q6) and under a scripted fake phone in tests.
//!
//! phone → Mac: bulk IN transfer → RNDIS de-aggregation → every frame to the host (`HostTx`) and to `Link`.
//! Mac → phone: `HostRx` batch → RNDIS multi-packet aggregation (≤ device max transfer / max packets) → bulk OUT.

use std::future::Future;
use std::io;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::control::{Control, ControlChannel, DeviceInfo};
use super::link::{Link, LinkConfig, LinkOut, LinkReport, Phase};
use super::rndis;

pub trait BulkIn: Send {
    /// One completed bulk-IN transfer. `Err` = device gone.
    fn recv(&mut self) -> impl Future<Output = io::Result<Vec<u8>>> + Send;
}
pub trait BulkOut: Send {
    fn send(&mut self, transfer: Vec<u8>) -> impl Future<Output = io::Result<()>> + Send;
}
pub trait Notify: Send {
    /// Resolves when the device signals RESPONSE_AVAILABLE (interrupt IN). `Err` = device gone.
    fn wait(&mut self) -> impl Future<Output = io::Result<()>> + Send;
}
pub trait HostRx: Send {
    /// Frames the Mac's stack sent out of the link (BPF read batch).
    fn read(&mut self) -> impl Future<Output = io::Result<Vec<Vec<u8>>>> + Send;
}
pub trait HostTx: Send {
    /// Deliver phone→Mac frames to the Mac's stack (BPF write).
    fn write(&mut self, frames: &[&[u8]]) -> io::Result<()>;
}

pub struct Session<C, I, O, N> {
    pub ctl: C,
    pub rx: I,
    pub tx: O,
    pub notify: N,
}

pub enum SourceEvent<S> {
    Attached(S),
    TetheringOff,
    Absent,
    /// The phone is tethering but another program holds its tethering interface (description of the holder).
    InUse(String),
}

pub trait DeviceSource: Send {
    type Session;
    /// Resolves when the pinned phone (re)appears, or its presence state changes. The engine keeps one call alive
    /// across its ticks (never cancels it to tick), so implementations may wait and retry inside.
    fn next(&mut self) -> impl Future<Output = SourceEvent<Self::Session>> + Send;
}

/// What the device source last said while there was no session. Events during `Holding` are not reported (the link
/// still owns the state); when the hold expires, the final state must say *why* (live T-R3d: tethering dropped to a
/// non-RNDIS USB mode during a hold and the user saw "absent" instead of "tethering off"; live 2026-12-12: another
/// tethering app took the phone during a hold and the user saw "phone disconnected").
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceSaid {
    Absent,
    TetheringOff,
    InUse(String),
}

impl SourceSaid {
    /// The report that refines `Down` / `Absent` (none when absent is the whole story).
    fn report(&self) -> Option<LinkReport> {
        match self {
            SourceSaid::Absent => None,
            SourceSaid::TetheringOff => Some(LinkReport::TetheringOff),
            SourceSaid::InUse(by) => Some(LinkReport::InUse { by: by.clone() }),
        }
    }
}

/// Resolves when the engine is asked to stop, or when nobody is left who could ask: its owner is gone. (Waiting for the
/// next change alone would return at once, for ever, then: a full CPU core, and the phone never let go.)
async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Link outputs while there is no device: reports go out, frames to the phone are dropped.
async fn report_only(reports: &mpsc::Sender<LinkReport>, outs: Vec<LinkOut>) {
    for o in outs {
        if let LinkOut::Report(r) = o {
            let _ = reports.send(r).await;
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub frames_to_host: u64,
    pub frames_to_phone: u64,
    pub transfers_out: u64,
    pub malformed_in: u64,
    pub sessions: u64,
    pub init_failures: u64,
}

const TICK: Duration = Duration::from_millis(50);
/// A phone that stays on USB but takes no data for this long is treated as gone and opened anew. Without a limit the
/// whole engine waits for that one transfer: nothing received, no DHCP renewal, no end when asked to stop.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Before opening such a phone again: at once the first two times, then after 5 s (so once in 10 s with the timeout).
/// Not longer: nobody looks at USB meanwhile, and a phone that was just replugged would wait for the end of it.
fn stuck_pause(times: u32) -> Duration {
    if times <= 2 { Duration::ZERO } else { Duration::from_secs(5) }
}
const INIT_BACKOFF_MIN: Duration = Duration::from_millis(100);
const INIT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Pack frames into as few RNDIS transfers as the device allows.
pub fn aggregate(frames: &[Vec<u8>], max_transfer: usize, max_packets: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut n = 0usize;
    for f in frames {
        if f.is_empty() || rndis::PACKET_HEADER_LEN + f.len() > max_transfer {
            continue; // cannot ever fit: drop (counted by caller as frames_to_phone not incremented)
        }
        if n >= max_packets || rndis::push_packet(&mut cur, f, max_transfer).is_err() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            n = 0;
            if rndis::push_packet(&mut cur, f, max_transfer).is_err() {
                continue;
            }
        }
        n += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub struct Engine<S, HR, HT> {
    source: S,
    host_rx: HR,
    host_tx: HT,
    reports: mpsc::Sender<LinkReport>,
    link: Link,
    start: Instant,
    /// Times in a row the phone took no data (`SEND_TIMEOUT`), without a working link in between.
    stuck: u32,
    pub counters: Counters,
}

impl<S, HR, HT, C, I, O, N> Engine<S, HR, HT>
where
    S: DeviceSource<Session = Session<C, I, O, N>>,
    HR: HostRx,
    HT: HostTx,
    C: ControlChannel,
    I: BulkIn,
    O: BulkOut,
    N: Notify,
{
    pub fn new(cfg: LinkConfig, source: S, host_rx: HR, host_tx: HT, reports: mpsc::Sender<LinkReport>) -> Self {
        Self { source, host_rx, host_tx, reports, link: Link::new(cfg), start: Instant::now(), stuck: 0, counters: Counters::default() }
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    async fn report(&self, r: LinkReport) {
        let _ = self.reports.send(r).await;
    }

    /// Handle link outputs; returns frames destined to the phone.
    async fn outs(&mut self, outs: Vec<LinkOut>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for o in outs {
            match o {
                LinkOut::ToPhone(f) => frames.push(f),
                LinkOut::Report(r) => self.report(r).await,
            }
        }
        frames
    }

    async fn send_frames(&mut self, tx: &mut O, info: &DeviceInfo, frames: &[Vec<u8>]) -> io::Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let max_t = (info.max_transfer as usize).clamp(rndis::PACKET_HEADER_LEN + 64, 64 * 1024);
        for t in aggregate(frames, max_t, info.max_packets_per_transfer as usize) {
            match tokio::time::timeout(SEND_TIMEOUT, tx.send(t)).await {
                Ok(sent) => sent?,
                Err(_) => {
                    self.stuck = self.stuck.saturating_add(1);
                    if self.stuck.is_power_of_two() {
                        tracing::warn!("the phone is on USB but took no data for {SEND_TIMEOUT:?} (#{}): opening it anew", self.stuck);
                    }
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            self.counters.transfers_out += 1;
        }
        self.counters.frames_to_phone += frames.len() as u64;
        Ok(())
    }

    /// Run until `shutdown` flips to true. Never returns on device loss: that is the blink case.
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Counters {
        let mut tick = tokio::time::interval(TICK);
        // Re-open backoff: right after a blink the first open often fails (0xe00002ed, still enumerating, live
        // T-R3); a fixed 1 s wait dominated recovery. 100 ms doubling to 1 s, reset on a successful INIT.
        let mut init_backoff = INIT_BACKOFF_MIN;
        let mut src_said = SourceSaid::Absent;
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // ---- wait for the phone (Holding timer keeps running). One `next()` call stays alive across ticks: the
            // 50 ms tick used to drop and restart it, which cancelled any open/claim slower than a tick and restarted
            // the source's scan 20×/s (live 2026-12-12: 21 000 failed claims in 18 min while another app held the
            // phone). Only fields other than `source` are touched while it is pending.
            let session = loop {
                let ev = {
                    let (source, pause) = (&mut self.source, stuck_pause(self.stuck));
                    let mut next = std::pin::pin!(async move {
                        tokio::time::sleep(pause).await;
                        source.next().await
                    });
                    loop {
                        tokio::select! {
                            ev = &mut next => break ev,
                            _ = tick.tick() => {
                                let o = self.link.tick(self.start.elapsed());
                                let went_down = o.iter().any(|x| matches!(x, LinkOut::Report(LinkReport::Down)));
                                report_only(&self.reports, o).await;
                                if went_down && let Some(r) = src_said.report() {
                                    let _ = self.reports.send(r).await;
                                }
                            }
                            _ = stopped(&mut shutdown) => return self.counters,
                        }
                    }
                };
                let said = match ev {
                    SourceEvent::Attached(s) => {
                        src_said = SourceSaid::Absent;
                        break s;
                    }
                    SourceEvent::TetheringOff => SourceSaid::TetheringOff,
                    SourceEvent::Absent => SourceSaid::Absent,
                    SourceEvent::InUse(by) => SourceSaid::InUse(by),
                };
                if *self.link.phase() == Phase::NoDevice {
                    self.report(said.report().unwrap_or(LinkReport::Absent)).await;
                }
                src_said = said;
            };
            self.counters.sessions += 1;
            let Session { ctl, mut rx, mut tx, mut notify } = session;
            let mut control = Control::new(ctl);
            let info = match control.initialize().await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("RNDIS init failed: {e}");
                    self.counters.init_failures += 1;
                    tokio::time::sleep(init_backoff).await; // no tight re-open loop
                    init_backoff = (init_backoff * 2).min(INIT_BACKOFF_MAX);
                    continue;
                }
            };
            init_backoff = INIT_BACKOFF_MIN;
            tracing::info!("RNDIS up: {info:?}");
            let o = self.link.usb_up(self.now());
            let f = self.outs(o).await;
            if self.send_frames(&mut tx, &info, &f).await.is_err() {
                let o = self.link.usb_down(self.now());
                self.outs(o).await;
                continue;
            }

            // ---- data path
            loop {
                tokio::select! {
                    r = rx.recv() => {
                        let Ok(buf) = r else { break };
                        let mut to_host: Vec<&[u8]> = Vec::new();
                        let mut link_out = Vec::new();
                        for p in rndis::packets(&buf) {
                            match p {
                                Ok(frame) => {
                                    link_out.extend(self.link.on_frame(frame, self.start.elapsed()));
                                    to_host.push(frame);
                                }
                                Err(_) => { self.counters.malformed_in += 1; }
                            }
                        }
                        self.counters.frames_to_host += to_host.len() as u64;
                        if let Err(e) = self.host_tx.write(&to_host) {
                            tracing::warn!("host write: {e}");
                        }
                        if *self.link.phase() == Phase::Up {
                            self.stuck = 0;
                        }
                        let f = self.outs(link_out).await;
                        if self.send_frames(&mut tx, &info, &f).await.is_err() { break; }
                    }
                    r = self.host_rx.read() => match r {
                        Ok(frames) => if self.send_frames(&mut tx, &info, &frames).await.is_err() { break },
                        Err(e) => {
                            tracing::warn!("host read: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await; // never spin on a persistent error
                        }
                    },
                    r = notify.wait() => {
                        if r.is_err() { break; }
                        if let Err(e) = control.service().await { tracing::debug!("control service: {e}"); }
                    }
                    _ = tick.tick() => {
                        let o = self.link.tick(self.now());
                        let f = self.outs(o).await;
                        if self.send_frames(&mut tx, &info, &f).await.is_err() { break; }
                    }
                    _ = stopped(&mut shutdown) => return self.counters,
                }
            }
            tracing::info!("phone USB gone; holding");
            let o = self.link.usb_down(self.now());
            self.outs(o).await;
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod engine_tests;
