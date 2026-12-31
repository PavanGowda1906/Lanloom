//! Broker side of the phone link (macOS): owns the `feth` pair, the BPF fd and the journal; applies engine reports
//! (address via SIOCAIFADDR/SIOCDIFADDR, gateway ARP refresh via AF_ROUTE); publishes `PhoneLinkState`.
//! Engine placement (§7 Q6) is a config switch: `Broker` spawns the engine here; `Dataplane` hands a BPF fd and the
//! engine end of a control socketpair to the data plane, which runs the *same* `Engine`.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use platform::{EnginePlacement, PhoneLinkSpec, PhoneLinkState, PlatformFd};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::engine::Engine;
use super::link::{LinkConfig, LinkReport};
use super::sys::{self, BpfRx, BpfTx, FethPair};
use super::usb::NusbSource;
use super::wire::Mac;

/// Interface index (`None` if absent).
pub fn if_index(name: &str) -> Option<u32> {
    sys::if_index(name).ok().filter(|i| *i != 0)
}

/// Locally administered, stable per phone: same MAC → same DHCP lease after a reset (T0.16).
pub fn host_mac_for(serial: &str) -> Mac {
    let mut h: u32 = 0x811c_9dc5;
    for b in serial.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let b = h.to_be_bytes();
    [0x02, 0x4f, 0x52, b[1], b[2], b[3]]
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Journal {
    pub host: String,
    pub peer: String,
    pub mac: Mac,
}

pub fn journal_path(state_dir: &str) -> PathBuf {
    PathBuf::from(state_dir).join("phone-link.journal")
}

/// Start-up sweep (O-R5): destroy a stale pair *we* created, identified by the journal. Never touches others.
pub fn sweep_stale(state_dir: &str) -> io::Result<bool> {
    let p = journal_path(state_dir);
    let Ok(text) = std::fs::read_to_string(&p) else { return Ok(false) };
    let removed = match serde_json::from_str::<Journal>(&text) {
        Ok(j) if j.mac[..3] == [0x02, 0x4f, 0x52] => match sys::if_lladdr(&j.host) {
            // After a reboot the names may belong to someone else's pair: destroy only if it carries our MAC.
            Some(mac) if mac != j.mac => {
                tracing::warn!("{} exists but is not ours (MAC differs); leaving it", j.host);
                false
            }
            _ => {
                sys::destroy_feth_pair(&FethPair { host: j.host, peer: j.peer })?;
                true
            }
        },
        _ => false,
    };
    std::fs::remove_file(&p)?;
    Ok(removed)
}

struct Applied {
    addr: Option<(Ipv4Addr, u8)>,
    /// Gateway of the interface-scoped default route we installed (never the global default, O-R6).
    scoped_gw: Option<Ipv4Addr>,
}

fn drop_scoped(ifname: &str, a: &mut Applied) {
    if let Some(gw) = a.scoped_gw.take()
        && let Err(e) = sys::scoped_default(false, ifname, gw)
    {
        tracing::warn!("remove scoped default via {gw} on {ifname}: {e}");
    }
}

/// Apply one engine report to the host interface and the published state.
fn apply(report: LinkReport, ifname: &str, applied: &Mutex<Applied>, state: &watch::Sender<PhoneLinkState>) {
    let mut a = match applied.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    match report {
        LinkReport::Up { addr, prefix, gateway, dns, readdressed } => {
            // Root installs this: the report comes from the phone (via the engine, possibly in the less trusted data
            // plane), so it is checked here, where it is applied.
            let dns = match platform::check_phone_lease(addr, prefix, gateway, &dns) {
                Ok(d) => d,
                Err(why) => {
                    tracing::error!("the phone offered an unusable network ({why}): not applied");
                    drop_scoped(ifname, &mut a);
                    if let Some((old, _)) = a.addr.take() {
                        let _ = sys::remove_address(ifname, old);
                    }
                    state.send_replace(PhoneLinkState::Absent);
                    return;
                }
            };
            if a.addr != Some((addr, prefix)) {
                drop_scoped(ifname, &mut a);
                if let Some((old, _)) = a.addr.take()
                    && let Err(e) = sys::remove_address(ifname, old)
                {
                    tracing::warn!("remove {old} from {ifname}: {e}");
                }
                match sys::add_address(ifname, addr, prefix) {
                    Ok(()) => a.addr = Some((addr, prefix)),
                    Err(e) => tracing::error!("add {addr}/{prefix} to {ifname}: {e}"),
                }
            }
            if a.addr.is_some() && a.scoped_gw != Some(gateway) {
                drop_scoped(ifname, &mut a);
                match sys::scoped_default(true, ifname, gateway) {
                    Ok(()) => a.scoped_gw = Some(gateway),
                    Err(e) => tracing::error!("scoped default via {gateway} on {ifname}: {e}"),
                }
            }
            state.send_replace(PhoneLinkState::Up { ifname: ifname.into(), addr, prefix, gateway, dns, readdressed });
        }
        LinkReport::GatewayMac { gateway, .. } => {
            if let Err(e) = sys::arp_delete(ifname, gateway) {
                tracing::warn!("arp refresh {gateway} on {ifname}: {e}");
            }
        }
        LinkReport::Holding => {
            let since = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            state.send_replace(PhoneLinkState::Holding { ifname: ifname.into(), since_unix_ms: since });
        }
        LinkReport::Down => {
            drop_scoped(ifname, &mut a);
            if let Some((old, _)) = a.addr.take() {
                let _ = sys::remove_address(ifname, old);
            }
            state.send_replace(PhoneLinkState::Absent);
        }
        LinkReport::TetheringOff => {
            state.send_replace(PhoneLinkState::TetheringOff);
        }
        LinkReport::Absent => {
            state.send_replace(PhoneLinkState::Absent);
        }
        LinkReport::InUse { by } => {
            state.send_replace(PhoneLinkState::InUse { by });
        }
    }
}

pub struct MacPhoneLink {
    pair: FethPair,
    bpf: OwnedFd,
    placement: EnginePlacement,
    /// `Dataplane` placement only: kept so the state channel outlives any one data-plane process. For `Broker`
    /// placement the report task owns the only sender, so an ended engine is visible as a closed channel.
    state_tx: Option<Arc<watch::Sender<PhoneLinkState>>>,
    /// Bumped on every handoff; only the current reader may report the engine lost.
    generation: Arc<AtomicU64>,
    remote_readers: Mutex<Vec<JoinHandle<()>>>,
    state_rx: watch::Receiver<PhoneLinkState>,
    shutdown: watch::Sender<bool>,
    /// `Broker` placement: the engine, and the task that ends when it has ended.
    engine: Option<(tokio::task::AbortHandle, JoinHandle<()>)>,
    tasks: Vec<JoinHandle<()>>,
    applied: Arc<Mutex<Applied>>,
    journal: PathBuf,
}

/// The engine holds the phone's USB interfaces until it ends, and the next link cannot open the phone before that: wait
/// for its orderly end (at once, normally), and end it by force when it is stuck.
async fn end_engine(abort: tokio::task::AbortHandle, mut end: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(ENGINE_END, &mut end).await.is_err() {
        tracing::warn!("the phone link engine did not stop within {ENGINE_END:?}: ending it");
        abort.abort();
        let _ = tokio::time::timeout(ENGINE_END, end).await;
    }
}
const ENGINE_END: std::time::Duration = std::time::Duration::from_secs(1);

impl MacPhoneLink {
    pub fn open(spec: &PhoneLinkSpec, state_dir: &str) -> io::Result<Self> {
        let mac = host_mac_for(&spec.usb_serial);
        let pair = sys::create_feth_pair(mac)?;
        let journal = journal_path(state_dir);
        if let Some(dir) = journal.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let j = Journal { host: pair.host.clone(), peer: pair.peer.clone(), mac };
        if let Ok(text) = serde_json::to_string(&j) {
            let _ = std::fs::write(&journal, text);
        }
        let bpf = match sys::open_bpf(&pair.peer) {
            Ok(fd) => fd,
            Err(e) => {
                let _ = sys::destroy_feth_pair(&pair);
                return Err(e);
            }
        };
        let (state_tx, state_rx) = watch::channel(PhoneLinkState::Absent);
        let state_tx = Arc::new(state_tx);
        let (shutdown, sd_rx) = watch::channel(false);
        let applied = Arc::new(Mutex::new(Applied { addr: None, scoped_gw: None }));
        let mut tasks = Vec::new();
        let (mut engine_abort, mut engine_end) = (None, None);
        let cfg = LinkConfig { host_mac: mac, hold_grace: spec.hold_grace, verify_timeout: spec.gateway_verify_timeout };

        match spec.engine_placement {
            EnginePlacement::Broker => {
                let (rep_tx, mut rep_rx) = mpsc::channel(64);
                let rx = BpfRx::new(sys::dup_fd(&bpf)?)?;
                let tx = BpfTx::new(sys::dup_fd(&bpf)?);
                let engine = Engine::new(cfg, NusbSource::new(spec.usb_serial.clone()), rx, tx, rep_tx);
                let engine_task = tokio::spawn(engine.run(sd_rx));
                engine_abort = Some(engine_task.abort_handle());
                engine_end = Some(tokio::spawn(async move {
                    // Surface an engine panic instead of losing it in a detached task.
                    match engine_task.await {
                        Ok(c) => tracing::info!("engine stopped: {c:?}"),
                        Err(e) if e.is_panic() => tracing::error!("ENGINE TASK PANICKED: {e}"),
                        Err(e) => tracing::info!("engine task ended: {e}"),
                    }
                }));
                let (ifname, applied2, st) = (pair.host.clone(), Arc::clone(&applied), Arc::clone(&state_tx));
                tasks.push(tokio::spawn(async move {
                    while let Some(r) = rep_rx.recv().await {
                        tracing::info!("link report: {r:?}");
                        apply(r, &ifname, &applied2, &st);
                    }
                }));
            }
            EnginePlacement::Dataplane => {} // readers are created per handoff (`transferable_fds`)
        }
        Ok(Self {
            pair,
            bpf,
            placement: spec.engine_placement,
            state_tx: (spec.engine_placement == EnginePlacement::Dataplane).then_some(state_tx),
            generation: Arc::new(AtomicU64::new(0)),
            remote_readers: Mutex::new(Vec::new()),
            state_rx,
            shutdown,
            engine: engine_abort.zip(engine_end),
            tasks,
            applied,
            journal,
        })
    }

    pub fn ifname(&self) -> &str {
        &self.pair.host
    }

    pub fn state(&self) -> watch::Receiver<PhoneLinkState> {
        self.state_rx.clone()
    }

    /// [BPF fd dup, engine control end] for `Dataplane` placement; empty for `Broker`. Every call is a new handoff
    /// (data-plane (re)start): a fresh control socketpair whose broker end is read by a new reader. The engine end is
    /// not kept here, so a dead data plane is seen as EOF: the link then reports `Down` (address and scoped route
    /// removed, state `Absent` → no uplink) until the restarted engine reports `Up` again.
    pub fn transferable_fds(&self) -> io::Result<Vec<PlatformFd>> {
        let Some(state_tx) = self.state_tx.as_ref().filter(|_| self.placement == EnginePlacement::Dataplane) else {
            return Ok(Vec::new());
        };
        let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        let bpf = sys::dup_fd(&self.bpf)?;
        let mut sock = tokio::net::UnixStream::from_std(ours)?;
        let gen_now = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let generation = Arc::clone(&self.generation);
        let (ifname, applied, st) = (self.pair.host.clone(), Arc::clone(&self.applied), Arc::clone(state_tx));
        let reader = tokio::spawn(async move {
            loop {
                let mut len = [0u8; 4];
                if sock.read_exact(&mut len).await.is_err() {
                    break;
                }
                let n = u32::from_le_bytes(len) as usize;
                if n > 64 * 1024 {
                    break;
                }
                let mut body = vec![0u8; n];
                if sock.read_exact(&mut body).await.is_err() {
                    break;
                }
                match serde_json::from_slice::<LinkReport>(&body) {
                    Ok(r) if generation.load(Ordering::SeqCst) == gen_now => apply(r, &ifname, &applied, &st),
                    Ok(_) => return, // superseded by a newer handoff
                    Err(e) => tracing::warn!("bad report from engine: {e}"),
                }
            }
            if generation.load(Ordering::SeqCst) == gen_now {
                tracing::warn!("link engine in the data plane is gone");
                apply(LinkReport::Down, &ifname, &applied, &st);
            }
        });
        let mut readers = match self.remote_readers.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        readers.retain(|h| !h.is_finished());
        readers.push(reader);
        Ok(vec![bpf, OwnedFd::from(theirs)])
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.shutdown.send_replace(true);
        if let Some((abort, end)) = self.engine.take() {
            end_engine(abort, end).await;
        }
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut r) = self.remote_readers.lock() {
            for t in r.drain(..) {
                t.abort();
            }
        }
        let addr = {
            let mut g = match self.applied.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            drop_scoped(&self.pair.host, &mut g);
            g.addr
        };
        if let Some((a, _)) = addr {
            let _ = sys::remove_address(&self.pair.host, a);
        }
        sys::destroy_feth_pair(&self.pair)?;
        let _ = std::fs::remove_file(&self.journal);
        Ok(())
    }
}

/// Data-plane side of `Dataplane` placement: the same engine, reports serialised onto the control socket.
pub async fn run_engine_remote(spec: PhoneLinkSpec, mut fds: Vec<OwnedFd>, control: OwnedFd) -> io::Result<()> {
    let bpf = fds.pop().ok_or_else(|| io::Error::other("missing BPF fd"))?;
    let mac = host_mac_for(&spec.usb_serial);
    let cfg = LinkConfig { host_mac: mac, hold_grace: spec.hold_grace, verify_timeout: spec.gateway_verify_timeout };
    let (rep_tx, mut rep_rx) = mpsc::channel::<LinkReport>(64);
    let rx = BpfRx::new(sys::dup_fd(&bpf)?)?;
    let tx = BpfTx::new(bpf);
    let (_sd_tx, sd_rx) = watch::channel(false);
    let std_sock = std::os::unix::net::UnixStream::from(control);
    std_sock.set_nonblocking(true)?;
    let mut sock = tokio::net::UnixStream::from_std(std_sock)?;
    let engine = Engine::new(cfg, NusbSource::new(spec.usb_serial.clone()), rx, tx, rep_tx);
    let run = tokio::spawn(engine.run(sd_rx));
    let passed_on = async {
        while let Some(r) = rep_rx.recv().await {
            let body = serde_json::to_vec(&r).map_err(io::Error::other)?;
            sock.write_all(&(body.len() as u32).to_le_bytes()).await?;
            sock.write_all(&body).await?;
        }
        Ok(())
    }
    .await;
    run.abort(); // also when the broker is gone: the phone must be let go
    passed_on
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closing a link waits for the engine to let go of the phone, and does not wait for ever for a stuck one.
    #[tokio::test(start_paused = true)]
    async fn closing_ends_the_engine_even_when_it_is_stuck() {
        struct Phone(Arc<std::sync::atomic::AtomicBool>); // held by the engine
        impl Drop for Phone {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        for stuck in [false, true] {
            let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let phone = Phone(Arc::clone(&released));
            let engine = tokio::spawn(async move {
                let _phone = phone;
                if stuck {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            });
            let abort = engine.abort_handle();
            let end = tokio::spawn(async move {
                let _ = engine.await;
            });
            let t0 = tokio::time::Instant::now();
            end_engine(abort, end).await;
            assert!(released.load(Ordering::SeqCst), "the phone is free for the next link (stuck: {stuck})");
            let took = t0.elapsed();
            assert!(if stuck { took <= ENGINE_END * 2 } else { took < std::time::Duration::from_millis(100) }, "{took:?}");
        }
    }

    #[test]
    fn host_mac_is_stable_local_unicast() {
        let a = host_mac_for("PHONESERIAL01");
        assert_eq!(a, host_mac_for("PHONESERIAL01"));
        assert_ne!(a, host_mac_for("PHONESERIAL02"));
        assert_eq!(&a[..3], &[0x02, 0x4f, 0x52]);
        assert_eq!(a[0] & 0x01, 0, "unicast");
        assert_eq!(a[0] & 0x02, 0x02, "locally administered");
    }

    #[test]
    fn sweep_ignores_missing_and_foreign_journals() {
        let dir = std::env::temp_dir().join(format!("lanloom-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().to_string();
        assert!(!sweep_stale(&d).unwrap());
        // a journal not carrying our MAC prefix is never acted on (and is cleared)
        let j = Journal { host: "feth90".into(), peer: "feth91".into(), mac: [0x0a, 0, 0, 0, 0, 1] };
        std::fs::write(journal_path(&d), serde_json::to_string(&j).unwrap()).unwrap();
        assert!(!sweep_stale(&d).unwrap());
        assert!(!journal_path(&d).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
