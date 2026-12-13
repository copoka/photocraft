//! The cabinet's side of a live room: its front door, its identity and its commit storage.
//!
//! The adapter owns the room; what surrounds it is the cabinet's (`INTEGRATION.md` «Открытие и
//! сохранение», TASK §7):
//!
//! * [`CommitStore`] keeps the file a commit produced on disk. The [`CommitFile`] the production
//!   sink fills is drained into it, and `latest` hands the bytes back after the process restarted —
//!   and refuses a store whose file and manifest disagree instead of serving a damaged file;
//! * [`CabinetKey`] signs the participant identity the cabinet authenticated. The relay host trusts
//!   `?peer=` only because the cabinet put it there: a ticket names the peer, the room, the role
//!   and an expiry, and a name, room, role or expiry the cabinet did not sign is refused. The role
//!   lives in the ticket because it is the cabinet's decision, not the client's: a page that
//!   claims `role=owner` is still a viewer if the ticket says so;
//! * [`TlsFront`] is the TLS listener in front of the relay's plain socket. It reads the
//!   certificate and the key once at startup, terminates TLS (rustls over the `ring` provider the
//!   workspace already builds), verifies the ticket of the upgrade request and hands the relay the
//!   verified head unchanged, so the relay's own door re-reads the same ticket and takes the peer
//!   and the granted role from it. The wire and the adapter's contract do not change.
//!
//! The MAC is keyed BLAKE3, not a public-key signature: the key stays on the cabinet's server side
//! and never enters a URL, a log or an error. A refused connection answers a bare `403`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::ServerConfig;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ServerConnection, StreamOwned};
use thiserror::Error;

use photocraft_collab_adapter::Role;

use crate::collab_commit::{CommitFile, CommitFormat};

/// The committed file and the manifest that describes it.
const COMMIT_FILE: &str = "commit.bin";
const COMMIT_MANIFEST: &str = "commit.json";
/// The most an upgrade request head may take, as on the relay's own socket.
const MAX_HEAD: usize = 16 * 1024;
/// How long the front door holds the TLS stream in one read before the other direction may write.
/// rustls keeps its deframer state across the retry, so a short read is not a lost record; a read
/// that times out also yields the thread, or the reader would win the lock every time.
const READ_SLICE: Duration = Duration::from_millis(2);

/// A commit the cabinet keeps: the file, the room version it belongs to and its digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCommit {
    /// Which file the commit is.
    pub format: CommitFormat,
    /// The room version the commit serialised.
    pub version: u64,
    /// The stored file.
    pub bytes: Vec<u8>,
    /// BLAKE3 of `bytes`, hex; `latest` checks it before it hands the file back.
    pub digest: String,
}

/// Why the store could not read or write a commit.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The store's directory or one of its files could not be reached.
    #[error("the commit store: {0}")]
    Io(String),
    /// The manifest and the file disagree, or one outlived the other: the store will not serve it.
    #[error("the commit store refuses {}: {reason}", .path.display())]
    Corrupt {
        /// The file that is not what the manifest says.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
}

/// The cabinet's storage of the last commit, one directory per room.
///
/// The relay's commit point writes it and whatever serves the file reads it, before and after a
/// restart. Neither file is replaced in place: bytes and manifest go through a synced `.tmp` and a
/// rename, bytes first, manifest last, so the manifest is the commit point. A process that stops
/// between the two leaves a store `latest` refuses rather than a file with the wrong version.
#[derive(Clone, Debug)]
pub struct CommitStore {
    dir: PathBuf,
}

/// What the manifest says, and the only thing `latest` trusts before it checks the bytes.
#[derive(serde::Deserialize, serde::Serialize)]
struct Manifest {
    format: String,
    version: u64,
    bytes: u64,
    digest: String,
}

impl CommitStore {
    /// Open (and create) the directory a room's commits live in.
    pub fn open(dir: impl Into<PathBuf>) -> Result<CommitStore, StoreError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|error| StoreError::Io(format!("{}: {error}", dir.display())))?;
        Ok(CommitStore { dir })
    }

    /// The directory the store keeps its files in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Store `bytes` as the room's newest commit and return what was stored.
    pub fn store(&self, format: CommitFormat, version: u64, bytes: &[u8]) -> Result<StoredCommit, StoreError> {
        let digest = blake3::hash(bytes).to_hex().to_string();
        let manifest = Manifest { format: format_name(format).to_owned(), version, bytes: bytes.len() as u64, digest: digest.clone() };
        let manifest = serde_json::to_vec(&manifest).map_err(|error| StoreError::Io(format!("the manifest: {error}")))?;
        write_atomic(&self.dir.join(COMMIT_FILE), bytes)?;
        write_atomic(&self.dir.join(COMMIT_MANIFEST), &manifest)?;
        Ok(StoredCommit { format, version, bytes: bytes.to_vec(), digest })
    }

    /// The newest commit, or `None` while the room has never committed.
    ///
    /// The file is checked against the manifest — size, then digest — before it is handed out; a
    /// mismatch, a manifest without its file and an unreadable manifest are all a refusal, not a
    /// file: the two are written together and half of them is not a version.
    pub fn latest(&self) -> Result<Option<StoredCommit>, StoreError> {
        let manifest_path = self.dir.join(COMMIT_MANIFEST);
        let text = match fs::read(&manifest_path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StoreError::Io(format!("{}: {error}", manifest_path.display()))),
        };
        let manifest: Manifest = serde_json::from_slice(&text).map_err(|error| corrupt(&manifest_path, format!("the manifest is not JSON: {error}")))?;
        let format = match manifest.format.as_str() {
            "pcraft" => CommitFormat::Pcraft,
            "psd" => CommitFormat::Psd,
            other => return Err(corrupt(&manifest_path, format!("the manifest's format is {other:?}"))),
        };
        let file = self.dir.join(COMMIT_FILE);
        let bytes = fs::read(&file).map_err(|error| corrupt(&file, format!("the manifest names a file this store does not hold: {error}")))?;
        if bytes.len() as u64 != manifest.bytes {
            return Err(corrupt(&file, format!("{} bytes, the manifest says {}", bytes.len(), manifest.bytes)));
        }
        let digest = blake3::hash(&bytes).to_hex().to_string();
        if digest != manifest.digest {
            return Err(corrupt(&file, "the bytes are not the digest the manifest signed".to_owned()));
        }
        Ok(Some(StoredCommit { format, version: manifest.version, bytes, digest }))
    }

    /// Take the pending commit out of the sink's [`CommitFile`] and store it under `version`.
    ///
    /// `version` is the one the sink's [`CommitReceipt`](photocraft_collab_adapter::CommitReceipt)
    /// named — the relay's version of the document it serialised, not a guess from the store.
    /// `Ok(None)` means no commit was waiting. A refusing store loses the pending bytes: the sink
    /// overwrites them on the next commit, and a refused file is not one the cabinet serves.
    pub fn drain(&self, format: CommitFormat, version: u64, file: &CommitFile) -> Result<Option<StoredCommit>, StoreError> {
        let Some(bytes) = file.take().map_err(StoreError::Io)? else { return Ok(None) };
        self.store(format, version, &bytes).map(Some)
    }
}

fn format_name(format: CommitFormat) -> &'static str {
    match format {
        CommitFormat::Pcraft => "pcraft",
        CommitFormat::Psd => "psd",
    }
}

fn corrupt(path: &Path, reason: String) -> StoreError {
    StoreError::Corrupt { path: path.to_owned(), reason }
}

/// Write `data` to `path` through a synced temporary file and a rename: a reader sees the old file
/// or the new one, never half of either.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), StoreError> {
    let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| StoreError::Io(format!("{}: not a file name", path.display())))?;
    let tmp = path.with_file_name(format!("{name}.tmp"));
    let mut file = File::create(&tmp).map_err(|error| StoreError::Io(format!("{}: {error}", tmp.display())))?;
    file.write_all(data).and_then(|()| file.sync_all()).map_err(|error| StoreError::Io(format!("{}: {error}", tmp.display())))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|error| StoreError::Io(format!("{}: {error}", path.display())))
}

/// The cabinet's signing key: 32 secret bytes.
///
/// The cabinet issues a ticket when it has authenticated a participant; the front door and any
/// other server-side reader verify it with the same key. The key is never printed — `Debug`
/// redacts it — and no error carries it.
#[derive(Clone)]
pub struct CabinetKey([u8; 32]);

impl CabinetKey {
    /// A key from the 32 bytes the cabinet generated and keeps (a file, a secret mount).
    pub fn from_bytes(bytes: [u8; 32]) -> CabinetKey {
        CabinetKey(bytes)
    }

    /// Read the key from `path`: 32 raw bytes, or their 64 hex characters plus a newline.
    pub fn from_file(path: impl AsRef<Path>) -> Result<CabinetKey, IdentityError> {
        let path = path.as_ref();
        let raw = fs::read(path).map_err(|error| IdentityError::Key { path: path.to_owned(), message: error.to_string() })?;
        let refused = |message: &str| IdentityError::Key { path: path.to_owned(), message: message.to_owned() };
        let trimmed: Vec<u8> = raw.iter().copied().filter(|byte| !byte.is_ascii_whitespace()).collect();
        if trimmed.len() == 64 {
            let mut key = [0u8; 32];
            for (index, byte) in key.iter_mut().enumerate() {
                let pair = std::str::from_utf8(&trimmed[index * 2..index * 2 + 2]).map_err(|_| refused("the key is not hex"))?;
                *byte = u8::from_str_radix(pair, 16).map_err(|_| refused("the key is not hex"))?;
            }
            return Ok(CabinetKey(key));
        }
        let Ok(key) = <[u8; 32]>::try_from(raw.as_slice()) else { return Err(refused("the key is neither 32 bytes nor 64 hex characters")) };
        Ok(CabinetKey(key))
    }

    /// Sign `peer` for `room` at `role` until `expires` (Unix seconds) and return the ticket.
    ///
    /// A name the relay host would not serve is refused here, where the cabinet still knows whom
    /// it authenticated, rather than at the door.
    pub fn issue(&self, peer: &str, room: &str, role: Role, expires: u64) -> Result<String, IdentityError> {
        narrow_peer(peer)?;
        Ok(format!("{peer}.{}.{expires}.{}", role_name(role), self.mac(room, peer, role_name(role), expires)))
    }

    /// Check a ticket against the room and the clock and return the identity it carries.
    pub fn verify(&self, ticket: &str, room: &str, now: u64) -> Result<SignedIdentity, IdentityError> {
        let mut parts = ticket.split('.');
        let (Some(peer), Some(role), Some(expires), Some(mac), None) = (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(IdentityError::Malformed(ticket.chars().take(64).collect()));
        };
        let expires: u64 = expires.parse().map_err(|_| IdentityError::Malformed(ticket.chars().take(64).collect()))?;
        narrow_peer(peer)?;
        // The MAC is checked before the clock and before the role is read: an expired or edited
        // ticket the cabinet did not sign is a forgery, and that is the reason worth reporting.
        if !constant_time_eq(mac, &self.mac(room, peer, role, expires)) {
            return Err(IdentityError::Forgery);
        }
        let Some(role) = parse_role(role) else {
            return Err(IdentityError::Malformed(ticket.chars().take(64).collect()));
        };
        if now >= expires {
            return Err(IdentityError::Expired { expires, now });
        }
        Ok(SignedIdentity { peer: peer.to_owned(), role, expires })
    }

    /// The upgrade target of a participant the cabinet just authenticated: `/session?peer=…&ticket=…`.
    pub fn target(&self, peer: &str, room: &str, role: Role, now: u64, ttl: u64) -> Result<String, IdentityError> {
        let ticket = self.issue(peer, room, role, now.saturating_add(ttl))?;
        Ok(format!("/session?peer={peer}&ticket={ticket}"))
    }

    /// The identity an upgrade request target carries, or why it carries none.
    ///
    /// Only a ticket is an identity: a target with a bare `peer=` is what a client that was never
    /// authenticated sends, and it is [`IdentityError::Unsigned`].
    pub fn identity_of_target(&self, target: &str, room: &str, now: u64) -> Result<SignedIdentity, IdentityError> {
        let query = target.split_once('?').map(|(_, query)| query).unwrap_or_default();
        let ticket = query.split('&').find_map(|pair| pair.strip_prefix("ticket=")).ok_or(IdentityError::Unsigned)?;
        let identity = self.verify(ticket, room, now)?;
        if let Some(claimed) = query.split('&').find_map(|pair| pair.strip_prefix("peer=")) {
            // The target may repeat the name for readability, never a different one.
            if claimed != identity.peer {
                return Err(IdentityError::Forgery);
            }
        }
        Ok(identity)
    }

    fn mac(&self, room: &str, peer: &str, role: &str, expires: u64) -> String {
        let mut input = Vec::with_capacity(56 + room.len() + peer.len());
        input.extend_from_slice(b"photocraft-identity-2\0");
        input.extend_from_slice(room.as_bytes());
        input.push(0);
        input.extend_from_slice(peer.as_bytes());
        input.push(0);
        input.extend_from_slice(role.as_bytes());
        input.push(0);
        input.extend_from_slice(&expires.to_be_bytes());
        blake3::keyed_hash(&self.0, &input).to_hex().to_string()
    }
}

impl std::fmt::Debug for CabinetKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CabinetKey(<redacted>)")
    }
}

/// The identity a ticket names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedIdentity {
    /// The participant the cabinet authenticated.
    pub peer: String,
    /// What the cabinet lets this participant do. A viewer reads and shows presence; the relay
    /// refuses its edits, its undo and a commit from it before anything is sequenced.
    pub role: Role,
    /// Unix seconds after which the ticket is not an identity any more.
    pub expires: u64,
}

/// Why a ticket is not an identity.
#[derive(Debug, Error)]
pub enum IdentityError {
    /// The key file could not be read or is not a key.
    #[error("the cabinet key {}: {message}", .path.display())]
    Key {
        /// The file.
        path: PathBuf,
        /// What the reader reported.
        message: String,
    },
    /// A name the relay's host would refuse.
    #[error("the cabinet does not name {0:?} as a participant")]
    Peer(String),
    /// A ticket that is not `peer.role.expiry.mac` with a role this build knows and a numeric expiry.
    #[error("the ticket {0:?} is malformed")]
    Malformed(String),
    /// An upgrade target with a name but no ticket.
    #[error("the request names a peer but carries no ticket")]
    Unsigned,
    /// The ticket expired before this connection.
    #[error("the ticket expired at {expires}, the clock is {now}")]
    Expired {
        /// The expiry the ticket carries.
        expires: u64,
        /// The clock the ticket was checked against.
        now: u64,
    },
    /// The MAC does not hold: another room, another key, or an edited name or expiry.
    #[error("the ticket is not the one the cabinet signed for this room")]
    Forgery,
}

/// A participant name the relay host serves: ASCII letters, digits, `-`, `_`, at most 64 bytes
/// (the same narrow rule as `RelayHost`).
fn narrow_peer(peer: &str) -> Result<(), IdentityError> {
    if peer.is_empty() || peer.len() > 64 || !peer.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return Err(IdentityError::Peer(peer.chars().take(64).collect()));
    }
    Ok(())
}

/// Compare two MACs without telling the caller where they differ.
fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// The role as the ticket and the page spell it.
fn role_name(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Editor => "editor",
        Role::Owner => "owner",
    }
}

/// The role a signed ticket names, if it names one this build knows.
fn parse_role(name: &str) -> Option<Role> {
    match name {
        "viewer" => Some(Role::Viewer),
        "editor" => Some(Role::Editor),
        "owner" => Some(Role::Owner),
        _ => None,
    }
}

/// Why the front door could not be built.
#[derive(Debug, Error)]
pub enum FrontError {
    /// The certificate file could not be read or holds no PEM certificate.
    #[error("certificate {}: {message}", .path.display())]
    Certificate {
        /// The file.
        path: PathBuf,
        /// What the reader reported.
        message: String,
    },
    /// The private key file could not be read or holds no PEM private key.
    #[error("private key {}: {message}", .path.display())]
    Key {
        /// The file.
        path: PathBuf,
        /// What the reader reported.
        message: String,
    },
    /// The certificate and the key do not form a TLS server.
    #[error("the certificate and the key do not form a TLS server: {0}")]
    Config(String),
    /// The socket refused to bind.
    #[error("the TLS front door: {0}")]
    Io(#[from] io::Error),
}

/// The TLS listener in front of the relay's plain socket.
///
/// The cabinet terminates TLS and authenticates the user; the relay's socket speaks `ws://` and
/// trusts the peer name and the role in the ticket because nothing reaches it without this door.
/// The door reads the upgrade head and verifies the cabinet's ticket against the room — a bare
/// `?peer=`, an expired or forged ticket and a ticket for another room answer `403` and never
/// reach the relay. A verified head is passed on as it is: the relay's own door checks the same
/// ticket again and takes the peer and the granted role from it, so an identity cannot be split
/// across the hop. After the head the door is a byte pipe, so the wire and the relay stay exactly
/// as they were.
pub struct TlsFront {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl TlsFront {
    /// Listen on `addr` (`"0.0.0.0:8443"`, `"127.0.0.1:0"`) in front of `upstream`.
    ///
    /// The certificate and the key are read before the listener binds, so a bad pair fails at
    /// startup, not on the first browser. The certificate file may hold the whole chain, leaf
    /// first; the key may be PKCS #8, PKCS #1 or SEC1: the PEM reader picks by its section name.
    pub fn bind(
        key: CabinetKey,
        room: impl Into<String>,
        upstream: SocketAddr,
        certificate: impl AsRef<Path>,
        private_key: impl AsRef<Path>,
        addr: &str,
    ) -> Result<TlsFront, FrontError> {
        let config = server_config(certificate.as_ref(), private_key.as_ref())?;
        let listener = TcpListener::bind(addr)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let room = Arc::new(room.into());
        let accept = std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(socket) = incoming else { continue };
                let (key, room, config) = (key.clone(), Arc::clone(&room), Arc::clone(&config));
                std::thread::spawn(move || serve(socket, config, &key, &room, upstream));
            }
        });
        Ok(TlsFront { addr, stop, accept: Some(accept) })
    }

    /// The address the listener is bound to (resolved, so a `:0` bind reports its port).
    pub fn addr(&self) -> SocketAddr {
        self.addr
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

impl Drop for TlsFront {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for TlsFront {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsFront").field("addr", &self.addr).finish()
    }
}

fn server_config(certificate: &Path, key: &Path) -> Result<Arc<ServerConfig>, FrontError> {
    let pem = fs::read(certificate).map_err(|error| FrontError::Certificate { path: certificate.to_owned(), message: error.to_string() })?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| FrontError::Certificate { path: certificate.to_owned(), message: error.to_string() })?;
    if certificates.is_empty() {
        return Err(FrontError::Certificate { path: certificate.to_owned(), message: "no PEM certificate in the file".to_owned() });
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|error| FrontError::Key { path: key.to_owned(), message: error.to_string() })?;
    ServerConfig::builder().with_no_client_auth().with_single_cert(certificates, key).map(Arc::new).map_err(|error| FrontError::Config(error.to_string()))
}

/// Serve one connection: handshake, verified identity, then bytes.
fn serve(socket: TcpStream, config: Arc<ServerConfig>, key: &CabinetKey, room: &str, upstream: SocketAddr) {
    let Ok(connection) = ServerConnection::new(config) else { return };
    let mut tls = StreamOwned::new(connection, socket);
    let Ok(head) = read_head(&mut tls) else { return refuse(&mut tls) };
    let Ok(target) = head.lines().next().and_then(|line| line.split_whitespace().nth(1)).ok_or(()) else { return refuse(&mut tls) };
    if key.identity_of_target(target, room, now()).is_err() {
        return refuse(&mut tls);
    }
    let Some(rewritten) = forwarded_head(&head) else { return refuse(&mut tls) };
    let Ok(mut up) = TcpStream::connect(upstream) else { return refuse(&mut tls) };
    if up.write_all(rewritten.as_bytes()).and_then(|()| up.flush()).is_err() {
        return refuse(&mut tls);
    }
    bridge(tls, up);
}

/// Read the upgrade request head, `\r\n\r\n` included, without trusting its length.
fn read_head(tls: &mut impl Read) -> Result<String, io::Error> {
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while head.len() < MAX_HEAD {
        match tls.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    return String::from_utf8(head).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the request head is not UTF-8"));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "the request head never ends"))
}

/// The head the relay is given: the one the door verified, unchanged.
///
/// The relay's own door verifies the same ticket and takes the peer **and the role** from it, so
/// the door must not strip either: rewriting the target down to `?peer=` would leave the relay
/// with a name it has to trust and no role at all. Only the shape of the request is checked here.
fn forwarded_head(head: &str) -> Option<String> {
    let request_line = head.split("\r\n").next()?;
    let mut parts = request_line.split_whitespace();
    let (Some("GET"), Some(_), Some(_)) = (parts.next(), parts.next(), parts.next()) else { return None };
    if parts.next().is_some() {
        return None;
    }
    Some(head.to_owned())
}

/// Answer `403` and end the TLS stream politely: no reason, no document, no key.
fn refuse(tls: &mut StreamOwned<ServerConnection, TcpStream>) {
    let _ = tls.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

/// Copy the two directions until either side ends.
///
/// One TLS stream cannot be cloned into two threads, so the writer takes it between the reader's
/// short reads ([`READ_SLICE`]); rustls keeps a partial record across the retry.
fn bridge(tls: StreamOwned<ServerConnection, TcpStream>, up: TcpStream) {
    let tls = Arc::new(Mutex::new(tls));
    let Ok(mut down) = up.try_clone() else { return };
    let writer = Arc::clone(&tls);
    let upstream_to_client = std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match down.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let Ok(mut tls) = writer.lock() else { return };
                    if tls.write_all(&buf[..read]).and_then(|()| tls.flush()).is_err() {
                        return;
                    }
                }
            }
        }
        if let Ok(mut tls) = writer.lock() {
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });

    if let Ok(tls) = tls.lock() {
        let _ = tls.sock.set_read_timeout(Some(READ_SLICE));
    }
    let mut up = up;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let read = {
            let Ok(mut tls) = tls.lock() else { break };
            match tls.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    drop(tls);
                    std::thread::yield_now();
                    continue;
                }
                Err(_) => break,
            }
        };
        if up.write_all(&buf[..read]).and_then(|()| up.flush()).is_err() {
            break;
        }
    }
    let _ = up.shutdown(Shutdown::Both);
    let _ = upstream_to_client.join();
}

/// Unix seconds. `0` before the epoch, which no ticket outlives.
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}
