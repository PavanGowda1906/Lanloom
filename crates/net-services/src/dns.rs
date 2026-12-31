use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

pub const MAX_TTL: u32 = 3600;
pub const NEGATIVE_TTL: u32 = 30;
/// UDP queries being answered at once; more are dropped (clients retry). Bounds memory and upstream sockets.
pub const MAX_UDP_IN_FLIGHT: usize = 256;
/// Open DNS-over-TCP connections; more are closed at once.
pub const MAX_TCP_CONNECTIONS: usize = 32;
/// A TCP client must send each length prefix and query within this.
const TCP_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// One client's share: a single hotspot device must not be able to take every slot and deny DNS to the others.
pub const MAX_UDP_PER_CLIENT: usize = 32;
pub const MAX_TCP_PER_CLIENT: usize = 4;
/// A TCP connection is closed after this long however it trickles (one query every 9 s would hold it for ever).
pub const TCP_MAX_LIFETIME: Duration = Duration::from_secs(60);
/// Larger answers are passed on but not cached (2048 of them could otherwise hold ~130 MB).
pub const MAX_CACHED_ANSWER: usize = 4096;

/// A server that did not answer, while another one did, is asked last for this long; then one query tries it again.
/// Short: when both configured servers missed one lookup, the phone's DNS is the first choice until then.
pub const SERVER_RETRY: Duration = Duration::from_secs(15);

/// A device waits this many `upstream_timeout`s for its answer; then it gets SERVFAIL and asks again by itself.
const ANSWER_WITHIN: u32 = 3;
/// The lookup goes on in the background for this many in all: on a saturated phone link answers take 10 s and more, and
/// one that is thrown away never reaches anybody. It goes into the cache, where the device's next try finds it.
const LATE_ANSWER_WITHIN: u32 = 8;
/// Lookups that may go on like that at once (each has up to one socket per server); more end with their device's wait.
const MAX_LATE: usize = 128;

/// Per-client counters (in-flight UDP queries or open TCP connections).
#[derive(Default)]
struct PerClient(std::sync::Mutex<HashMap<std::net::IpAddr, usize>>);

/// One slot of one client, released on drop.
struct ClientSlot(Arc<PerClient>, std::net::IpAddr);

impl PerClient {
    fn take(self: &Arc<Self>, ip: std::net::IpAddr, max: usize) -> Option<ClientSlot> {
        let mut m = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = m.entry(ip).or_insert(0);
        if *n >= max {
            return None;
        }
        *n += 1;
        Some(ClientSlot(Arc::clone(self), ip))
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        let mut m = self.0.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = m.get_mut(&self.1) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForwarderConfig {
    pub upstreams: Vec<SocketAddr>,
    pub local_domain: String,
    pub local_records: Vec<(String, Ipv4Addr)>,
    pub cache_entries: usize,
    pub upstream_timeout: Duration,
    /// Clients allowed to query (LAN subnets); loopback is always allowed. Empty = everyone (tests only). The
    /// forwarder listens on the wildcard address, so this — not only the pf anchor — keeps it a LAN-only service.
    pub allowed: Vec<(Ipv4Addr, u8)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub queries: u64,
    pub local_answers: u64,
    pub cache_hits: u64,
    pub upstream_queries: u64,
    pub servfail: u64,
    pub dropped: u64,
}

/// (name, type, class): a query in another class never shares an entry with the usual IN one.
type Key = (String, u16, u16);

struct CacheEntry {
    answer: Message,
    expires: Instant,
    inserted_ttl: u32,
}

#[derive(Clone)]
enum Outcome {
    Pending,
    Answer(Arc<Message>),
    Failed,
}

/// One question on its way, byte for byte the same (without the ID): who asks it meanwhile shares the answer.
struct Asked {
    id: u64,
    /// When it was last sent. A device that asks again later than `upstream_timeout` sends it anew: the first one may
    /// have been lost.
    at: Instant,
    /// Lookups under way for it.
    running: u32,
    done: watch::Sender<Outcome>,
}

struct Inner {
    asked: HashMap<Vec<u8>, Asked>,
    asked_id: u64,
    cache: HashMap<Key, CacheEntry>,
    order: VecDeque<Key>,
    stats: Stats,
    fallback: Vec<SocketAddr>,
    /// Configured upstreams (changeable live from Settings).
    upstreams: Vec<SocketAddr>,
    /// Servers that did not answer, until when they are asked last. Without this one dead server costs every single
    /// lookup its whole timeout.
    silent: HashMap<SocketAddr, Instant>,
}

impl Inner {
    /// The servers for one query: in the configured order, silent ones last. A silent server whose time is up is tried
    /// by this query only; the others keep passing it by until that has an answer.
    fn servers(&mut self, now: Instant, timeout: Duration) -> Vec<SocketAddr> {
        let (mut good, mut silent) = (Vec::new(), Vec::new());
        for s in self.upstreams.iter().chain(self.fallback.iter()).copied() {
            if good.contains(&s) || silent.contains(&s) {
                continue; // (a phone may hand out the very servers that are configured)
            }
            match self.silent.get_mut(&s) {
                Some(until) if now < *until => silent.push(s),
                Some(until) => {
                    *until = now + timeout;
                    good.push(s);
                }
                None => good.push(s),
            }
        }
        good.append(&mut silent);
        good
    }

    /// These did not answer, but another server did. A mark that is still running is not renewed: a silent server that
    /// is asked as the last resort must not lose its next regular try by that.
    fn note_silent(&mut self, servers: &[SocketAddr], now: Instant) {
        for s in servers {
            if self.silent.get(s).is_none_or(|until| *until <= now) {
                self.silent.insert(*s, now + SERVER_RETRY);
            }
        }
    }
}

pub struct Forwarder {
    cfg: ForwarderConfig,
    zone: Mutex<HashMap<String, Ipv4Addr>>,
    domain: String,
    /// Clients allowed to query (live: the LAN subnets change with Sharing and wired ports).
    allowed: Mutex<Vec<(Ipv4Addr, u8)>>,
    inner: Mutex<Inner>,
    late: Arc<Semaphore>,
}

fn zone_of(domain: &str, records: &[(String, Ipv4Addr)]) -> HashMap<String, Ipv4Addr> {
    records.iter().map(|(n, a)| (format!("{}.{}", n.trim_matches('.').to_ascii_lowercase(), domain), *a)).collect()
}

fn lower_fqdn(name: &Name) -> String {
    name.to_lowercase().to_ascii().trim_end_matches('.').to_owned()
}

impl Forwarder {
    pub fn new(cfg: ForwarderConfig) -> Arc<Self> {
        let domain = cfg.local_domain.trim_matches('.').to_ascii_lowercase();
        let zone = Mutex::new(zone_of(&domain, &cfg.local_records));
        let allowed = Mutex::new(cfg.allowed.clone());
        let upstreams = cfg.upstreams.clone();
        Arc::new(Self {
            cfg,
            zone,
            domain,
            allowed,
            late: Arc::new(Semaphore::new(MAX_LATE)),
            inner: Mutex::new(Inner {
                asked: HashMap::new(),
                asked_id: 0,
                cache: HashMap::new(),
                order: VecDeque::new(),
                stats: Stats::default(),
                fallback: Vec::new(),
                upstreams,
                silent: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// Replace the subnets allowed to query (live).
    pub fn set_allowed(&self, nets: Vec<(Ipv4Addr, u8)>) {
        match self.allowed.lock() {
            Ok(mut g) => *g = nets,
            Err(p) => *p.into_inner() = nets,
        }
    }

    /// Replace the local names (`name.<domain>`), e.g. when devices join or are renamed. Live.
    pub fn set_local_names(&self, records: &[(String, Ipv4Addr)]) {
        let z = zone_of(&self.domain, records);
        match self.zone.lock() {
            Ok(mut g) => *g = z,
            Err(p) => *p.into_inner() = z,
        }
    }

    /// May `ip` use this forwarder?
    pub fn allows(&self, ip: std::net::IpAddr) -> bool {
        let std::net::IpAddr::V4(v4) = ip else { return false };
        let allowed = match self.allowed.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        if v4.is_loopback() || allowed.is_empty() {
            return true;
        }
        allowed.iter().any(|(n, p)| {
            let m = if *p == 0 { 0 } else { u32::MAX << (32 - u32::from((*p).min(32))) };
            u32::from(v4) & m == u32::from(*n) & m
        })
    }

    /// Replace the configured upstreams (Settings); in-flight queries finish with the old list.
    pub fn set_upstreams(&self, servers: Vec<SocketAddr>) {
        let mut g = self.lock();
        g.upstreams = servers;
        g.silent.clear();
    }

    /// The phone's DHCP DNS, used after the configured upstreams (updated when the link re-addresses: another network,
    /// so what did not answer before may answer now).
    pub fn set_fallback(&self, servers: Vec<SocketAddr>) {
        let mut g = self.lock();
        g.fallback = servers;
        g.silent.clear();
    }

    pub fn stats(&self) -> Stats {
        self.lock().stats
    }

    fn note_dropped(&self) {
        self.lock().stats.dropped += 1;
    }

    /// Handle one wire-format query. `None` = drop (malformed / not a query).
    pub async fn handle(self: &Arc<Self>, query: &[u8]) -> Option<Vec<u8>> {
        let Ok(q) = Message::from_vec(query) else {
            self.lock().stats.dropped += 1;
            return None;
        };
        if q.metadata.message_type != MessageType::Query || q.metadata.op_code != OpCode::Query || q.queries.as_slice().len() != 1 {
            self.lock().stats.dropped += 1;
            return None;
        }
        self.lock().stats.queries += 1;
        let question = q.queries.as_slice()[0].clone();
        let qname = lower_fqdn(question.name());

        // ---- local zone
        if qname == self.domain || qname.ends_with(&format!(".{}", self.domain)) {
            self.lock().stats.local_answers += 1;
            let mut r = response_to(&q);
            let hit = match self.zone.lock() {
                Ok(z) => z.get(&qname).copied(),
                Err(p) => p.into_inner().get(&qname).copied(),
            };
            match hit.as_ref() {
                Some(addr) => {
                    if question.query_type() == RecordType::A {
                        r.add_answer(Record::from_rdata(question.name().clone(), 60, RData::A(A(*addr))));
                    }
                    r.metadata.response_code = ResponseCode::NoError;
                }
                None => {
                    r.metadata.response_code = ResponseCode::NXDomain;
                }
            }
            return r.to_vec().ok();
        }

        let key: Key = (qname, u16::from(question.query_type()), u16::from(question.query_class()));
        // Only ordinary recursive queries share the cache: an answer to one client's "no recursion" or "skip
        // DNSSEC checks" query must not be served to everyone else.
        let cacheable = q.metadata.recursion_desired && !q.metadata.checking_disabled;
        // ---- cache
        if cacheable {
            let mut g = self.lock();
            let now = Instant::now();
            if let Some(e) = g.cache.get(&key)
                && e.expires > now
            {
                let left = e.expires.saturating_duration_since(now).as_secs() as u32;
                let mut ans = e.answer.clone();
                let _ = e.inserted_ttl;
                ans.metadata.id = q.metadata.id;
                for rec in ans.answers.iter_mut() {
                    rec.ttl = left.min(rec.ttl);
                }
                g.stats.cache_hits += 1;
                return ans.to_vec().ok();
            }
        }

        // ---- upstream
        let wait = self.cfg.upstream_timeout * ANSWER_WITHIN;
        let mut done = self.ask(query, key, cacheable);
        let answer = match tokio::time::timeout(wait, done.wait_for(|o| !matches!(o, Outcome::Pending))).await {
            Ok(Ok(o)) => match &*o {
                Outcome::Answer(m) => Some(Arc::clone(m)),
                _ => None,
            },
            _ => None,
        };
        if let Some(m) = answer {
            let mut m = Message::clone(&m);
            m.metadata.id = q.metadata.id;
            return m.to_vec().ok();
        }
        self.lock().stats.servfail += 1;
        let mut r = response_to(&q);
        r.metadata.response_code = ResponseCode::ServFail;
        r.to_vec().ok()
    }

    /// Send the question, unless the very same one was sent a moment ago; either way, learn its outcome.
    fn ask(self: &Arc<Self>, query: &[u8], key: Key, cacheable: bool) -> watch::Receiver<Outcome> {
        let (now, timeout) = (Instant::now(), self.cfg.upstream_timeout);
        let same = query[2..].to_vec(); // parsed by the caller: at least a 12-byte header
        let mut g = self.lock();
        g.asked_id = g.asked_id.wrapping_add(1);
        let id = g.asked_id;
        let a = g.asked.entry(same.clone()).or_insert_with(|| Asked { id, at: now, running: 0, done: watch::channel(Outcome::Pending).0 });
        let done = a.done.subscribe();
        if a.running > 0 && now.saturating_duration_since(a.at) < timeout {
            return done;
        }
        a.at = now;
        a.running += 1;
        let id = a.id;
        drop(g);
        let late = if cacheable { Arc::clone(&self.late).try_acquire_owned().ok() } else { None };
        let until = now + timeout * if late.is_some() { LATE_ANSWER_WITHIN } else { ANSWER_WITHIN };
        let (me, query, answered) = (Arc::clone(self), query.to_vec(), done.clone());
        tokio::spawn(async move {
            let answer = me.look_up(query, &key, cacheable, until, answered).await;
            drop(late);
            let mut g = me.lock();
            // (gone, or a newer one of the same bytes: another lookup had the answer already)
            let Some(a) = g.asked.get_mut(&same).filter(|a| a.id == id) else { return };
            a.running -= 1;
            let outcome = match answer {
                Some(m) => Outcome::Answer(Arc::new(m)),
                None if a.running == 0 => Outcome::Failed,
                None => return,
            };
            a.done.send_replace(outcome);
            g.asked.remove(&same);
        });
        done
    }

    /// Ask the servers in order (configured first, then the phone's; silent ones last): the next one after
    /// `upstream_timeout` without an answer, or at once after a useless one. The earlier ones may still answer: the
    /// first good answer wins; "I won't answer that" counts only when nobody has a better one. Ends at `until`, or when
    /// another lookup has the answer.
    async fn look_up(
        &self,
        mut query: Vec<u8>,
        key: &Key,
        cacheable: bool,
        until: Instant,
        mut answered: watch::Receiver<Outcome>,
    ) -> Option<Message> {
        let timeout = self.cfg.upstream_timeout;
        // Upstream sees our own random ID, not the client's: a reply is accepted only with that ID and the same
        // question, so a forged reply has to guess the ID as well as the source port.
        let up_id = upstream_id();
        query[..2].copy_from_slice(&up_id.to_be_bytes());
        let mut next = self.lock().servers(Instant::now(), timeout).into_iter().peekable();
        let mut next_at = Instant::now();
        let mut open: Vec<(SocketAddr, Instant)> = Vec::new(); // asked, no reply yet
        let mut replies = JoinSet::new();
        let mut refusal = None;
        loop {
            let now = Instant::now();
            if now >= next_at
                && let Some(server) = next.next()
            {
                self.lock().stats.upstream_queries += 1;
                open.push((server, now));
                let q = query.clone();
                replies.spawn(async move { (server, forward(&q, server).await) });
                next_at = now + timeout;
            }
            if open.is_empty() && next.peek().is_none() {
                return refusal;
            }
            let (server, reply) = tokio::select! {
                Some(r) = replies.join_next() => match r {
                    Ok(r) => r,
                    Err(_) => continue, // (cannot happen: the task neither panics nor is cancelled)
                },
                _ = tokio::time::sleep_until(next_at), if next.peek().is_some() => continue,
                _ = tokio::time::sleep_until(until) => return refusal,
                _ = answered.wait_for(|o| !matches!(o, Outcome::Pending)) => return None,
            };
            open.retain(|(s, _)| *s != server);
            next_at = Instant::now(); // unless this is a good answer
            let Some(resp) = reply else { continue };
            self.lock().silent.remove(&server);
            let Ok(msg) = Message::from_vec(&resp) else { continue };
            if msg.metadata.id != up_id || !answers(&msg, key) || msg.metadata.response_code == ResponseCode::ServFail {
                continue;
            }
            if matches!(msg.metadata.response_code, ResponseCode::Refused | ResponseCode::NotImp) {
                refusal = Some(msg);
                continue;
            }
            // Only real answers are kept: a REFUSED / NOTIMP / FORMERR one client provoked must not be served to every
            // other client for the next 30 s.
            if cacheable
                && resp.len() <= MAX_CACHED_ANSWER
                && matches!(msg.metadata.response_code, ResponseCode::NoError | ResponseCode::NXDomain)
            {
                self.store(key.clone(), &msg);
            }
            // (when nobody answers, that is the link, not the servers)
            let now = Instant::now();
            let missed: Vec<SocketAddr> = open.iter().filter(|(_, at)| *at + timeout <= now).map(|(s, _)| *s).collect();
            self.lock().note_silent(&missed, now);
            return Some(msg);
        }
    }

    fn store(&self, key: Key, msg: &Message) {
        let ttl = if msg.answers.as_slice().is_empty() {
            NEGATIVE_TTL
        } else {
            msg.answers.as_slice().iter().map(|r| r.ttl).min().unwrap_or(0).min(MAX_TTL)
        };
        if ttl == 0 || self.cfg.cache_entries == 0 {
            return;
        }
        let mut g = self.lock();
        if !g.cache.contains_key(&key) {
            while g.order.len() >= self.cfg.cache_entries {
                if let Some(old) = g.order.pop_front() {
                    g.cache.remove(&old);
                } else {
                    break;
                }
            }
            g.order.push_back(key.clone());
        }
        g.cache.insert(
            key,
            CacheEntry {
                answer: msg.clone(),
                expires: Instant::now() + Duration::from_secs(u64::from(ttl)),
                inserted_ttl: ttl,
            },
        );
    }
}

/// Does `msg` answer exactly the question `key` (one question, same name, type and class)?
fn answers(msg: &Message, key: &Key) -> bool {
    let [q] = msg.queries.as_slice() else { return false };
    lower_fqdn(q.name()) == key.0 && u16::from(q.query_type()) == key.1 && u16::from(q.query_class()) == key.2
}

/// A fresh, unpredictable 16-bit ID for an upstream query (SipHash of a counter under per-thread random keys).
fn upstream_id() -> u16 {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    thread_local! {
        static KEYS: RandomState = RandomState::new();
    }
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    KEYS.with(|k| k.hash_one(n) as u16)
}

fn response_to(q: &Message) -> Message {
    let mut r = Message::new(0, MessageType::Query, OpCode::Query);
    r.metadata.id = q.metadata.id;
    r.metadata.message_type = MessageType::Response;
    r.metadata.op_code = OpCode::Query;
    r.metadata.recursion_desired = q.metadata.recursion_desired;
    r.metadata.recursion_available = true;
    for qq in q.queries.as_slice() {
        let mut qq = qq.clone();
        qq.set_query_class(DNSClass::IN);
        r.add_query(qq);
    }
    r
}

/// UDP first; if the reply is truncated, retry over TCP. `None`: failed (no route, refused, truncated and no TCP). Waits
/// for the reply without a limit: the caller drops it.
async fn forward(query: &[u8], server: SocketAddr) -> Option<Vec<u8>> {
    let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().ok()?;
    let sock = UdpSocket::bind(bind).await.ok()?;
    sock.connect(server).await.ok()?;
    sock.send(query).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let n = sock.recv(&mut buf).await.ok()?;
    buf.truncate(n);
    let truncated = Message::from_vec(&buf).map(|m| m.metadata.truncation).unwrap_or(false);
    if truncated { forward_tcp(query, server).await } else { Some(buf) }
}

async fn forward_tcp(query: &[u8], server: SocketAddr) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect(server).await.ok()?;
    let len = u16::try_from(query.len()).ok()?;
    s.write_all(&len.to_be_bytes()).await.ok()?;
    s.write_all(query).await.ok()?;
    let mut l = [0u8; 2];
    s.read_exact(&mut l).await.ok()?;
    let mut buf = vec![0u8; usize::from(u16::from_be_bytes(l))];
    s.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// Serve UDP forever (one task per query; bounded by the kernel socket buffer).
/// Serve DNS over UDP until the task is dropped. A receive error never ends the server (it used to: one error —
/// EINVAL, seen on the first launch of a freshly built binary — left the data plane alive with no UDP socket). Errors
/// are logged (first 3, then at powers of two) and paced. A *persistent* error still means no LAN DNS with only these
/// log lines to show for it.
pub async fn serve_udp(sock: Arc<UdpSocket>, fwd: Arc<Forwarder>) -> std::io::Result<()> {
    let mut buf = vec![0u8; 4096];
    let mut errors = 0u32;
    let in_flight = Arc::new(tokio::sync::Semaphore::new(MAX_UDP_IN_FLIGHT));
    let per_client = Arc::new(PerClient::default());
    loop {
        let (n, peer) = match sock.recv_from(&mut buf).await {
            Ok(v) => {
                errors = 0;
                v
            }
            Err(e) => {
                errors = errors.saturating_add(1);
                if errors >= UDP_GIVE_UP_AFTER {
                    // A socket that fails every receive stays broken: hand it back so the caller re-creates it.
                    return Err(std::io::Error::new(e.kind(), format!("{e} ({errors} receive errors in a row)")));
                }
                if errors <= 3 || errors.is_power_of_two() {
                    tracing::warn!("dns udp recv: {e} (#{errors}); continuing");
                }
                tokio::time::sleep(error_pause(errors)).await;
                continue;
            }
        };
        if !fwd.allows(peer.ip()) {
            continue; // not a LAN client: drop silently
        }
        let Some(slot) = per_client.take(peer.ip(), MAX_UDP_PER_CLIENT) else {
            fwd.note_dropped(); // this client has its share in flight already
            continue;
        };
        let Ok(permit) = Arc::clone(&in_flight).try_acquire_owned() else {
            fwd.note_dropped(); // flooded: drop, the client retries
            continue;
        };
        let q = buf[..n].to_vec();
        let (s, f) = (Arc::clone(&sock), Arc::clone(&fwd));
        tokio::spawn(async move {
            if let Some(resp) = f.handle(&q).await {
                let _ = s.send_to(&fit_udp(&q, resp), peer).await;
            }
            drop(permit);
            drop(slot);
        });
    }
}

/// An answer longer than the client takes over UDP (512 bytes, or what it says; 4096 at most) goes out empty and marked
/// "truncated": the client then asks again over TCP.
fn fit_udp(query: &[u8], resp: Vec<u8>) -> Vec<u8> {
    if resp.len() <= 512 {
        return resp;
    }
    let takes = Message::from_vec(query).map_or(512, |q| q.max_payload()).min(4096);
    if resp.len() <= usize::from(takes) {
        return resp;
    }
    Message::from_vec(&resp).ok().and_then(|m| m.truncate().to_vec().ok()).unwrap_or(resp)
}

/// Consecutive UDP receive errors (no success in between) after which `serve_udp` returns: ≈ 2.2 s with the
/// pacing below (0, 40, 80, 160, 320, 640, 1000 ms). One-off errors reset on the next good receive.
pub const UDP_GIVE_UP_AFTER: u32 = 8;

/// Back-off after consecutive socket errors: none for a one-off, ≤ 1 s for a persistent one (never a hot loop).
fn error_pause(consecutive: u32) -> Duration {
    if consecutive <= 1 { Duration::ZERO } else { Duration::from_millis(10u64 << consecutive.min(7)).min(Duration::from_secs(1)) }
}

/// Serve DNS over TCP (RFC 7766 framing), one task per connection (at most `MAX_TCP_CONNECTIONS`); a client that
/// stalls for 10 s anywhere in a query is closed.
pub async fn serve_tcp(listener: TcpListener, fwd: Arc<Forwarder>) -> std::io::Result<()> {
    let mut errors = 0u32;
    let open = Arc::new(tokio::sync::Semaphore::new(MAX_TCP_CONNECTIONS));
    let per_client = Arc::new(PerClient::default());
    loop {
        let (mut s, slot) = match listener.accept().await {
            Ok((s, peer)) => {
                errors = 0;
                if !fwd.allows(peer.ip()) {
                    continue; // not a LAN client: close at once
                }
                let Some(slot) = per_client.take(peer.ip(), MAX_TCP_PER_CLIENT) else {
                    fwd.note_dropped();
                    continue; // this client has its share open already
                };
                (s, slot)
            }
            Err(e) => {
                // EMFILE / ECONNABORTED etc.: keep listening.
                errors = errors.saturating_add(1);
                if errors <= 3 || errors.is_power_of_two() {
                    tracing::warn!("dns tcp accept: {e} (#{errors}); continuing");
                }
                tokio::time::sleep(error_pause(errors)).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
            fwd.note_dropped();
            continue; // too many connections: close this one
        };
        let f = Arc::clone(&fwd);
        tokio::spawn(async move {
            let _permit = permit;
            let _slot = slot;
            let deadline = tokio::time::Instant::now() + TCP_MAX_LIFETIME;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    return;
                }
                let mut l = [0u8; 2];
                let Ok(Ok(_)) = tokio::time::timeout(TCP_READ_TIMEOUT, s.read_exact(&mut l)).await else {
                    return;
                };
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(l))];
                let Ok(Ok(_)) = tokio::time::timeout(TCP_READ_TIMEOUT, s.read_exact(&mut q)).await else {
                    return;
                };
                let Some(resp) = f.handle(&q).await else { return };
                let Ok(len) = u16::try_from(resp.len()) else { return };
                if s.write_all(&len.to_be_bytes()).await.is_err() || s.write_all(&resp).await.is_err() {
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::op::Query;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    fn query(name: &str, t: RecordType) -> Vec<u8> {
        let mut m = Message::new(0, MessageType::Query, OpCode::Query);
        m.metadata.id = 0x4242;
        m.metadata.message_type = MessageType::Query;
        m.metadata.recursion_desired = true;
        m.add_query(Query::query(Name::from_str(name).unwrap(), t));
        m.to_vec().unwrap()
    }

    /// Fake upstream on 127.0.0.1:<random high port>. `truncate_udp` forces the TCP path.
    async fn upstream(addr: Ipv4Addr, ttl: u32, truncate_udp: bool) -> (SocketAddr, Arc<AtomicU32>) {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = udp.local_addr().unwrap();
        let tcp = TcpListener::bind(local).await.unwrap();
        let hits = Arc::new(AtomicU32::new(0));
        let answer = move |q: &[u8], tc: bool| {
            let q = Message::from_vec(q).unwrap();
            let mut r = response_to(&q);
            if tc {
                r.metadata.truncation = true;
            } else {
                r.add_answer(Record::from_rdata(q.queries.as_slice()[0].name().clone(), ttl, RData::A(A(addr))));
            }
            r.to_vec().unwrap()
        };
        let h = Arc::clone(&hits);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, p)) = udp.recv_from(&mut buf).await {
                h.fetch_add(1, Ordering::SeqCst);
                let _ = udp.send_to(&answer(&buf[..n], truncate_udp), p).await;
            }
        });
        tokio::spawn(async move {
            while let Ok((mut s, _)) = tcp.accept().await {
                let mut l = [0u8; 2];
                s.read_exact(&mut l).await.unwrap();
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(l))];
                s.read_exact(&mut q).await.unwrap();
                let r = answer(&q, false);
                s.write_all(&(r.len() as u16).to_be_bytes()).await.unwrap();
                s.write_all(&r).await.unwrap();
            }
        });
        (local, hits)
    }

    /// Fake UDP upstream answering with whatever `reply` builds from the query it got; records the query IDs.
    async fn scripted_upstream(reply: fn(&Message) -> Message) -> (SocketAddr, Arc<Mutex<Vec<u16>>>) {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = udp.local_addr().unwrap();
        let ids = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ids);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, p)) = udp.recv_from(&mut buf).await {
                let q = Message::from_vec(&buf[..n]).unwrap();
                seen.lock().unwrap().push(q.metadata.id);
                let _ = udp.send_to(&reply(&q).to_vec().unwrap(), p).await;
            }
        });
        (local, ids)
    }

    /// A reply that echoes the question exactly (class included), as a real server does.
    fn echo(q: &Message, code: ResponseCode) -> Message {
        let mut r = Message::new(0, MessageType::Query, OpCode::Query);
        r.metadata.id = q.metadata.id;
        r.metadata.message_type = MessageType::Response;
        r.metadata.op_code = OpCode::Query;
        r.metadata.response_code = code;
        for qq in q.queries.as_slice() {
            r.add_query(qq.clone());
        }
        r
    }

    fn code(resp: &[u8]) -> ResponseCode {
        Message::from_vec(resp).unwrap().metadata.response_code
    }

    fn cfg(upstreams: Vec<SocketAddr>) -> ForwarderConfig {
        ForwarderConfig {
            upstreams,
            local_domain: "lan".into(),
            local_records: vec![("deb".into(), Ipv4Addr::new(192, 168, 2, 250))],
            cache_entries: 4,
            upstream_timeout: Duration::from_millis(300),
            allowed: vec![],
        }
    }

    #[test]
    fn only_lan_clients_and_loopback_may_query() {
        let mut c = cfg(vec![]);
        c.allowed = vec![(Ipv4Addr::new(192, 168, 2, 0), 24), (Ipv4Addr::new(192, 168, 5, 0), 24)];
        let f = Forwarder::new(c);
        let ip = |a: [u8; 4]| std::net::IpAddr::V4(Ipv4Addr::from(a));
        assert!(f.allows(ip([192, 168, 2, 17])) && f.allows(ip([192, 168, 5, 10])) && f.allows(ip([127, 0, 0, 1])));
        assert!(!f.allows(ip([10, 136, 188, 61])), "the phone's network may not use it");
        assert!(!f.allows(ip([8, 8, 8, 8])));
        assert!(!f.allows("::1".parse().unwrap()));
        assert!(Forwarder::new(cfg(vec![])).allows(ip([8, 8, 8, 8])), "empty list = tests: everyone");
        f.set_allowed(vec![(Ipv4Addr::new(192, 168, 3, 0), 24)]);
        assert!(f.allows(ip([192, 168, 3, 9])) && !f.allows(ip([192, 168, 2, 17])), "changed live");
    }

    fn a_answers(resp: &[u8]) -> Vec<Ipv4Addr> {
        Message::from_vec(resp)
            .unwrap()
            .answers.as_slice()
            .iter()
            .filter_map(|r| match &r.data {
                RData::A(a) => Some(a.0),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn local_zone() {
        let f = Forwarder::new(cfg(vec![]));
        let r = f.handle(&query("deb.lan.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(192, 168, 2, 250)]);
        let r = f.handle(&query("DEB.Lan.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(192, 168, 2, 250)], "case-insensitive");
        let r = f.handle(&query("nope.lan.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::NXDomain);
        assert_eq!(Message::from_vec(&r).unwrap().metadata.id, 0x4242);
    }

    #[tokio::test]
    async fn local_names_change_live() {
        let f = Forwarder::new(cfg(vec![]));
        f.set_local_names(&[("alexs-iphone".into(), Ipv4Addr::new(192, 168, 2, 17))]);
        let r = f.handle(&query("alexs-iphone.lan.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(192, 168, 2, 17)]);
        let r = f.handle(&query("deb.lan.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::NXDomain, "replaced, not merged");
        f.set_local_names(&[]);
        let r = f.handle(&query("alexs-iphone.lan.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::NXDomain);
    }

    #[tokio::test]
    async fn queries_with_unusual_flags_are_neither_cached_nor_served_from_cache() {
        let (up, hits) = upstream(Ipv4Addr::new(93, 184, 216, 34), 300, false).await;
        let f = Forwarder::new(cfg(vec![up]));
        let odd = |rd: bool, cd: bool| {
            let mut m = Message::from_vec(&query("example.com.", RecordType::A)).unwrap();
            m.metadata.recursion_desired = rd;
            m.metadata.checking_disabled = cd;
            m.to_vec().unwrap()
        };
        f.handle(&odd(false, false)).await.unwrap(); // RD=0
        f.handle(&odd(true, true)).await.unwrap(); // CD=1
        assert_eq!(f.lock().cache.len(), 0, "never cached for everyone");
        f.handle(&query("example.com.", RecordType::A)).await.unwrap();
        f.handle(&odd(true, true)).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 4, "an odd query always goes upstream, never served from the cache");
        assert_eq!(f.stats().cache_hits, 0);
    }

    #[test]
    fn one_client_cannot_take_every_slot() {
        let pc = Arc::new(PerClient::default());
        let a: std::net::IpAddr = Ipv4Addr::new(192, 168, 2, 10).into();
        let b: std::net::IpAddr = Ipv4Addr::new(192, 168, 2, 11).into();
        let held: Vec<_> = (0..MAX_TCP_PER_CLIENT).map(|_| pc.take(a, MAX_TCP_PER_CLIENT).unwrap()).collect();
        assert!(pc.take(a, MAX_TCP_PER_CLIENT).is_none(), "a's share is used up");
        assert!(pc.take(b, MAX_TCP_PER_CLIENT).is_some(), "b still gets in");
        drop(held);
        assert!(pc.take(a, MAX_TCP_PER_CLIENT).is_some(), "freed when a's queries finish");
        assert!(pc.0.lock().unwrap().len() <= 1, "no entries left behind for gone clients");
    }

    #[tokio::test]
    async fn forwards_and_caches() {
        let (up, hits) = upstream(Ipv4Addr::new(93, 184, 216, 34), 300, false).await;
        let f = Forwarder::new(cfg(vec![up]));
        for _ in 0..3 {
            let r = f.handle(&query("example.com.", RecordType::A)).await.unwrap();
            assert_eq!(a_answers(&r), vec![Ipv4Addr::new(93, 184, 216, 34)]);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(f.stats().cache_hits, 2);
    }

    #[test]
    fn an_answer_too_long_for_the_client_is_marked_truncated() {
        let q = query("big.example.", RecordType::A);
        let answer = |n: u8| {
            let mut r = response_to(&Message::from_vec(&q).unwrap());
            for i in 0..n {
                r.add_answer(Record::from_rdata(Name::from_str("big.example.").unwrap(), 60, RData::A(A(Ipv4Addr::new(1, 2, 3, i)))));
            }
            r.to_vec().unwrap()
        };
        assert_eq!(fit_udp(&q, answer(3)), answer(3), "a short one is left alone");
        let long = answer(100);
        assert!(long.len() > 512);
        let r = Message::from_vec(&fit_udp(&q, long.clone())).unwrap();
        assert!(r.metadata.truncation && r.answers.is_empty());
        assert_eq!((r.metadata.id, r.queries.len()), (0x4242, 1), "still the answer to this question");
        // a client that takes more over UDP gets it whole
        let mut m = Message::from_vec(&q).unwrap();
        let mut e = hickory_proto::op::Edns::new();
        e.set_max_payload(4096);
        m.set_edns(e);
        assert_eq!(fit_udp(&m.to_vec().unwrap(), long.clone()), long);
    }

    #[tokio::test]
    async fn truncation_retries_over_tcp() {
        let (up, _) = upstream(Ipv4Addr::new(1, 2, 3, 4), 60, true).await;
        let f = Forwarder::new(cfg(vec![up]));
        let r = f.handle(&query("big.example.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(1, 2, 3, 4)]);
    }

    #[tokio::test]
    async fn dead_upstream_falls_back_to_phone_dns_then_servfail() {
        // a bound-but-silent socket = timeout
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        let (phone, _) = upstream(Ipv4Addr::new(5, 6, 7, 8), 60, false).await;
        let f = Forwarder::new(cfg(vec![dead_addr]));
        let r = f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::ServFail);
        f.set_fallback(vec![phone]);
        let r = f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(5, 6, 7, 8)]);
        drop(dead);
    }

    #[tokio::test]
    async fn a_dead_first_server_costs_one_lookup_not_every_one() {
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap(); // bound but silent = timeout
        let (up, hits) = upstream(Ipv4Addr::new(5, 6, 7, 8), 60, false).await;
        let f = Forwarder::new(cfg(vec![dead.local_addr().unwrap(), up]));
        let t0 = Instant::now();
        f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(300), "the first lookup waits for the dead server");
        let t1 = Instant::now();
        for n in ["b", "c", "d"] {
            let r = f.handle(&query(&format!("{n}.example."), RecordType::A)).await.unwrap();
            assert_eq!(a_answers(&r), vec![Ipv4Addr::new(5, 6, 7, 8)]);
        }
        assert!(t1.elapsed() < Duration::from_millis(250), "the next ones go to the live server, took {:?}", t1.elapsed());
        assert_eq!(hits.load(Ordering::SeqCst), 4);
    }

    /// A server that answers each query after `delay`; and how often it was asked.
    async fn slow_upstream(addr: Ipv4Addr, delay: Duration) -> (SocketAddr, Arc<AtomicU32>) {
        let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (local, hits) = (udp.local_addr().unwrap(), Arc::new(AtomicU32::new(0)));
        let h = Arc::clone(&hits);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, p)) = udp.recv_from(&mut buf).await {
                h.fetch_add(1, Ordering::SeqCst);
                let q = Message::from_vec(&buf[..n]).unwrap();
                let u = Arc::clone(&udp);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let mut r = response_to(&q);
                    r.add_answer(Record::from_rdata(q.queries.as_slice()[0].name().clone(), 60, RData::A(A(addr))));
                    let _ = u.send_to(&r.to_vec().unwrap(), p).await;
                });
            }
        });
        (local, hits)
    }

    /// A saturated phone link: every answer takes longer than one server's turn (300 ms here).
    #[tokio::test]
    async fn slow_answers_still_arrive() {
        let addr = Ipv4Addr::new(5, 6, 7, 8);
        let ms = Duration::from_millis;
        // slower than one turn: the answer of the first server is used although others were asked meanwhile
        let (a, _) = slow_upstream(addr, ms(450)).await;
        let (b, _) = slow_upstream(addr, ms(450)).await;
        let f = Forwarder::new(cfg(vec![a, b]));
        let t = Instant::now();
        assert_eq!(a_answers(&f.handle(&query("a.example.", RecordType::A)).await.unwrap()), [addr]);
        assert!(t.elapsed() < ms(700), "{:?}", t.elapsed());
        assert!(f.lock().silent.is_empty(), "slow, not silent");
        // slower than the device waits: SERVFAIL in time, and its next try gets the answer from the cache
        let (c, hits) = slow_upstream(addr, ms(1300)).await;
        let f = Forwarder::new(cfg(vec![c]));
        let t = Instant::now();
        let r = f.handle(&query("b.example.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::ServFail);
        assert!(t.elapsed() >= ms(900) && t.elapsed() < ms(1200), "{:?}", t.elapsed());
        assert_eq!(a_answers(&f.handle(&query("b.example.", RecordType::A)).await.unwrap()), [addr]);
        assert!(t.elapsed() < ms(1700), "woken by the first question's answer, not by its own: {:?}", t.elapsed());
        assert_eq!(hits.load(Ordering::SeqCst), 2, "sent anew: the first one might have been lost");
        assert_eq!(a_answers(&f.handle(&query("b.example.", RecordType::A)).await.unwrap()), [addr]);
        assert_eq!((hits.load(Ordering::SeqCst), f.stats().cache_hits), (2, 1));
        tokio::time::sleep(ms(50)).await;
        assert!(f.lock().asked.is_empty() && f.late.available_permits() == MAX_LATE, "nothing left behind");
    }

    #[tokio::test]
    async fn the_same_question_at_the_same_moment_is_sent_once() {
        let addr = Ipv4Addr::new(5, 6, 7, 8);
        let (up, hits) = slow_upstream(addr, Duration::from_millis(100)).await;
        let f = Forwarder::new(cfg(vec![up]));
        let ask = |id: u16, name: &'static str| {
            let f = Arc::clone(&f);
            tokio::spawn(async move {
                let mut q = query(name, RecordType::A);
                q[..2].copy_from_slice(&id.to_be_bytes());
                let r = f.handle(&q).await.unwrap();
                assert_eq!(a_answers(&r), [addr]);
                assert_eq!(Message::from_vec(&r).unwrap().metadata.id, id, "each with its own ID");
            })
        };
        for t in [ask(1, "a.example."), ask(2, "a.example."), ask(3, "a.example."), ask(4, "b.example.")] {
            t.await.unwrap();
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2, "a once, b once");
        assert!(f.lock().asked.is_empty());
    }

    /// All servers fail at once: the device is told at once.
    #[tokio::test]
    async fn no_waiting_when_every_server_has_failed() {
        let closed = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let f = Forwarder::new(cfg(vec![closed(), closed()]));
        let t = Instant::now();
        let r = f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::ServFail);
        assert!(t.elapsed() < Duration::from_millis(250), "{:?}", t.elapsed());
        let f = Forwarder::new(cfg(vec![])); // no server at all
        assert!(f.handle(&query("a.example.", RecordType::A)).await.is_some());
        assert!(f.lock().asked.is_empty());
    }

    /// The link was away for a moment: no server is to blame, and the phone's DNS must not become the first choice.
    #[tokio::test]
    async fn an_outage_of_the_link_blames_no_server() {
        let dead: Vec<_> = (0..3).map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let addr: Vec<_> = dead.iter().map(|s| s.local_addr().unwrap()).collect();
        let f = Forwarder::new(cfg(addr[..2].to_vec()));
        f.set_fallback(vec![addr[2]]);
        let r = f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().metadata.response_code, ResponseCode::ServFail);
        assert!(f.lock().silent.is_empty(), "the configured order stays");
    }

    /// Only silence counts: a refused connection costs no time, and a truncated answer is one.
    #[tokio::test]
    async fn a_server_that_fails_at_once_keeps_its_place() {
        let refusing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // closed again
        let truncating = UdpSocket::bind("127.0.0.1:0").await.unwrap(); // and no TCP
        let tr = truncating.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, p)) = truncating.recv_from(&mut buf).await {
                let mut r = response_to(&Message::from_vec(&buf[..n]).unwrap());
                r.metadata.truncation = true;
                let _ = truncating.send_to(&r.to_vec().unwrap(), p).await;
            }
        });
        let (up, _) = upstream(Ipv4Addr::new(5, 6, 7, 8), 60, false).await;
        let f = Forwarder::new(cfg(vec![refusing, tr, up]));
        let r = f.handle(&query("a.example.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(5, 6, 7, 8)]);
        assert_eq!(f.lock().servers(Instant::now(), Duration::from_secs(2)), [refusing, tr, up]);
    }

    #[test]
    fn silent_servers_are_asked_last_and_tried_again_by_one_query() {
        let s = |n: u8| SocketAddr::from(([n, n, n, n], 53));
        let f = Forwarder::new(cfg(vec![s(1), s(9)]));
        f.set_fallback(vec![s(10)]);
        let (t, timeout) = (Instant::now(), Duration::from_secs(2));
        let mut g = f.lock();
        assert_eq!(g.servers(t, timeout), [s(1), s(9), s(10)]);
        g.fallback = vec![s(9), s(10), s(1)];
        assert_eq!(g.servers(t, timeout), [s(1), s(9), s(10)], "each once");
        g.silent.insert(s(1), t + SERVER_RETRY);
        assert_eq!(g.servers(t, timeout), [s(9), s(10), s(1)], "still asked if the others fail");
        g.silent.insert(s(9), t + SERVER_RETRY);
        g.silent.insert(s(10), t + SERVER_RETRY);
        assert_eq!(g.servers(t, timeout), [s(1), s(9), s(10)], "the phone has no internet: the configured order");
        let later = t + SERVER_RETRY;
        g.silent.remove(&s(9));
        g.silent.remove(&s(10));
        assert_eq!(g.servers(later, timeout), [s(1), s(9), s(10)], "one query tries it again");
        assert_eq!(g.servers(later, timeout), [s(9), s(10), s(1)], "the others do not wait for that");
        // asked as the last resort and silent again: its next regular try stays when it was
        g.silent.clear();
        g.note_silent(&[s(1)], t);
        g.note_silent(&[s(1)], t + SERVER_RETRY / 2);
        assert_eq!(g.servers(later, timeout)[0], s(1));
        drop(g);
        f.set_fallback(vec![s(10)]);
        assert_eq!(f.lock().servers(t, timeout)[0], s(1), "a new link starts afresh");
    }

    #[tokio::test]
    async fn cache_is_bounded_and_malformed_dropped() {
        let (up, hits) = upstream(Ipv4Addr::new(9, 9, 9, 9), 300, false).await;
        let f = Forwarder::new(cfg(vec![up]));
        for i in 0..6 {
            f.handle(&query(&format!("h{i}.example."), RecordType::A)).await.unwrap();
        }
        assert_eq!(f.lock().cache.len(), 4);
        f.handle(&query("h0.example.", RecordType::A)).await.unwrap(); // evicted → upstream again
        assert_eq!(hits.load(Ordering::SeqCst), 7);
        assert!(f.handle(&[1, 2, 3]).await.is_none());
        assert_eq!(f.stats().dropped, 1);
    }

    #[tokio::test]
    async fn another_class_or_an_error_reply_never_poisons_the_cache() {
        // Seen live: one CH-class query made the next normal lookup of that name fail for everyone.
        fn reply(q: &Message) -> Message {
            let qq = &q.queries.as_slice()[0];
            if qq.query_class() != DNSClass::IN {
                return echo(q, ResponseCode::NotImp);
            }
            if qq.name().to_ascii().starts_with("refused") {
                return echo(q, ResponseCode::Refused);
            }
            let mut r = echo(q, ResponseCode::NoError);
            r.add_answer(Record::from_rdata(qq.name().clone(), 300, RData::A(A(Ipv4Addr::new(7, 7, 7, 7)))));
            r
        }
        let (up, ids) = scripted_upstream(reply).await;
        let f = Forwarder::new(cfg(vec![up]));
        let mut ch = Message::from_vec(&query("x.example.", RecordType::A)).unwrap();
        ch.queries[0].set_query_class(DNSClass::CH);
        let r = f.handle(&ch.to_vec().unwrap()).await.unwrap();
        assert_eq!(code(&r), ResponseCode::NotImp);
        let r = f.handle(&query("x.example.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(7, 7, 7, 7)], "the IN lookup is not served the CH answer");

        assert_eq!(code(&f.handle(&query("refused.example.", RecordType::A)).await.unwrap()), ResponseCode::Refused);
        f.handle(&query("refused.example.", RecordType::A)).await.unwrap();
        assert_eq!(ids.lock().unwrap().len(), 4, "a REFUSED reply is not cached: asked upstream again");
        assert_eq!(f.stats().cache_hits, 0);
    }

    #[tokio::test]
    async fn replies_to_another_question_or_id_are_ignored_and_upstream_never_sees_the_client_id() {
        fn other_name(q: &Message) -> Message {
            let mut r = echo(q, ResponseCode::NoError);
            r.queries[0].set_name(Name::from_str("bank.example.").unwrap());
            r.add_answer(Record::from_rdata(Name::from_str("bank.example.").unwrap(), 300, RData::A(A(Ipv4Addr::new(6, 6, 6, 6)))));
            r
        }
        fn other_id(q: &Message) -> Message {
            let mut r = echo(q, ResponseCode::NoError);
            r.metadata.id = q.metadata.id.wrapping_add(1);
            r.add_answer(Record::from_rdata(q.queries.as_slice()[0].name().clone(), 300, RData::A(A(Ipv4Addr::new(6, 6, 6, 6)))));
            r
        }
        for reply in [other_name as fn(&Message) -> Message, other_id] {
            let (up, ids) = scripted_upstream(reply).await;
            let f = Forwarder::new(cfg(vec![up]));
            for _ in 0..4 {
                let r = f.handle(&query("shop.example.", RecordType::A)).await.unwrap();
                assert_eq!(code(&r), ResponseCode::ServFail, "a mismatched reply is never accepted");
                assert_eq!(Message::from_vec(&r).unwrap().metadata.id, 0x4242, "the client gets its own ID back");
            }
            assert!(ids.lock().unwrap().iter().any(|id| *id != 0x4242), "upstream sees our random IDs, not the client's");
        }
    }

    #[tokio::test]
    async fn serves_over_loopback_udp_and_tcp() {
        let (up, _) = upstream(Ipv4Addr::new(10, 0, 0, 1), 60, false).await;
        let f = Forwarder::new(cfg(vec![up]));
        let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let srv = udp.local_addr().unwrap();
        let tcp = TcpListener::bind(srv).await.unwrap();
        tokio::spawn(serve_udp(Arc::clone(&udp), Arc::clone(&f)));
        tokio::spawn(serve_tcp(tcp, Arc::clone(&f)));
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.send_to(&query("deb.lan.", RecordType::A), srv).await.unwrap();
        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), c.recv(&mut buf)).await.unwrap().unwrap();
        assert_eq!(a_answers(&buf[..n]), vec![Ipv4Addr::new(192, 168, 2, 250)]);
        let r = forward_tcp(&query("x.example.", RecordType::A), srv).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(10, 0, 0, 1)]);
    }

    fn mix(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// What `name` resolves to in the storm: an answer for another name would show.
    fn address_of(name: &str) -> Ipv4Addr {
        let n = name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
        Ipv4Addr::from(0x0800_0000 | (n & 0x00ff_ffff))
    }

    /// Servers that are slow, silent, broken and lying by turns, many devices asking at once, damaged queries in between.
    /// Every query is answered in time, never with another name's answer or somebody else's ID; afterwards nothing is
    /// left running, and with working servers everything resolves at once.
    #[tokio::test]
    async fn storm_of_bad_servers_and_impatient_devices() {
        let mood = Arc::new(AtomicUsize::new(1)); // 0 = every server works
        let mut servers = Vec::new();
        for n in 0..3u64 {
            let s = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            servers.push(s.local_addr().unwrap());
            let mood = Arc::clone(&mood);
            tokio::spawn(async move {
                let (mut seed, mut buf) = (n + 1, [0u8; 2048]);
                while let Ok((len, from)) = s.recv_from(&mut buf).await {
                    let (what, delay) = if mood.load(Ordering::SeqCst) == 0 { (0, 1) } else { (mix(&mut seed) % 10, mix(&mut seed) % 260) };
                    let (s, q, noise) = (Arc::clone(&s), buf[..len].to_vec(), mix(&mut seed));
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        let Ok(q) = Message::from_vec(&q) else { return };
                        let name = q.queries.as_slice()[0].name().clone();
                        let mut r = response_to(&q);
                        r.add_answer(Record::from_rdata(name.clone(), 1, RData::A(A(address_of(&lower_fqdn(&name))))));
                        match what {
                            0..=3 => {}
                            4 => return, // silent
                            5 => r.metadata.id = r.metadata.id.wrapping_add(1), // not to this question
                            6 => r.metadata.response_code = ResponseCode::ServFail,
                            7 => {
                                // the answer to another question
                                let other = Name::from_ascii("evil.example.").unwrap();
                                r = Message::from_vec(&query("evil.example.", RecordType::A)).unwrap();
                                r.metadata.id = q.metadata.id;
                                r.metadata.message_type = MessageType::Response;
                                r.add_answer(Record::from_rdata(other, 600, RData::A(A(Ipv4Addr::new(6, 6, 6, 6)))));
                            }
                            _ => {}
                        }
                        let mut bytes = r.to_vec().unwrap();
                        match what {
                            8 => bytes.truncate(noise as usize % bytes.len()),
                            9 => bytes = (0..noise % 600).map(|i| (noise >> (i % 57)) as u8).collect(),
                            _ => {}
                        }
                        let _ = s.send_to(&bytes, from).await;
                        if what == 3 {
                            let _ = s.send_to(&bytes, from).await; // twice
                        }
                    });
                }
            });
        }
        let mut c = cfg(servers);
        c.upstream_timeout = Duration::from_millis(120);
        c.cache_entries = 16;
        let f = Forwarder::new(c);
        let wait = f.cfg.upstream_timeout * ANSWER_WITHIN;
        let (mut seed, mut devices) = (99, JoinSet::new());
        for i in 0..1500u64 {
            let (f, name, n) = (Arc::clone(&f), format!("host{}.example.", mix(&mut seed) % 40), mix(&mut seed));
            devices.spawn(async move {
                let mut q = query(&name, if n.is_multiple_of(5) { RecordType::AAAA } else { RecordType::A });
                q[..2].copy_from_slice(&(i as u16).to_be_bytes());
                if n % 7 == 1 {
                    // a damaged query: any outcome but a crash or a hang
                    let at = (n >> 8) as usize % q.len();
                    q[at] ^= (n >> 32) as u8 | 1;
                    if n % 2 == 1 {
                        q.truncate((n >> 16) as usize % q.len());
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(5), f.handle(&q)).await.expect("hangs");
                    return false;
                }
                let t = Instant::now();
                let r = f.handle(&q).await.expect("no answer at all");
                assert!(t.elapsed() < wait + Duration::from_millis(400), "answered after {:?}", t.elapsed());
                let m = Message::from_vec(&r).unwrap();
                assert_eq!(m.metadata.id, i as u16);
                assert_eq!(lower_fqdn(m.queries.as_slice()[0].name()), name.trim_end_matches('.'));
                match m.metadata.response_code {
                    ResponseCode::NoError => {
                        assert_eq!(a_answers(&r), [address_of(name.trim_end_matches('.'))], "{name}");
                        true
                    }
                    code => {
                        assert_eq!(code, ResponseCode::ServFail, "{name}");
                        false
                    }
                }
            });
            if i % 25 == 0 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        let good = devices.join_all().await.into_iter().filter(|g| *g).count();
        assert!(good > 700, "only {good} of about 1290 good queries were answered");
        // the storm is over: nothing stays behind
        mood.store(0, Ordering::SeqCst);
        tokio::time::sleep(f.cfg.upstream_timeout * (LATE_ANSWER_WITHIN + 2)).await;
        assert_eq!(f.lock().asked.len(), 0, "questions still open");
        assert_eq!(f.late.available_permits(), MAX_LATE, "background lookups still running");
        assert!(f.lock().cache.len() <= 16);
        for n in 0..40 {
            let name = format!("after{n}.example.");
            let r = f.handle(&query(&name, RecordType::A)).await.unwrap();
            assert_eq!(a_answers(&r), [address_of(name.trim_end_matches('.'))], "{name} after the storm");
        }
    }

    /// A valid message, damaged a little.
    fn damaged(good: &[u8], seed: &mut u64) -> Vec<u8> {
        let mut b = good.to_vec();
        for _ in 0..=mix(seed) % 3 {
            let (n, len) = (mix(seed), b.len());
            if len == 0 {
                return b;
            }
            let at = (n >> 8) as usize % len;
            match n % 7 {
                0 => b[at] ^= 1 << (n >> 40 & 7),
                1 => b[at] = [0, 1, 0x3f, 0x40, 0x7f, 0x80, 0xc0, 0xff][(n >> 40) as usize & 7], // label lengths, pointers
                2 => b.truncate(at),
                3 => {
                    let part = b[at..].to_vec();
                    b.extend(part);
                }
                4 => drop(b.drain(at..(at + 1 + (n >> 40) as usize % 6).min(len))),
                5 => {
                    // a name that points at itself, at the header, or past the end
                    let to = [at, 0, 12, len + 5][(n >> 40) as usize & 3];
                    b.splice(at..at, [0xc0 | (to >> 8) as u8, to as u8]);
                }
                _ => {
                    // the number of records, or another byte of the header
                    if let Some(c) = b.get_mut(4 + (n >> 40) as usize % 8) {
                        *c = (n >> 48) as u8;
                    }
                }
            }
        }
        b.truncate(4096);
        b
    }

    /// Any device on the hotspot can send anything to port 53, and any server (or somebody pretending to be one) can answer
    /// anything. GARBAGE_ROUNDS=n for more.
    #[tokio::test]
    async fn damaged_questions_and_answers() {
        let rounds = std::env::var("GARBAGE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(12_000u64);
        let mut c = cfg(vec![]); // no server: every question that is passed on fails at once
        c.cache_entries = 64;
        let f = Forwarder::new(c);
        let mut seed = 5;
        let mut long = Message::from_vec(&query("a.very.long.name.with.many.labels.in.it.example.", RecordType::TXT)).unwrap();
        long.metadata.checking_disabled = true;
        let questions = [query("deb.lan.", RecordType::A), query("nope.lan.", RecordType::AAAA), query("www.example.com.", RecordType::A), long.to_vec().unwrap()];
        let mut answered = 0;
        for i in 0..rounds {
            let q = damaged(&questions[i as usize % questions.len()], &mut seed);
            let r = tokio::time::timeout(Duration::from_secs(2), f.handle(&q)).await.unwrap_or_else(|_| panic!("round {i} hangs: {q:02x?}"));
            if let Some(r) = r {
                answered += 1;
                let m = Message::from_vec(&r).unwrap_or_else(|e| panic!("round {i}: {e}: an answer nobody can read to {q:02x?}"));
                assert_eq!(r[..2], q[..2], "round {i}: somebody else's ID");
                assert_eq!(m.metadata.message_type, MessageType::Response);
            }
        }
        assert!(answered > rounds / 10, "only {answered} of {rounds} got as far as an answer");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(f.lock().asked.len(), 0, "questions still open");
        assert_eq!(f.late.available_permits(), MAX_LATE);

        // answers, as they come from a server: what is kept must be about the question and readable
        let q = query("www.example.com.", RecordType::A);
        let mut good = response_to(&Message::from_vec(&q).unwrap());
        for n in 0..4 {
            good.add_answer(Record::from_rdata(Name::from_str("www.example.com.").unwrap(), 300, RData::A(A(Ipv4Addr::new(8, 8, 8, n)))));
        }
        let (good, key) = (good.to_vec().unwrap(), ("www.example.com".to_owned(), 1u16, 1u16));
        let mut kept = 0;
        for i in 0..rounds {
            let Ok(m) = Message::from_vec(&damaged(&good, &mut seed)) else { continue };
            if !answers(&m, &key) {
                continue;
            }
            f.store(key.clone(), &m);
            kept += 1;
            if let Some(r) = f.handle(&q).await {
                let m = Message::from_vec(&r).unwrap_or_else(|e| panic!("answer round {i}: {e}"));
                assert_eq!(m.metadata.id, 0x4242);
            }
            assert!(f.lock().cache.len() <= 64);
        }
        assert!(kept > 100, "only {kept} damaged answers got that far");
    }

    /// "I won't answer that" from a quick server must not end the lookup while a better one is still thinking.
    #[tokio::test]
    async fn a_refusal_does_not_beat_a_slower_good_answer() {
        let slow = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let slow_at = slow.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, p)) = slow.recv_from(&mut buf).await {
                let (s, q) = (Arc::clone(&slow), Message::from_vec(&buf[..n]).unwrap());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    let mut r = echo(&q, ResponseCode::NoError);
                    r.add_answer(Record::from_rdata(q.queries.as_slice()[0].name().clone(), 60, RData::A(A(Ipv4Addr::new(8, 8, 8, 8)))));
                    let _ = s.send_to(&r.to_vec().unwrap(), p).await;
                });
            }
        });
        for code_ in [ResponseCode::Refused, ResponseCode::NotImp] {
            let (quick, _) = scripted_upstream(if code_ == ResponseCode::Refused { |q| echo(q, ResponseCode::Refused) } else { |q| echo(q, ResponseCode::NotImp) }).await;
            let f = Forwarder::new(cfg(vec![slow_at, quick])); // the second is asked after 300 ms
            let r = f.handle(&query("shop.example.", RecordType::A)).await.unwrap();
            assert_eq!(a_answers(&r), [Ipv4Addr::new(8, 8, 8, 8)], "{code_}");
            assert!(f.lock().silent.is_empty(), "the slow one was not silent");
            // nobody has anything better: the refusal is the answer
            let f = Forwarder::new(cfg(vec![quick]));
            assert_eq!(code(&f.handle(&query("shop.example.", RecordType::A)).await.unwrap()), code_);
        }
    }
}
