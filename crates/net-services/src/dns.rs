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

type Key = (String, u16);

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

    /// Handle one wire-format query. `None` = drop (malformed / not a query).
    pub async fn handle(&self, query: &[u8]) -> Option<Vec<u8>> {
        let Ok(q) = Message::from_vec(query) else {
            self.lock().stats.dropped += 1;
            return None;
        };
        if q.message_type() != MessageType::Query || q.op_code() != OpCode::Query || q.queries().len() != 1 {
            self.lock().stats.dropped += 1;
            return None;
        }
        self.lock().stats.queries += 1;
        let question = q.queries()[0].clone();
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
                    r.set_response_code(ResponseCode::NoError);
                }
                None => {
                    r.set_response_code(ResponseCode::NXDomain);
                }
            }
            return r.to_vec().ok();
        }

        let key: Key = (qname, u16::from(question.query_type()));
        // ---- cache
        {
            let mut g = self.lock();
            let now = Instant::now();
            if let Some(e) = g.cache.get(&key)
                && e.expires > now
            {
                let left = e.expires.saturating_duration_since(now).as_secs() as u32;
                let mut ans = e.answer.clone();
                let _ = e.inserted_ttl;
                ans.set_id(q.id());
                for rec in ans.answers_mut() {
                    rec.set_ttl(left.min(rec.ttl()));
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
        for server in servers {
            self.lock().stats.upstream_queries += 1;
            match forward(query, server, self.cfg.upstream_timeout).await {
                Some(resp) => {
                    let Ok(mut msg) = Message::from_vec(&resp) else { continue };
                    if msg.id() != q.id() {
                        continue;
                    }
                    if msg.response_code() == ResponseCode::ServFail {
                        continue;
                    }
                    self.store(key, &msg);
                    msg.set_id(q.id());
                    return msg.to_vec().ok();
                }
                None => continue,
            }
        }
        self.lock().stats.servfail += 1;
        let mut r = response_to(&q);
        r.set_response_code(ResponseCode::ServFail);
        r.to_vec().ok()
    }

    fn store(&self, key: Key, msg: &Message) {
        let ttl = if msg.answers().is_empty() {
            NEGATIVE_TTL
        } else {
            msg.answers().iter().map(|r| r.ttl()).min().unwrap_or(0).min(MAX_TTL)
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

fn response_to(q: &Message) -> Message {
    let mut r = Message::new();
    r.set_id(q.id());
    r.set_message_type(MessageType::Response);
    r.set_op_code(OpCode::Query);
    r.set_recursion_desired(q.recursion_desired());
    r.set_recursion_available(true);
    for qq in q.queries() {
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
    let truncated = Message::from_vec(&buf).map(|m| m.truncated()).unwrap_or(false);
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
        let q = buf[..n].to_vec();
        let (s, f) = (Arc::clone(&sock), Arc::clone(&fwd));
        tokio::spawn(async move {
            if let Some(resp) = f.handle(&q).await {
                let _ = s.send_to(&resp, peer).await;
            }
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

/// Serve DNS over TCP (RFC 7766 framing), one task per connection, 10 s idle timeout.
pub async fn serve_tcp(listener: TcpListener, fwd: Arc<Forwarder>) -> std::io::Result<()> {
    let mut errors = 0u32;
    loop {
        let mut s = match listener.accept().await {
            Ok((s, peer)) => {
                errors = 0;
                if !fwd.allows(peer.ip()) {
                    continue; // not a LAN client: close at once
                }
                s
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
        let f = Arc::clone(&fwd);
        tokio::spawn(async move {
            loop {
                let mut l = [0u8; 2];
                let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut l)).await else {
                    return;
                };
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(l))];
                if s.read_exact(&mut q).await.is_err() {
                    return;
                }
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
        let mut m = Message::new();
        m.set_id(0x4242);
        m.set_message_type(MessageType::Query);
        m.set_recursion_desired(true);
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
                r.set_truncated(true);
            } else {
                r.add_answer(Record::from_rdata(q.queries()[0].name().clone(), ttl, RData::A(A(addr))));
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
            .answers()
            .iter()
            .filter_map(|r| match r.data() {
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
        assert_eq!(Message::from_vec(&r).unwrap().response_code(), ResponseCode::NXDomain);
        assert_eq!(Message::from_vec(&r).unwrap().id(), 0x4242);
    }

    #[tokio::test]
    async fn local_names_change_live() {
        let f = Forwarder::new(cfg(vec![]));
        f.set_local_names(&[("alexs-iphone".into(), Ipv4Addr::new(192, 168, 2, 17))]);
        let r = f.handle(&query("alexs-iphone.lan.", RecordType::A)).await.unwrap();
        assert_eq!(a_answers(&r), vec![Ipv4Addr::new(192, 168, 2, 17)]);
        let r = f.handle(&query("deb.lan.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().response_code(), ResponseCode::NXDomain, "replaced, not merged");
        f.set_local_names(&[]);
        let r = f.handle(&query("alexs-iphone.lan.", RecordType::A)).await.unwrap();
        assert_eq!(Message::from_vec(&r).unwrap().response_code(), ResponseCode::NXDomain);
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
        assert_eq!(Message::from_vec(&r).unwrap().response_code(), ResponseCode::ServFail);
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
