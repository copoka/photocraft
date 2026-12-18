//! One room behind one TCP listener: the ticket door, the health probes and the relay's service.
//!
//! [`Server`] binds a listener and serves one authoritative room ([`MockRelay`] in this crate's
//! tests; a durable room in a deployment implements the same handle). Each accepted socket is
//! read up to its request head and answered as one of three things:
//!
//! * `GET /healthz` with no ticket: `{"status":"ok","connections":N}`. A load balancer may probe
//!   the listener without holding a secret.
//! * `GET /metrics` with no ticket: the counters below in the Prometheus text format. They carry
//!   no peer name, no room content and no ticket.
//! * a WebSocket upgrade: the cabinet's ticket in the target is verified with
//!   [`CabinetKey::identity_of_target`] before the upgrade is answered, so a connection without a
//!   valid ticket never becomes a relay peer. Only then is the socket upgraded and handed to a
//!   [`RelayService`] on its own thread.
//!
//! The door trusts nothing else: the peer name **and the role** come from the verified ticket,
//! never from the query and never from the client's join — the relay is granted the role before
//! the first frame, and it refuses a viewer's tile delta, undo and commit on that grant. A refusal
//! names a fixed reason instead of echoing the target. Nothing in this crate
//! logs — no document bytes, no ticket, no peer list leave through a print or a panic message.
//!
//! ## Limits
//!
//! [`Limits::max_connections`] caps the upgraded connections the listener serves at once: a
//! reservation is taken when an upgrade is accepted, so a burst cannot spawn unbounded relay
//! threads, and a dial over the cap is answered `503` before its upgrade. A probe never takes a
//! slot, so a full room still answers `/healthz` and `/metrics`. [`Limits::max_frame_bytes`] is
//! the socket's payload cap, checked before allocation; a frame over it closes that connection and
//! counts as `refused_frame`. The wire's own [`MAX_WIRE_TEXT`] remains the ceiling.
//!
//! ## Deployment
//!
//! The cabinet terminates TLS (`TlsFront`) and authenticates the user; this listener speaks
//! `ws://` and is reached either directly or through that door, which forwards the verified name.
//! The room, the key and the store are deployment inputs: this crate owns the socket, the door and
//! the counters, not the files.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use photocraft_collab_adapter::wire::{MAX_WIRE_TEXT, WireError};
use photocraft_collab_adapter::{DocumentCodec, MockRelay, RelayService, Role, TcpWebSocket, Wire};
use photocraft_io::collab_cabinet::{CabinetKey, IdentityError};
use photocraft_io::collab_codec::codec_factory;

use crate::door::{self, Route};

/// The socket caps of one listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Upgraded connections served at once (one relay thread each). Probes take no slot, so the
    /// room stays observable while it is full.
    pub max_connections: usize,
    /// The largest WebSocket payload in either direction, checked before allocation.
    pub max_frame_bytes: usize,
    /// How long a dial may take to send its request head. A head read stops at 16 KiB, and the
    /// timeout is cleared once the upgrade starts: an idle peer is not a slow handshake.
    pub head_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        // Enough for the participants of one room on one cabinet host, small enough that a burst
        // fails as a refusal rather than as a thread the box cannot carry.
        Limits { max_connections: 64, max_frame_bytes: MAX_WIRE_TEXT, head_timeout: Duration::from_secs(5) }
    }
}

/// What one listener serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The room the cabinet's tickets are issued for; a ticket for another room is a forgery.
    pub room: String,
    /// The socket caps.
    pub limits: Limits,
}

impl Config {
    /// A room with the default caps.
    pub fn new(room: impl Into<String>) -> Config {
        Config { room: room.into(), limits: Limits::default() }
    }
}

/// The counters one listener keeps, and the health a load balancer reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    /// Upgraded connections in service.
    pub live: usize,
    /// Upgraded connections the door let through.
    pub accepted: u64,
    /// Connections refused because the target carried no valid cabinet ticket.
    pub refused_ticket: u64,
    /// Dials refused because the listener already held [`Limits::max_connections`].
    pub refused_limit: u64,
    /// Connections closed because a frame exceeded [`Limits::max_frame_bytes`].
    pub refused_frame: u64,
    /// Connections refused because the request head was not a request this listener serves.
    pub refused_handshake: u64,
    /// Frames received and parsed by the relay.
    pub frames_in: u64,
    /// Frames the relay wrote.
    pub frames_out: u64,
}

impl Metrics {
    /// The Prometheus text exposition of these counters: names, no peers, no content.
    pub fn prometheus(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("# TYPE photocraft_collab_connections_live gauge\n");
        out.push_str(&format!("photocraft_collab_connections_live {}\n", self.live));
        out.push_str("# TYPE photocraft_collab_connections_total counter\n");
        out.push_str(&format!("photocraft_collab_connections_total {}\n", self.accepted));
        out.push_str("# TYPE photocraft_collab_refused_total counter\n");
        out.push_str(&format!("photocraft_collab_refused_total{{reason=\"ticket\"}} {}\n", self.refused_ticket));
        out.push_str(&format!("photocraft_collab_refused_total{{reason=\"limit\"}} {}\n", self.refused_limit));
        out.push_str(&format!("photocraft_collab_refused_total{{reason=\"frame\"}} {}\n", self.refused_frame));
        out.push_str(&format!("photocraft_collab_refused_total{{reason=\"handshake\"}} {}\n", self.refused_handshake));
        out.push_str("# TYPE photocraft_collab_frames_total counter\n");
        out.push_str(&format!("photocraft_collab_frames_total{{direction=\"in\"}} {}\n", self.frames_in));
        out.push_str(&format!("photocraft_collab_frames_total{{direction=\"out\"}} {}\n", self.frames_out));
        out
    }
}

/// Why the listener could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The socket refused to bind.
    #[error("the collab listener: {0}")]
    Bind(#[from] std::io::Error),
}

/// One room behind one TCP listener.
pub struct Server {
    addr: SocketAddr,
    room: Arc<Room>,
    stop: Arc<AtomicBool>,
    live: Arc<AtomicUsize>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    /// Bind `addr` (`"127.0.0.1:0"` for an ephemeral port) and start serving `relay`.
    ///
    /// The cabinet listener carries the production `.pcraft` document codec
    /// (`photocraft_io::collab_codec::FormatCodec`) by default, so a structural step
    /// (`WireChanges::structure`) and a join from a compacted journal (`ServerMsg::Joined::document`)
    /// travel on the envelope of every connection. [`Self::bind_with`] replaces the factory when a
    /// deployment needs another codec.
    pub fn bind(relay: MockRelay, key: CabinetKey, config: Config, addr: &str) -> Result<Server, ServerError> {
        Self::bind_with(relay, key, config, addr, codec_factory())
    }

    /// Bind `addr` and serve `relay`, giving every connection its own codec from `codec`.
    ///
    /// The factory is called once per accepted socket: a [`DocumentCodec`] may keep scratch state,
    /// and the codec runs on that connection's thread.
    pub fn bind_with(
        relay: MockRelay,
        key: CabinetKey,
        config: Config,
        addr: &str,
        codec: Arc<dyn Fn() -> Box<dyn DocumentCodec> + Send + Sync>,
    ) -> Result<Server, ServerError> {
        let listener = TcpListener::bind(addr)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let live = Arc::new(AtomicUsize::new(0));
        let room = Arc::new(Room {
            relay,
            key,
            room: Arc::from(config.room),
            limits: config.limits,
            codec,
            stats: Arc::new(Stats::default()),
            live: Arc::clone(&live),
        });
        let thread_stop = Arc::clone(&stop);
        let thread_room = Arc::clone(&room);
        let accept = std::thread::spawn(move || accept_loop(listener, thread_room, thread_stop));
        Ok(Server { addr, room, stop, live, accept: Some(accept) })
    }

    /// The address the listener is bound to (resolved, so a `:0` bind reports its port).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The room's name: the value tickets are signed for.
    pub fn room(&self) -> &str {
        &self.room.room
    }

    /// The URL a peer the cabinet authenticated dials, with a ticket valid for `ttl` seconds.
    ///
    /// The ticket is the cabinet's `peer.role.expiry.mac`; the caller issues it the way it issues
    /// one for [`TlsFront`](photocraft_io::collab_cabinet::TlsFront), from the same key. The role
    /// is the cabinet's decision: the relay grants it from this ticket and ignores what the client
    /// claims in its join.
    pub fn url(&self, peer: &str, role: Role, now: u64, ttl: u64) -> Result<String, IdentityError> {
        let target = self.room.key.target(peer, &self.room.room, role, now, ttl)?;
        Ok(format!("ws://{}{target}", self.addr))
    }

    /// Upgraded connections in service.
    pub fn live_connections(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    /// A snapshot of the counters.
    pub fn metrics(&self) -> Metrics {
        self.room.stats.snapshot(self.live_connections())
    }

    /// Stop accepting and wait for the accept thread. Live connections are their peers' to close.
    pub fn shutdown(&mut self) {
        if self.accept.is_none() {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        // The accept thread is blocked in `accept`: one more dial unblocks it.
        let _ = TcpStream::connect(self.addr);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("addr", &self.addr).field("room", &self.room.room).field("live", &self.live_connections()).finish()
    }
}

/// The listener's shared state: the room, its key, the codec factory, the counters and the live
/// slot count (the one atomic the health probe and the cap read).
struct Room {
    relay: MockRelay,
    key: CabinetKey,
    room: Arc<str>,
    limits: Limits,
    codec: Arc<dyn Fn() -> Box<dyn DocumentCodec> + Send + Sync>,
    stats: Arc<Stats>,
    live: Arc<AtomicUsize>,
}

impl Room {
    /// Answer a probe or an unknown request on the accept thread; no slot is taken.
    ///
    /// `/healthz` and `/metrics` must answer while the room is full (a load balancer cannot hold
    /// a ticket, and a full room is exactly when its health matters), so they never reserve one.
    fn probe(&self, head: &str, stream: &mut TcpStream) {
        match door::route(head) {
            Route::Health => {
                let body = format!("{{\"status\":\"ok\",\"connections\":{}}}", self.live.load(Ordering::SeqCst));
                door::answer(stream, "200 OK", "application/json", &body);
            }
            Route::Metrics => door::answer(stream, "200 OK", "text/plain; version=0.0.4", &self.stats.snapshot(self.live.load(Ordering::SeqCst)).prometheus()),
            Route::Upgrade { .. } | Route::Other => {
                self.stats.refused_handshake.fetch_add(1, Ordering::Relaxed);
                door::answer(stream, "404 Not Found", "text/plain", "not a collab endpoint\n");
            }
        }
    }

    /// Verify the ticket, answer the upgrade, then serve the relay over the socket.
    fn upgrade(&self, mut stream: TcpStream, head: &str, target: &str) {
        let identity = match self.key.identity_of_target(target, &self.room, unix_now()) {
            Ok(identity) => identity,
            Err(error) => {
                self.stats.refused_ticket.fetch_add(1, Ordering::Relaxed);
                door::answer(&mut stream, "403 Forbidden", "text/plain", &format!("{}\n", ticket_reason(&error)));
                return;
            }
        };
        let Ok((mut socket, _)) = TcpWebSocket::accept_head(stream, head) else {
            self.stats.refused_handshake.fetch_add(1, Ordering::Relaxed);
            return;
        };
        socket.set_frame_limit(self.limits.max_frame_bytes);
        self.stats.accepted.fetch_add(1, Ordering::Relaxed);
        // The role is the cabinet's, signed in the ticket and verified above: the relay is told
        // before the connection speaks a frame, so a viewer that claims `Owner` in its join still
        // reads, and its tile deltas, undo and commit are refused on the relay's authority.
        self.relay.grant(&identity.peer, identity.role);
        let counted = CountedSocket { socket, stats: Arc::clone(&self.stats) };
        RelayService::with_codec(self.relay.clone(), identity.peer, (self.codec)()).serve(Box::new(counted));
    }
}

/// Why a target is not an identity, as a fixed phrase the client may see.
///
/// Never [`IdentityError`]'s own message: its `Malformed` variant names the first bytes of the
/// ticket, and the ticket is a credential.
fn ticket_reason(error: &IdentityError) -> &'static str {
    match error {
        IdentityError::Unsigned => "the connection carries no cabinet ticket",
        IdentityError::Expired { .. } => "the cabinet ticket expired",
        IdentityError::Forgery => "the ticket is not the one this cabinet signed for the room",
        IdentityError::Malformed(_) => "the cabinet ticket is malformed",
        IdentityError::Peer(_) => "the ticket names no participant",
        IdentityError::Key { .. } => "the door cannot read its key",
    }
}

/// Unix seconds, the clock a ticket's expiry is checked against.
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

fn accept_loop(listener: TcpListener, room: Arc<Room>, stop: Arc<AtomicBool>) {
    for incoming in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        // The head is read on the accept thread, before a slot: a probe is answered without one,
        // a stalled dial is bounded by the timeout, and the relay itself runs on its own thread.
        if stream.set_read_timeout(Some(room.limits.head_timeout)).is_err() {
            continue;
        }
        let mut stream = stream;
        let Ok(head) = TcpWebSocket::read_handshake(&mut stream) else {
            room.stats.refused_handshake.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let Route::Upgrade { target } = door::route(&head) else {
            room.probe(&head, &mut stream);
            continue;
        };
        // The relay connection is long-lived: the head's timeout would cut an idle peer.
        if stream.set_read_timeout(None).is_err() {
            room.stats.refused_handshake.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let target = target.to_owned();
        // Reserve the slot before spawning: a burst meets the cap here, not after N threads exist.
        if room.live.fetch_add(1, Ordering::SeqCst) >= room.limits.max_connections {
            room.live.fetch_sub(1, Ordering::SeqCst);
            room.stats.refused_limit.fetch_add(1, Ordering::Relaxed);
            door::answer(&mut stream, "503 Service Unavailable", "text/plain", "this room holds all the connections it serves\n");
            continue;
        }
        let room = Arc::clone(&room);
        std::thread::spawn(move || {
            room.upgrade(stream, &head, &target);
            room.live.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// The atomics the listener keeps; [`Metrics`] is the snapshot a scrape reads.
#[derive(Default)]
struct Stats {
    accepted: AtomicU64,
    refused_ticket: AtomicU64,
    refused_limit: AtomicU64,
    refused_frame: AtomicU64,
    refused_handshake: AtomicU64,
    frames_in: AtomicU64,
    frames_out: AtomicU64,
}

impl Stats {
    fn snapshot(&self, live: usize) -> Metrics {
        Metrics {
            live,
            accepted: self.accepted.load(Ordering::Relaxed),
            refused_ticket: self.refused_ticket.load(Ordering::Relaxed),
            refused_limit: self.refused_limit.load(Ordering::Relaxed),
            refused_frame: self.refused_frame.load(Ordering::Relaxed),
            refused_handshake: self.refused_handshake.load(Ordering::Relaxed),
            frames_in: self.frames_in.load(Ordering::Relaxed),
            frames_out: self.frames_out.load(Ordering::Relaxed),
        }
    }
}

/// The relay's socket with the counters a scrape reads.
struct CountedSocket {
    socket: TcpWebSocket,
    stats: Arc<Stats>,
}

impl Wire for CountedSocket {
    fn send(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let result = self.socket.send(bytes);
        if result.is_ok() {
            self.stats.frames_out.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn recv(&mut self) -> Result<Vec<u8>, WireError> {
        let result = self.socket.recv();
        match &result {
            Ok(_) => {
                self.stats.frames_in.fetch_add(1, Ordering::Relaxed);
            }
            Err(WireError::TooLarge { .. }) => {
                self.stats.refused_frame.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {}
        }
        result
    }

    fn close(&mut self) {
        self.socket.close();
    }
}
