//! The listener as a deployment reaches it: a real TCP socket, the cabinet's ticket, the probes
//! and the caps.
//!
//! The convergence case is the adapter's `host.rs` one moved behind this door, so the pixels, the
//! correlation ids and the per-user undo are the ones the relay already proves. The rest are the
//! door's own promises: no ticket, no upgrade; `/healthz` and `/metrics` without one; and a room
//! that is full says so before it reads the head.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use photocraft_collab_adapter::{Actor, DocSession, Edit, Intent, MockRelay, RefusalCode, Role, Session, TcpWebSocket, Wire, WireSession, diff};
use photocraft_collab_server::{Config, Limits, Server, unix_now};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer, LayerId};
use photocraft_geom::{Rect, Size};
use photocraft_io::collab_cabinet::CabinetKey;
use photocraft_io::collab_codec::FormatCodec;

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const ROOM: &str = "room-7";
const TTL: u64 = 60;

fn key() -> CabinetKey {
    CabinetKey::from_bytes([7u8; 32])
}

fn base() -> Document {
    let mut doc = Document::new("server", Size::new(600, 600), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
    doc.layers.push(Layer::raster("Other", doc.pixel_format()));
    doc
}

fn paint(doc: &mut Document, layer: LayerId, x: i32, y: i32, rgba: [f32; 4]) {
    let l = doc.layer_mut(layer).expect("a layer");
    let surface = l.surface_mut().expect("a raster surface");
    let px = photocraft_raster::from_rgba(&surface.format(), rgba);
    surface.fill_rect(Rect::from_xywh(x, y, 8, 8), &px);
}

fn stroke(doc: &Document, layer: LayerId, x: i32, y: i32, rgba: [f32; 4]) -> photocraft_collab_adapter::ChangeSet {
    let mut after = doc.clone();
    paint(&mut after, layer, x, y, rgba);
    diff(doc, &after).expect("the dab reads")
}

fn same(a: &Document, b: &Document) -> bool {
    diff(a, b).expect("the documents are readable").is_empty()
}

fn pixel(doc: &Document, layer: LayerId, x: i32, y: i32) -> [u8; 4] {
    let surface = doc.layer(layer).and_then(|l| l.surface()).expect("a raster surface");
    surface.rgba(x, y).map(|channel| (channel * 255.0).round() as u8)
}

fn host(relay: &MockRelay, limits: Limits) -> Server {
    Server::bind(relay.clone(), key(), Config { room: ROOM.to_owned(), limits }, "127.0.0.1:0").expect("a loopback listener")
}

/// An authenticated client: the cabinet issues the ticket, the door verifies it, the relay joins.
fn dial(server: &Server, peer: &str, starting: &Document, actor: Actor, role: Role) -> DocSession {
    let url = server.url(peer, role, unix_now(), TTL).expect("the cabinet issues a ticket");
    let socket = TcpWebSocket::connect(&url).expect("the door upgrades a signed connection");
    DocSession::join_from(starting.clone(), peer, actor, role, 200, Box::new(WireSession::new(Box::new(socket))), 0).expect("the join answers")
}

fn upgrade_request(target: &str) -> String {
    format!(
        "GET {target} HTTP/1.1\r\nHost: relay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

/// One plain HTTP exchange; the listener closes after answering, so the read ends on EOF.
fn http(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("the listener accepts");
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("a timeout");
    stream.write_all(request.as_bytes()).expect("the request leaves");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

/// Wait for a counter to move without racing the connection thread that moves it.
fn wait_for(what: &str, mut read: impl FnMut() -> u64, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if read() >= expected {
            return;
        }
        assert!(Instant::now() <= deadline, "the listener never reached {expected} {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The ticket decides the role, and a viewer's every write channel is refused on the relay's own
/// authority: the join's claim is ignored, the tile delta, the undo and the commit never reach the
/// document, and nothing is sequenced.
#[test]
fn the_ticket_decides_the_role_and_a_viewer_cannot_write() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());
    let starting = relay.document().expect("the relay holds a document");
    let layer = starting.layers[0].id;

    // The cabinet signs a viewer; the page asks to join as the owner.
    let url = server.url("mallory", Role::Viewer, unix_now(), TTL).expect("the cabinet signs a viewer");
    let socket = TcpWebSocket::connect(&url).expect("the door upgrades a signed connection");
    let mut wire = WireSession::new(Box::new(socket));
    let join = wire.join(Role::Owner, Some(0)).expect("the relay answers the join");
    assert_eq!(join.role, Role::Viewer, "the answer is the ticket's role, not the join's claim");
    assert_eq!(relay.roles().get("mallory"), Some(&Role::Viewer), "the room holds the granted role");

    // The tile delta channel.
    let stroke_edit = Edit { label: "paint.stroke".to_owned(), intent: Intent::Edit, changes: stroke(&starting, layer, 10, 10, RED) };
    assert_eq!(wire.submit(stroke_edit, 0).expect_err("a viewer's stroke").code, RefusalCode::ReadOnly);
    // The undo channel is a submission too, and is refused the same way.
    let undo = Edit { label: "paint.undo".to_owned(), intent: Intent::Undo, changes: stroke(&starting, layer, 10, 10, RED) };
    assert_eq!(wire.submit(undo, 0).expect_err("a viewer's undo").code, RefusalCode::ReadOnly);
    // The commit channel belongs to the owner.
    assert_eq!(wire.commit().expect_err("a viewer's commit").code, RefusalCode::NotOwner);
    assert_eq!(relay.head(), 0, "nothing a viewer sent was sequenced");
    assert!(same(&relay.document().expect("the document"), &starting), "the document is untouched");

    // The same ticket read as a viewer is a viewer even when the client asks for more: the role is
    // signed, so a page cannot promote itself by editing the URL or the join.
    assert_eq!(wire.peers().iter().find(|peer| peer.id == "mallory").map(|peer| peer.role), Some(Role::Viewer));
}

/// An editor's ticket writes and cannot commit: the commit is the owner's act, and the relay says
/// so before the sink runs.
#[test]
fn an_editor_ticket_writes_and_does_not_commit() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());
    let starting = relay.document().expect("the relay holds a document");
    let layer = starting.layers[0].id;

    let url = server.url("alice", Role::Editor, unix_now(), TTL).expect("the cabinet signs an editor");
    let socket = TcpWebSocket::connect(&url).expect("the door upgrades a signed connection");
    let mut wire = WireSession::new(Box::new(socket));
    let join = wire.join(Role::Editor, Some(0)).expect("the relay answers the join");
    assert_eq!(join.role, Role::Editor, "the replica is told the role the relay holds");

    let edit = Edit { label: "paint.stroke".to_owned(), intent: Intent::Edit, changes: stroke(&starting, layer, 10, 10, RED) };
    wire.submit(edit, 0).expect("an editor writes");
    assert_eq!(relay.head(), 1, "the editor's stroke was sequenced");
    assert_eq!(wire.commit().expect_err("an editor cannot commit").code, RefusalCode::NotOwner);
}

/// Two authenticated clients meet in one room through the door: a stroke travels, a second stroke
/// in the same tile merges, and the relay's document is the one both replicas converge on.
#[test]
fn two_clients_converge_through_the_ticket_door() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());
    let starting = relay.document().expect("the relay holds a document");

    let mut alice = dial(&server, "alice", &starting, Actor(1), Role::Owner);
    let mut bob = dial(&server, "bob", &starting, Actor(2), Role::Editor);
    let layer = alice.doc.layers[0].id;

    alice.submit("paint.stroke", stroke(&alice.doc, layer, 10, 10, RED)).expect("alice paints");
    assert_eq!(relay.head(), 1, "one stroke is one version");
    bob.sync().expect("bob reads the tail over his own socket");
    assert!(same(&alice.doc, &bob.doc));
    assert_eq!(pixel(&bob.doc, layer, 10, 10), [255, 0, 0, 255]);

    bob.submit("paint.stroke", stroke(&bob.doc, layer, 20, 20, GREEN)).expect("bob paints");
    alice.sync().expect("alice reads bob's stroke");
    assert!(same(&alice.doc, &bob.doc));
    assert_eq!(pixel(&alice.doc, layer, 10, 10), [255, 0, 0, 255], "bob's stroke did not erase alice's");

    wait_for("upgraded connections", || server.metrics().accepted, 2);
    wait_for("frames", || server.metrics().frames_in, 2);
}

/// The probes answer without a ticket: a load balancer checks the room without a secret, and the
/// scrape names counters, not peers.
#[test]
fn health_and_metrics_answer_without_a_ticket() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());

    let health = http(server.addr(), "GET /healthz HTTP/1.1\r\nHost: relay\r\n\r\n");
    assert!(health.starts_with("HTTP/1.1 200"), "health answered {health:?}");
    assert!(health.contains("\"status\":\"ok\""), "health names its state: {health:?}");

    let metrics = http(server.addr(), "GET /metrics HTTP/1.1\r\nHost: relay\r\n\r\n");
    assert!(metrics.starts_with("HTTP/1.1 200"), "metrics answered {metrics:?}");
    assert!(metrics.contains("photocraft_collab_connections_live"), "the live gauge is scraped: {metrics:?}");
    assert!(metrics.contains("photocraft_collab_refused_total{reason=\"ticket\"}"), "the ticket refusals are scraped: {metrics:?}");
    assert!(!metrics.contains("alice"), "a scrape carries no peer name: {metrics:?}");
}

/// A connection the cabinet did not sign never reaches the relay: bare, expired and another
/// room's ticket are all answered before the upgrade, and the target is not echoed.
#[test]
fn an_unsigned_expired_or_forged_ticket_is_refused_before_the_upgrade() {
    let now = unix_now();
    let key = key();
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());
    let expired = key.issue("alice", ROOM, Role::Editor, now.saturating_sub(1)).expect("an expired ticket");
    let forged = key.issue("alice", "another-room", Role::Editor, now.saturating_add(TTL)).expect("a ticket for another room");

    for target in ["/session?peer=alice".to_owned(), format!("/session?peer=alice&ticket={expired}"), format!("/session?peer=alice&ticket={forged}")] {
        let response = http(server.addr(), &upgrade_request(&target));
        assert!(response.starts_with("HTTP/1.1 403"), "the door refused {target:?} with {response:?}");
        assert!(!response.contains("101"), "the refused connection never upgraded: {response:?}");
        assert!(!response.contains(&expired) && !response.contains(&forged), "a refusal does not echo the ticket: {response:?}");
    }
    assert_eq!(server.metrics().refused_ticket, 3, "every refusal is counted");
    assert_eq!(server.metrics().accepted, 0, "no refused connection became a peer");
    assert_eq!(relay.head(), 0, "the room never saw a frame");
}

/// A full room says so before it reads the head, and the peer that holds the slot keeps working.
#[test]
fn the_connection_limit_turns_the_next_dial_away() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits { max_connections: 1, ..Limits::default() });
    let starting = relay.document().expect("the relay holds a document");
    let mut alice = dial(&server, "alice", &starting, Actor(1), Role::Owner);
    wait_for("live connections", || server.live_connections() as u64, 1);

    let health = http(server.addr(), "GET /healthz HTTP/1.1\r\nHost: relay\r\n\r\n");
    assert!(health.contains("\"connections\":1"), "health names the slot the peer holds: {health:?}");

    let bob = server.url("bob", Role::Editor, unix_now(), TTL).expect("a valid ticket");
    let target = bob.strip_prefix(&format!("ws://{}", server.addr())).expect("the target the url carries");
    let response = http(server.addr(), &upgrade_request(target));
    assert!(response.starts_with("HTTP/1.1 503"), "a full room answers 503, got {response:?}");
    wait_for("limit refusals", || server.metrics().refused_limit, 1);

    let layer = alice.doc.layers[0].id;
    alice.submit("paint.stroke", stroke(&alice.doc, layer, 10, 10, RED)).expect("the peer in the room still writes");
    assert_eq!(relay.head(), 1);
}

/// A frame over the listener's cap closes that connection and is counted, before allocation.
#[test]
fn a_frame_over_the_cap_closes_the_connection() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits { max_connections: 4, max_frame_bytes: 4096, ..Limits::default() });
    let url = server.url("mallory", Role::Editor, unix_now(), TTL).expect("a valid ticket");
    let mut socket = TcpWebSocket::connect(&url).expect("the door upgrades a signed connection");

    socket.send(&vec![0x20u8; 8192]).expect("the oversized frame leaves the client");
    assert!(socket.recv().is_err(), "the listener closes a connection that overran its cap");
    wait_for("frame refusals", || server.metrics().refused_frame, 1);
}

/// The head timeout guards the dial, not the session: a silent peer past it still writes.
#[test]
fn an_idle_peer_outlives_the_head_timeout() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits { head_timeout: Duration::from_millis(300), ..Limits::default() });
    let starting = relay.document().expect("the relay holds a document");
    let mut alice = dial(&server, "alice", &starting, Actor(1), Role::Owner);
    let layer = alice.doc.layers[0].id;

    std::thread::sleep(Duration::from_millis(800));
    alice.submit("paint.stroke", stroke(&alice.doc, layer, 10, 10, RED)).expect("an idle peer still writes");
    assert_eq!(relay.head(), 1, "the listener did not cut the session at the head timeout");
}

/// The cabinet listener installs the production document codec by default: a structural step
/// travels over the real socket, and a peer joining without a version receives the relay's
/// document with the layer in it.
#[test]
fn the_listener_carries_structure_and_a_join_from_the_document() {
    let relay = MockRelay::new(base());
    let server = host(&relay, Limits::default());
    let starting = relay.document().expect("the relay holds a document");

    let alice_url = server.url("alice", Role::Owner, unix_now(), TTL).expect("the cabinet signs an owner");
    let alice_socket = TcpWebSocket::connect(&alice_url).expect("the door upgrades a signed connection");
    let mut alice = DocSession::join_from(
        starting,
        "alice",
        Actor(1),
        Role::Owner,
        200,
        Box::new(WireSession::with_codec(Box::new(alice_socket), Box::new(FormatCodec))),
        0,
    )
    .expect("alice joins over the wire");

    let id = alice.next_layer_id().expect("alice mints in her slice");
    let mut fresh = Layer::raster("Fresh", alice.doc.pixel_format());
    fresh.id = id;
    let mut after = alice.doc.clone();
    after.insert_above(None, fresh);
    let change = diff(&alice.doc, &after).expect("the creation reads");
    assert_eq!(change.structure.len(), 1);
    alice.submit("layer.new", change).expect("the listener carries the structural step");
    assert_eq!(relay.head(), 1);

    let cara_url = server.url("cara", Role::Viewer, unix_now(), TTL).expect("the cabinet signs a viewer");
    let cara_socket = TcpWebSocket::connect(&cara_url).expect("the door upgrades a signed connection");
    let cara = DocSession::attach("cara", Actor(3), Role::Viewer, 50, Box::new(WireSession::with_codec(Box::new(cara_socket), Box::new(FormatCodec))))
        .expect("cara joins from the relay's document");
    assert_eq!(cara.version(), 1);
    assert!(cara.doc.layer(id).is_some(), "the created layer survives the document image");
    assert!(same(&cara.doc, &relay.document().expect("the relay holds a document")));

    drop(alice);
    drop(cara);
}
