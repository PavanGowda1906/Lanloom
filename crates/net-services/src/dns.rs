use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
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

struct Inner {
    cache: HashMap<Key, CacheEntry>,
    order: VecDeque<Key>,
    stats: Stats,
    fallback: Vec<SocketAddr>,
    /// Configured upstreams (changeable live from Settings).
    upstreams: Vec<SocketAddr>,
}

pub struct Forwarder {
    cfg: ForwarderConfig,
    zone: Mutex<HashMap<String, Ipv4Addr>>,
    domain: String,
    /// Clients allowed to query (live: the LAN subnets change with Sharing and wired ports).
    allowed: Mutex<Vec<(Ipv4Addr, u8)>>,
    inner: Mutex<Inner>,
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
            inner: Mutex::new(Inner {
                cache: HashMap::new(),
                order: VecDeque::new(),
                stats: Stats::default(),
                fallback: Vec::new(),
                upstreams,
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
        self.lock().upstreams = servers;
    }

    /// The phone's DHCP DNS, used after the configured upstreams (updated when the link re-addresses).
    pub fn set_fallback(&self, servers: Vec<SocketAddr>) {
        self.lock().fallback = servers;
    }

    pub fn stats(&self) -> Stats {
        self.lock().stats
    }

    fn note_dropped(&self) {
        self.lock().stats.dropped += 1;
    }

    /// Handle one wire-format query. `None` = drop (malformed / not a query).
    pub async fn handle(&self, query: &[u8]) -> Option<Vec<u8>> {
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

        // ---- upstreams in order (configured first, then phone fallback)
        let servers: Vec<SocketAddr> = {
            let g = self.lock();
            g.upstreams.iter().chain(g.fallback.iter()).copied().collect()
        };
        // Upstream sees our own random ID, not the client's: a reply is accepted only with that ID and the same
        // question, so a forged reply has to guess the ID as well as the source port.
        let up_id = upstream_id();
        let mut upstream_query = query.to_vec();
        upstream_query[..2].copy_from_slice(&up_id.to_be_bytes()); // parsed above: at least a 12-byte header
        for server in servers {
            self.lock().stats.upstream_queries += 1;
            match forward(&upstream_query, server, self.cfg.upstream_timeout).await {
                Some(resp) => {
                    let Ok(mut msg) = Message::from_vec(&resp) else { continue };
                    if msg.metadata.id != up_id || !answers(&msg, &key) {
                        continue;
                    }
                    if msg.metadata.response_code == ResponseCode::ServFail {
                        continue;
                    }
                    // Only real answers are kept: a REFUSED / NOTIMP / FORMERR one client provoked must not be
                    // served to every other client for the next 30 s.
                    if cacheable
                        && resp.len() <= MAX_CACHED_ANSWER
                        && matches!(msg.metadata.response_code, ResponseCode::NoError | ResponseCode::NXDomain)
                    {
                        self.store(key, &msg);
                    }
                    msg.metadata.id = q.metadata.id;
                    return msg.to_vec().ok();
                }
                None => continue,
            }
        }
        self.lock().stats.servfail += 1;
        let mut r = response_to(&q);
        r.metadata.response_code = ResponseCode::ServFail;
        r.to_vec().ok()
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

/// UDP first; if the reply is truncated, retry over TCP.
async fn forward(query: &[u8], server: SocketAddr, timeout: Duration) -> Option<Vec<u8>> {
    let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().ok()?;
    let sock = UdpSocket::bind(bind).await.ok()?;
    sock.connect(server).await.ok()?;
    sock.send(query).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(timeout, sock.recv(&mut buf)).await.ok()?.ok()?;
    buf.truncate(n);
    let truncated = Message::from_vec(&buf).map(|m| m.metadata.truncation).unwrap_or(false);
    if !truncated {
        return Some(buf);
    }
    tokio::time::timeout(timeout, forward_tcp(query, server)).await.ok()?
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
                let _ = s.send_to(&resp, peer).await;
            }
            drop(permit);
            drop(slot);
        });
    }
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
    use std::sync::atomic::{AtomicU32, Ordering};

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
}
