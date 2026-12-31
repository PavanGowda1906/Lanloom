//! IPC server (PLAN.md §5.1): length-prefixed JSON, closed enums, per-connection rate limit, peer authorization for
//! mutating requests, read-only status socket, push subscriptions.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use router_core::ipc::{Decoder, ErrorCode, Request, Response, Status, encode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::auth::Authorizer;
use crate::core::CoreMsg;

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// Token bucket: `burst` requests, refilled at `per_sec`.
pub struct RateLimit {
    tokens: f64,
    burst: f64,
    per_sec: f64,
    at: Instant,
}

impl RateLimit {
    pub fn new(burst: u32, per_sec: u32) -> Self {
        Self { tokens: f64::from(burst), burst: f64::from(burst), per_sec: f64::from(per_sec), at: Instant::now() }
    }
    pub fn allow(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * self.per_sec).min(self.burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
pub struct ServerCtx {
    pub readonly: bool,
    pub auth: Arc<dyn Authorizer>,
    pub core: mpsc::Sender<CoreMsg>,
    pub events: broadcast::Sender<Status>,
}

/// Connections served at once per socket (the app needs two or three): more are closed at once, so a local
/// process opening thousands cannot exhaust the root broker's file descriptors.
pub const MAX_CONNECTIONS: usize = 32;
/// Of those, for one user (root excepted): another account cannot take every slot and lock the app out.
pub const MAX_PER_USER: usize = 12;
/// A read-only connection that neither asks nor subscribes for this long is closed.
pub const IDLE_READONLY: Duration = Duration::from_secs(30);

/// One user's open connection; counted until dropped.
struct UserSlot(Arc<Mutex<HashMap<u32, usize>>>, u32);

impl UserSlot {
    fn take(open: &Arc<Mutex<HashMap<u32, usize>>>, uid: u32) -> Option<Self> {
        let mut m = open.lock().unwrap_or_else(|p| p.into_inner());
        let n = m.entry(uid).or_insert(0);
        if uid != 0 && *n >= MAX_PER_USER {
            return None;
        }
        *n += 1;
        Some(Self(Arc::clone(open), uid))
    }
}

impl Drop for UserSlot {
    fn drop(&mut self) {
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

pub async fn serve(listener: UnixListener, ctx: ServerCtx) {
    let users = Arc::new(Mutex::new(HashMap::new()));
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((s, _)) => {
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                    tracing::debug!("connection refused: {MAX_CONNECTIONS} already open");
                    drop(s);
                    continue;
                };
                let uid = s.peer_cred().map_or(u32::MAX, |c| c.uid());
                let Some(user) = UserSlot::take(&users, uid) else {
                    tracing::debug!("connection refused: user {uid} already has {MAX_PER_USER} open");
                    continue;
                };
                let c = ctx.clone();
                tokio::spawn(async move {
                    connection(s, c).await;
                    drop(user);
                    drop(permit);
                });
            }
            Err(e) => {
                tracing::warn!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn err(code: ErrorCode, m: &str) -> Response {
    Response::Error { code, message: m.into() }
}

async fn connection(stream: UnixStream, ctx: ServerCtx) {
    let conn = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
    // The code-signature check can take a while: off the async workers, so slow checks cannot stall the broker.
    // (`stream` outlives the blocking call, so the fd stays valid.)
    let fd = stream.as_raw_fd();
    let auth = Arc::clone(&ctx.auth);
    let peer = tokio::task::spawn_blocking(move || auth.identify(fd)).await.ok().flatten();
    let may_mutate = peer.as_ref().is_some_and(|p| ctx.auth.may_mutate(p));
    // Every status this connection gets (answers and pushed events) is redacted unless the peer is root or the
    // console user: other local accounts only learn whether the router is up.
    let read_all = peer.as_ref().is_some_and(|p| ctx.auth.may_read_all(p));
    let (mut rd, mut wr) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<Response>(64);
    let mut writer = tokio::spawn(async move {
        while let Some(r) = out_rx.recv().await {
            let r = match r {
                Response::Status(s) if !read_all => Response::Status(s.redacted()),
                Response::Event(s) if !read_all => Response::Event(s.redacted()),
                r => r,
            };
            let Ok(bytes) = encode(&r) else { continue };
            if wr.write_all(&bytes).await.is_err() {
                return;
            }
        }
    });
    let mut dec = Decoder::default();
    let mut rl = RateLimit::new(40, 20);
    let mut buf = vec![0u8; 8192];
    let mut subscribed = false;
    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    'conn: loop {
        let read = rd.read(&mut buf);
        let n = if ctx.readonly && !subscribed {
            match tokio::time::timeout(IDLE_READONLY, read).await {
                Ok(Ok(n)) if n > 0 => n,
                _ => break, // closed, error, or idle
            }
        } else {
            match read.await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            }
        };
        dec.feed(&buf[..n]);
        loop {
            let req = match dec.next_msg::<Request>() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => {
                    let _ = out_tx.send(err(ErrorCode::BadRequest, &e.to_string())).await;
                    break 'conn;
                }
            };
            if !rl.allow() {
                let _ = out_tx.send(err(ErrorCode::RateLimited, "slow down")).await;
                continue;
            }
            if req.is_mutating() {
                if ctx.readonly {
                    let _ = out_tx.send(err(ErrorCode::ReadOnly, "status socket is read-only")).await;
                    continue;
                }
                if !may_mutate {
                    let _ = out_tx.send(err(ErrorCode::Unauthorized, "peer not authorized")).await;
                    continue;
                }
            }
            if req == Request::Subscribe && !subscribed {
                subscribed = true;
                let mut ev = ctx.events.subscribe();
                let tx = out_tx.clone();
                forwarder = Some(tokio::spawn(async move {
                    loop {
                        match ev.recv().await {
                            Ok(s) => {
                                if tx.send(Response::Event(s)).await.is_err() {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        }
                    }
                }));
            }
            let (rtx, rrx) = oneshot::channel();
            if ctx.core.send(CoreMsg::Request { conn, req, reply: rtx }).await.is_err() {
                break 'conn;
            }
            let r = rrx.await.unwrap_or_else(|_| err(ErrorCode::Internal, "core gone"));
            if out_tx.send(r).await.is_err() {
                break 'conn;
            }
        }
    }
    let _ = ctx.core.send(CoreMsg::Disconnected(conn)).await;
    // Its slot is free again now, not at the next status change; a peer that does not read the last answers gets 5 s.
    if let Some(f) = forwarder {
        f.abort();
    }
    drop(out_tx);
    if tokio::time::timeout(Duration::from_secs(5), &mut writer).await.is_err() {
        writer.abort();
    }
}
