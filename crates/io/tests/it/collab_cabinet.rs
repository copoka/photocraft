//! The cabinet's side of a live room: the commit store across a restart, the signed participant
//! identity, and the TLS front door that carries only a verified identity to the relay.
//!
//! The room itself is the adapter's (`collab_host.rs` covers the file's contents); this case
//! covers what the cabinet owns around it — the file is still there after the process restarted, a
//! damaged store is refused instead of served, an identity the cabinet did not sign never reaches
//! the relay, and a signed one arrives with the peer name and the role the relay host reads.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use photocraft_collab_adapter::{Edit, Role, Session, diff};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer};
use photocraft_geom::{Rect, Size};
use photocraft_io::collab_cabinet::{CabinetKey, CommitStore, IdentityError, StoreError, StoredCommit, TlsFront};
use photocraft_io::collab_commit::{CommitFormat, relay_with_commit};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

/// A key pair generated for this case only: self-signed, `CN=photocraft-cabinet-test`,
/// `subjectAltName=DNS:localhost`, never a deployment certificate.
const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----
MIIBrzCCAVWgAwIBAgIUEIFZkvfTKhvSICc9TT73KzayBLIwCgYIKoZIzj0EAwIw
IjEgMB4GA1UEAwwXcGhvdG9jcmFmdC1jYWJpbmV0LXRlc3QwHhcNMjYxMjEzMDQw
NDE4WhcNMzYxMjEwMDQwNDE4WjAiMSAwHgYDVQQDDBdwaG90b2NyYWZ0LWNhYmlu
ZXQtdGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABDnTzRqxwh8kbYInWYEs
ecG5+3gq8wXo7Lroxg5lvFJ5hgGv0TuYvJj4QDl+w08gipnl/qnk7BExra4/ZxcI
5tujaTBnMB0GA1UdDgQWBBR/0w0w87WWBjL7SfeOzbc5sIZ7TDAfBgNVHSMEGDAW
gBR/0w0w87WWBjL7SfeOzbc5sIZ7TDAPBgNVHRMBAf8EBTADAQH/MBQGA1UdEQQN
MAuCCWxvY2FsaG9zdDAKBggqhkjOPQQDAgNIADBFAiEAtohTvgJs1+Pxq5hY59FV
PuaEUNcqO5gZZy9GY0jSMYECIDhKXPM5bIfwUhI/6V45sOAEB8gOd7+8zWt1enXx
c85y
-----END CERTIFICATE-----
";

const PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgCZyP2+/H95fo+LYm
1f8EGBpI9Kwp4ChYm4ud6uznmhehRANCAAQ5080ascIfJG2CJ1mBLHnBuft4KvMF
6Oy66MYOZbxSeYYBr9E7mLyY+EA5fsNPIIqZ5f6p5OwRMa2uP2cXCObb
-----END PRIVATE KEY-----
";

fn base() -> Document {
    let mut doc = Document::new("cabinet-store", Size::new(320, 240), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
    doc
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("photocraft-cabinet-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory");
    dir
}

/// The file a stored version lives in: named after the version and its digest.
fn version_file(dir: &std::path::Path, version: u64) -> std::path::PathBuf {
    let prefix = format!("commit-{version}-");
    std::fs::read_dir(dir)
        .expect("the store directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".bin")))
        .expect("the version's file")
}

fn paint(doc: &mut Document, x: i32, y: i32, rgba: [f32; 4]) {
    let layer = doc.layers[0].id;
    let surface = doc.layer_mut(layer).expect("a layer").surface_mut().expect("a raster surface");
    let px = photocraft_raster::from_rgba(&surface.format(), rgba);
    surface.fill_rect(Rect::from_xywh(x, y, 8, 8), &px);
}

fn pixel(doc: &Document, x: i32, y: i32) -> [u8; 4] {
    let surface = doc.layers[0].surface().expect("a raster surface");
    surface.rgba(x, y).map(|channel| (channel * 255.0).round() as u8)
}

/// The cabinet's commit point drains the sink's file into the store; a new process finds it.
#[test]
fn a_committed_room_is_still_there_after_a_restart() {
    let dir = scratch("store");
    let (relay, file) = relay_with_commit(base(), CommitFormat::Pcraft);
    let mut owner = relay.connect("cabinet");
    owner.join(Role::Owner, None).expect("the owner joins");
    let receipt = owner.commit().expect("the production sink writes the file");

    let stored = {
        let store = CommitStore::open(&dir).expect("the store opens");
        assert!(store.latest().expect("an empty store reads").is_none(), "a room that never committed has no file");
        let stored = store.drain(CommitFormat::Pcraft, receipt.version, &file).expect("the commit stores").expect("a commit was pending");
        assert_eq!(stored.version, receipt.version, "the store keeps the relay's version");
        assert_eq!(stored.bytes.len() as u64, receipt.bytes, "the stored file is the receipt's size");
        stored
    };

    let reopened = CommitStore::open(&dir).expect("the store reopens");
    let latest = reopened.latest().expect("the store reads").expect("the last commit survived the restart");
    assert_eq!(latest, stored, "a restart hands back the same bytes and version");
    assert!(photocraft_format::is_pcraft(&latest.bytes), "what was stored is the room's file, not an envelope");
    let opened = photocraft_format::load_from_bytes_with(&latest.bytes, &photocraft_format::LoadOptions::default()).expect("the stored file opens");
    assert_eq!(opened.layers.len(), 1, "the room's layer came back from disk");
    assert_eq!(opened.layers[0].name, "Paint");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A store whose file and manifest disagree is refused, never served with the wrong version.
#[test]
fn a_damaged_store_is_refused() {
    let dir = scratch("damaged");
    let store = CommitStore::open(&dir).expect("the store opens");
    let bytes = b"the committed file".to_vec();
    let stored: StoredCommit = store.store(CommitFormat::Psd, 4, &bytes).expect("the commit stores");
    assert_eq!(stored.format, CommitFormat::Psd, "the store remembers which file it holds");

    let file = version_file(&dir, 4);
    let mut damaged = std::fs::read(&file).expect("the committed file");
    damaged[0] ^= 0xff;
    std::fs::write(&file, &damaged).expect("the damaged file");
    assert!(matches!(store.latest(), Err(StoreError::Corrupt { .. })), "flipped bytes are a refusal");

    std::fs::remove_file(&file).expect("the file is gone");
    assert!(matches!(store.latest(), Err(StoreError::Corrupt { .. })), "a manifest without its file is a refusal");

    std::fs::write(dir.join("commit.json"), b"{ not json").expect("the damaged manifest");
    std::fs::write(&file, &bytes).expect("the file is back");
    assert!(matches!(store.latest(), Err(StoreError::Corrupt { .. })), "an unreadable manifest is a refusal");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Several commits of one room are several versions: the newest is the default, and every older
/// one reads back with its own bytes after the process restarted.
#[test]
fn every_commit_is_kept_and_any_version_reads_back_after_a_restart() {
    const STEPS: [([f32; 4], [u8; 4]); 3] =
        [([1.0, 0.0, 0.0, 1.0], [255, 0, 0, 255]), ([0.0, 1.0, 0.0, 1.0], [0, 255, 0, 255]), ([0.0, 0.0, 1.0, 1.0], [0, 0, 255, 255])];

    let dir = scratch("history");
    let store = CommitStore::open(&dir).expect("the store opens");
    assert!(store.latest().expect("an empty store reads").is_none(), "a room that never committed has no file");
    assert!(store.versions().expect("an empty store lists").is_empty(), "an empty store has no versions");

    let (relay, file) = relay_with_commit(base(), CommitFormat::Pcraft);
    let mut owner = relay.connect("alice");
    owner.join(Role::Owner, None).expect("the owner joins");
    let mut stored = Vec::new();
    for (step, (rgba, _)) in STEPS.iter().enumerate() {
        let before = relay.document().expect("the relay holds a document");
        let mut after = before.clone();
        let x = 20 + 20 * step as i32;
        paint(&mut after, x, 20, *rgba);
        let edit = Edit::new("paint.stroke", diff(&before, &after).expect("the stroke reads"));
        owner.submit(edit, relay.head()).expect("the owner paints");
        let receipt = owner.commit().expect("the sink writes the file");
        assert_eq!(receipt.version, relay.head(), "the receipt names the version the commit serialised");
        let version = store.drain(CommitFormat::Pcraft, receipt.version, &file).expect("the commit stores").expect("a commit was pending");
        stored.push(version);
    }
    assert_eq!(stored.iter().map(|commit| commit.version).collect::<Vec<_>>(), vec![1, 2, 3], "three sequential room versions");
    assert_eq!(
        store.versions().expect("the store lists").iter().map(|version| version.version).collect::<Vec<_>>(),
        vec![1, 2, 3],
        "the manifest lists every version, oldest first"
    );

    let reopened = CommitStore::open(&dir).expect("the store reopens");
    assert_eq!(reopened.latest().expect("the store reads").expect("the newest version survived"), stored[2], "the newest commit is the default");
    assert_eq!(
        reopened.versions().expect("the store lists").iter().map(|version| version.version).collect::<Vec<_>>(),
        vec![1, 2, 3],
        "a restart keeps the manifest"
    );
    for (step, older) in stored[..2].iter().enumerate() {
        let read = reopened.read(older.version).expect("the store reads").expect("an older version survived the restart");
        assert_eq!(&read, older, "an older version comes back byte for byte");
        let opened = photocraft_format::load_from_bytes_with(&read.bytes, &photocraft_format::LoadOptions::default()).expect("an older .pcraft opens");
        assert_eq!(pixel(&opened, 20 + 20 * step as i32, 20), STEPS[step].1, "the file is the version it claims");
    }
    assert!(reopened.read(99).expect("the store reads").is_none(), "a version the room never stored is not there");

    let _ = std::fs::remove_dir_all(&dir);
}

/// One damaged version is refused, and the newest one still serves: the refusal is per version.
#[test]
fn a_damaged_version_is_refused_while_the_newest_still_serves() {
    let dir = scratch("damaged-version");
    let store = CommitStore::open(&dir).expect("the store opens");
    store.store(CommitFormat::Pcraft, 1, b"first").expect("the first version stores");
    let second = store.store(CommitFormat::Pcraft, 2, b"second").expect("the second version stores");

    let file = version_file(&dir, 1);
    let mut damaged = std::fs::read(&file).expect("the version's file");
    damaged[0] ^= 0xff;
    std::fs::write(&file, &damaged).expect("the damaged version");
    assert!(matches!(store.read(1), Err(StoreError::Corrupt { .. })), "flipped bytes are a refusal for their version");
    assert_eq!(store.latest().expect("the store reads").expect("the newest version serves"), second);
    assert_eq!(store.read(2).expect("the store reads").expect("the second version serves"), second);

    std::fs::remove_file(version_file(&dir, 2)).expect("the newest file is gone");
    assert!(matches!(store.read(2), Err(StoreError::Corrupt { .. })), "a missing version file is a refusal");
    assert!(matches!(store.latest(), Err(StoreError::Corrupt { .. })), "the newest version cannot be served without its file");
    assert!(matches!(store.read(1), Err(StoreError::Corrupt { .. })), "the damaged version never becomes a file");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A store written before the history (one `commit.bin` and one manifest) still opens, and its
/// version stays readable after the next commit migrates the manifest.
#[test]
fn a_single_commit_store_opens_as_one_version() {
    let dir = scratch("legacy");
    let bytes = b"the committed file".to_vec();
    let digest = blake3::hash(&bytes).to_hex().to_string();
    std::fs::write(dir.join("commit.bin"), &bytes).expect("the legacy file");
    let manifest = format!(r#"{{"format":"psd","version":4,"bytes":{},"digest":"{digest}"}}"#, bytes.len());
    std::fs::write(dir.join("commit.json"), manifest).expect("the legacy manifest");

    let store = CommitStore::open(&dir).expect("the store opens");
    let legacy = store.latest().expect("the legacy store reads").expect("the legacy version survives");
    assert_eq!(legacy.version, 4);
    assert_eq!(legacy.format, CommitFormat::Psd, "the legacy manifest names the file's format");
    assert_eq!(legacy.bytes, bytes);
    assert_eq!(store.read(4).expect("the store reads").expect("the version reads"), legacy);
    assert_eq!(store.versions().expect("the store lists").len(), 1, "the legacy store is one version");

    let next = store.store(CommitFormat::Pcraft, 5, b"next").expect("the next commit stores");
    assert_eq!(store.latest().expect("the store reads").expect("the newest version serves"), next);
    assert_eq!(store.read(4).expect("the store reads").expect("the legacy version still reads"), legacy);
    assert_eq!(store.versions().expect("the store lists").len(), 2, "the migration keeps the legacy version");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Only a ticket the cabinet signed for this room names a participant and the role it was given.
#[test]
fn only_a_signed_ticket_names_a_participant() {
    let key = CabinetKey::from_bytes([9; 32]);
    let clock = 1_765_000_000;
    let target = key.target("alice", "room-1", Role::Editor, clock, 600).expect("alice is nameable");
    let identity = key.identity_of_target(&target, "room-1", clock + 1).expect("the cabinet signed this target");
    assert_eq!(identity.peer, "alice");
    assert_eq!(identity.role, Role::Editor, "the ticket names the role the cabinet granted");
    assert_eq!(identity.expires, clock + 600);

    assert!(matches!(key.identity_of_target("/session?peer=alice", "room-1", clock), Err(IdentityError::Unsigned)));
    assert!(matches!(key.identity_of_target(&target, "room-2", clock), Err(IdentityError::Forgery)), "a ticket is for one room");
    assert!(
        matches!(CabinetKey::from_bytes([8; 32]).identity_of_target(&target, "room-1", clock), Err(IdentityError::Forgery)),
        "only the cabinet's key signs"
    );
    assert!(
        matches!(key.identity_of_target(&target.replace("peer=alice", "peer=mallory"), "room-1", clock), Err(IdentityError::Forgery)),
        "a name cannot be edited in"
    );
    assert!(matches!(key.identity_of_target(&target, "room-1", clock + 600), Err(IdentityError::Expired { .. })), "an expired ticket is not an identity");

    let mut edited = key.issue("bob", "room-1", Role::Viewer, clock + 10).expect("bob is nameable").into_bytes();
    let last = edited.len() - 1;
    edited[last] = if edited[last] == b'0' { b'1' } else { b'0' };
    assert!(
        matches!(key.verify(&String::from_utf8(edited).expect("the ticket stays text"), "room-1", clock), Err(IdentityError::Forgery)),
        "an edited MAC is a forgery"
    );

    assert!(
        matches!(key.target("../etc", "room-1", Role::Editor, clock, 60), Err(IdentityError::Peer(_))),
        "the cabinet refuses a name the host would not serve"
    );

    // The role is inside the MAC: a viewer's ticket with `viewer` swapped for `owner` is a forgery,
    // so a page cannot promote itself by editing the ticket it carries.
    let viewer = key.issue("alice", "room-1", Role::Viewer, clock + 60).expect("a viewer ticket");
    let promoted = viewer.replacen("alice.viewer.", "alice.owner.", 1);
    assert!(matches!(key.verify(&promoted, "room-1", clock), Err(IdentityError::Forgery)), "the role is signed");
    let read = key.verify(&viewer, "room-1", clock).expect("the viewer ticket verifies");
    assert_eq!(read.role, Role::Viewer);
    let owner = key.issue("alice", "room-1", Role::Owner, clock + 60).expect("an owner ticket");
    assert_eq!(key.verify(&owner, "room-1", clock).expect("the owner ticket verifies").role, Role::Owner);
    assert!(matches!(key.verify("alice.editor.60.mac", "room-1", clock), Err(IdentityError::Forgery)), "a role with no MAC is nothing");
    assert!(matches!(key.verify("alice.editor.not-a-clock.mac", "room-1", clock), Err(IdentityError::Malformed(_))), "the clock is parsed");
    assert!(CabinetKey::from_file(std::path::Path::new("/nonexistent/photocraft-cabinet.key")).is_err(), "a missing key is an error");
}

/// The front door hands the relay the verified peer and nothing else; an unsigned or forged
/// target never reaches it.
#[test]
fn the_front_door_hands_the_relay_only_a_verified_peer() {
    let dir = scratch("front");
    let (certificate, private_key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&certificate, CERTIFICATE).expect("the certificate fixture");
    std::fs::write(&private_key, PRIVATE_KEY).expect("the key fixture");

    // The relay's stand-in: it records the head it was given, answers the upgrade and one line.
    let listener = TcpListener::bind("127.0.0.1:0").expect("the upstream listener");
    let upstream = listener.local_addr().expect("the upstream address");
    let (heads, heard) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else { return };
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).is_ok_and(|read| read == 1) {
            head.push(byte[0]);
        }
        let _ = heads.send(String::from_utf8_lossy(&head).into_owned());
        let _ = socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\nhello from the relay");
        let _ = socket.flush();
    });

    let key = CabinetKey::from_bytes([3; 32]);
    let mut front =
        TlsFront::bind(key.clone(), "room-1", upstream, &certificate, &private_key, "127.0.0.1:0").expect("the front door binds on the fixture pair");

    let target = key.target("alice", "room-1", Role::Owner, now(), 600).expect("alice is nameable");
    let reply = over_tls(front.addr(), &format!("GET {target} HTTP/1.1\r\nhost: localhost\r\nupgrade: websocket\r\n\r\n"));
    assert!(reply.starts_with("HTTP/1.1 101"), "a signed identity is served: {reply:?}");
    assert!(reply.ends_with("hello from the relay"), "the door is a pipe after the head");
    let head = heard.recv_timeout(Duration::from_secs(5)).expect("the relay heard the upgrade");
    assert!(head.starts_with("GET /session?peer=alice&ticket=alice.owner."), "the relay reads the verified identity: {head:?}");
    assert_eq!(
        head,
        format!("GET {target} HTTP/1.1\r\nhost: localhost\r\nupgrade: websocket\r\n\r\n"),
        "the verified head is passed on unchanged, so the role survives the hop"
    );

    for refused in ["/session?peer=mallory".to_owned(), key.target("alice", "room-1", Role::Owner, now() - 100_000, 10).expect("a stale target")] {
        let reply = over_tls(front.addr(), &format!("GET {refused} HTTP/1.1\r\nhost: localhost\r\n\r\n"));
        assert!(reply.starts_with("HTTP/1.1 403"), "an identity the cabinet did not sign is refused: {reply:?}");
        assert!(!reply.contains("hello from the relay"), "the refusal never reached the relay");
    }

    front.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A connection that trusts any certificate (the fixture is the pair, not a PKI) and reads the
/// server's response until it closes.
fn over_tls(addr: SocketAddr, request: &str) -> String {
    #[derive(Debug)]
    struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);
    impl ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("the provider speaks the default versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").expect("the fixture names localhost");
    let connection = rustls::ClientConnection::new(Arc::new(config), name).expect("a client connection");
    let socket = TcpStream::connect(addr).expect("the front door accepts");
    socket.set_read_timeout(Some(Duration::from_secs(10))).expect("the read timeout");
    let mut tls = rustls::StreamOwned::new(connection, socket);
    tls.write_all(request.as_bytes()).expect("the request is written");
    tls.flush().expect("the request is flushed");
    let mut reply = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(read) = tls.read(&mut buf) {
        if read == 0 {
            break;
        }
        reply.extend_from_slice(&buf[..read]);
    }
    String::from_utf8_lossy(&reply).into_owned()
}
