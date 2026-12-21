//! The document-codec seam on the wire: a structural delta and a join from the relay's document
//! travel when the host supplies an encoder, and are refused when it does not.
//!
//! The encoding itself is the host's (`photocraft-format` in `photocraft-io`'s codec case). These
//! cases prove the envelope: both peers share a codec, a structural step survives a submit and a
//! delivery, a joining peer adopts the relay's document instead of replaying every operation, and
//! a wire built without a codec keeps the earlier refusal. The in-memory codec stores values by
//! index; it is a test double for the contract, not a wire format.

use std::sync::{Arc, Mutex};

use super::*;
use photocraft_collab_adapter::{
    BrowserEvent, BrowserSession, BrowserSocket, DocSession, DocumentCodec, Edit, Loopback, MockRelay, Refusal, RefusalCode, RelayService, Role, Session,
    WireChanges, WireError, WireSession,
};

/// One encoded value: a document or a structural step.
#[derive(Clone)]
enum Slot {
    Doc(Box<Document>),
    Step(Box<StructuralDelta>),
}

/// An in-memory codec shared by the two ends of a test wire.
#[derive(Clone, Default)]
struct MemoryCodec {
    slots: Arc<Mutex<Vec<Slot>>>,
}

impl MemoryCodec {
    fn new() -> MemoryCodec {
        MemoryCodec::default()
    }

    fn put(&self, slot: Slot) -> Vec<u8> {
        let mut slots = self.slots.lock().expect("the codec store is not poisoned");
        let id = slots.len() as u64;
        slots.push(slot);
        id.to_le_bytes().to_vec()
    }

    fn get(&self, bytes: &[u8]) -> Result<Slot, String> {
        let Ok(id) = <[u8; 8]>::try_from(bytes) else {
            return Err("the memory codec wants an eight-byte id".to_owned());
        };
        let id = u64::from_le_bytes(id) as usize;
        let slots = self.slots.lock().map_err(|_| "the codec store is poisoned".to_owned())?;
        slots.get(id).cloned().ok_or_else(|| format!("no value {id} in the codec store"))
    }
}

/// A codec whose document decode always fails: the image reached the joining peer broken.
struct BrokenDocumentCodec {
    inner: MemoryCodec,
}

impl DocumentCodec for BrokenDocumentCodec {
    fn encode_document(&mut self, doc: &Document) -> Result<Vec<u8>, String> {
        self.inner.encode_document(doc)
    }

    fn decode_document(&mut self, _bytes: &[u8]) -> Result<Document, String> {
        Err("the document image is corrupt".to_owned())
    }

    fn encode_structure(&mut self, delta: &StructuralDelta) -> Result<Vec<u8>, String> {
        self.inner.encode_structure(delta)
    }

    fn decode_structure(&mut self, bytes: &[u8]) -> Result<StructuralDelta, String> {
        self.inner.decode_structure(bytes)
    }
}

impl DocumentCodec for MemoryCodec {
    fn encode_document(&mut self, doc: &Document) -> Result<Vec<u8>, String> {
        Ok(self.put(Slot::Doc(Box::new(doc.clone()))))
    }

    fn decode_document(&mut self, bytes: &[u8]) -> Result<Document, String> {
        match self.get(bytes)? {
            Slot::Doc(doc) => Ok(*doc),
            Slot::Step(_) => Err("the id names a structural step, not a document".to_owned()),
        }
    }

    fn encode_structure(&mut self, delta: &StructuralDelta) -> Result<Vec<u8>, String> {
        Ok(self.put(Slot::Step(Box::new(delta.clone()))))
    }

    fn decode_structure(&mut self, bytes: &[u8]) -> Result<StructuralDelta, String> {
        match self.get(bytes)? {
            Slot::Step(delta) => Ok(*delta),
            Slot::Doc(_) => Err("the id names a document, not a structural step".to_owned()),
        }
    }
}

fn fresh_layer(doc: &Document) -> Layer {
    let mut issuer = LayerIdIssuer::for_replica(1);
    let mut layer = Layer::raster("Fresh", doc.pixel_format());
    layer.id = issuer.allocate().expect("the slice has room");
    layer
}

fn stroke(doc: &Document, layer: LayerId, x: i32, y: i32, rgba: [f32; 4]) -> ChangeSet {
    let mut after = doc.clone();
    paint(&mut after, layer, x, y, rgba);
    diff(doc, &after).expect("the dab reads")
}

/// A structural step survives the wire when a codec is installed, and still refuses without one.
#[test]
fn a_structural_step_round_trips_through_the_codec() {
    let doc = document();
    let mut after = doc.clone();
    after.insert_above(None, fresh_layer(&doc));
    let change = diff(&doc, &after).expect("the creation reads");

    let mut codec = MemoryCodec::new();
    let wire = WireChanges::from_change_set_with(&change, &mut codec).expect("the codec carries the step");
    assert_eq!(wire.structure.len(), 1, "one structural payload");
    assert!(wire.tiles.is_empty(), "a create carries its pixels in the layer, not a tile delta");

    let decoded = wire.into_change_set_with(&mut codec).expect("the codec rebuilds the step");
    assert_eq!(decoded.structure, change.structure);
    let mut replica = doc.clone();
    apply(&mut replica, &decoded).expect("the decoded step applies");
    assert!(diff(&replica, &after).expect("both documents read").is_empty());
}

/// A payload encoded with a codec is still refused by a wire that has none: half a change cannot
/// be applied silently.
#[test]
fn a_codec_payload_is_refused_without_the_codec() {
    let doc = document();
    let mut after = doc.clone();
    after.insert_above(None, fresh_layer(&doc));
    let change = diff(&doc, &after).expect("the creation reads");
    let wire = WireChanges::from_change_set_with(&change, &mut MemoryCodec::new()).expect("the codec carries the step");
    assert!(matches!(wire.into_change_set(), Err(WireError::Unsupported(_))));
}

/// Two peers create a layer through the real envelope and the relay service; the authoritative
/// document and both replicas converge on the same stack.
#[test]
fn two_peers_create_a_layer_through_the_wire() {
    let doc = document();
    let relay = MockRelay::new(doc.clone());
    let codec = MemoryCodec::new();
    let (client_a, server_a) = Loopback::pair();
    let (client_b, server_b) = Loopback::pair();
    let thread_a = RelayService::with_codec(relay.clone(), "alice", Box::new(codec.clone())).spawn(Box::new(server_a));
    let thread_b = RelayService::with_codec(relay.clone(), "bob", Box::new(codec.clone())).spawn(Box::new(server_b));

    let mut alice = DocSession::join_from(
        doc.clone(),
        "alice",
        Actor(1),
        Role::Owner,
        200,
        Box::new(WireSession::with_codec(Box::new(client_a), Box::new(codec.clone()))),
        0,
    )
    .expect("alice joins");
    let mut bob =
        DocSession::join_from(doc, "bob", Actor(2), Role::Editor, 200, Box::new(WireSession::with_codec(Box::new(client_b), Box::new(codec.clone()))), 0)
            .expect("bob joins");

    let id = alice.next_layer_id().expect("alice mints in her slice");
    let mut after = alice.doc.clone();
    let mut layer = Layer::raster("Fresh", alice.doc.pixel_format());
    layer.id = id;
    after.insert_above(None, layer);
    let changes = diff(&alice.doc, &after).expect("the creation reads");
    assert_eq!(changes.structure.len(), 1);
    alice.submit("layer.new", changes).expect("alice submits the create");
    assert_eq!(relay.head(), 1);

    bob.sync().expect("bob reads the create");
    assert!(diff(&alice.doc, &bob.doc).expect("the replicas read").is_empty());
    assert!(bob.doc.layer(id).is_some(), "the created layer reached bob");
    assert!(diff(&relay.document().expect("the relay holds a document"), &alice.doc).expect("the relay reads").is_empty());

    drop(alice);
    drop(bob);
    thread_a.join().expect("alice's service stops");
    thread_b.join().expect("bob's service stops");
}

/// A peer that joins after an operation receives the relay's document through the codec instead
/// of replaying the journal.
#[test]
fn a_peer_joins_from_the_relay_document() {
    let doc = document();
    let relay = MockRelay::new(doc.clone());
    let codec = MemoryCodec::new();
    let (client_a, server_a) = Loopback::pair();
    let thread_a = RelayService::with_codec(relay.clone(), "alice", Box::new(codec.clone())).spawn(Box::new(server_a));
    let mut alice = DocSession::join_from(
        doc.clone(),
        "alice",
        Actor(1),
        Role::Owner,
        200,
        Box::new(WireSession::with_codec(Box::new(client_a), Box::new(codec.clone()))),
        0,
    )
    .expect("alice joins");
    let layer = alice.doc.layers[0].id;
    alice.submit("paint.stroke", stroke(&alice.doc, layer, 10, 10, [1.0, 0.0, 0.0, 1.0])).expect("alice paints");
    assert_eq!(relay.head(), 1);
    assert_eq!(relay.journal_len(), 1);

    // A new peer joins without a version: the relay answers with its document at head 1.
    let (client_c, server_c) = Loopback::pair();
    let thread_c = RelayService::with_codec(relay.clone(), "cara", Box::new(codec.clone())).spawn(Box::new(server_c));
    let cara = DocSession::attach("cara", Actor(3), Role::Viewer, 50, Box::new(WireSession::with_codec(Box::new(client_c), Box::new(codec))))
        .expect("cara joins from the document");
    assert_eq!(cara.version(), 1);
    assert_eq!(cara.doc.layers[0].id, layer);
    assert!(diff(&cara.doc, &relay.document().expect("the relay holds a document")).expect("both documents read").is_empty());

    drop(alice);
    thread_a.join().expect("alice's service stops");
    drop(cara);
    thread_c.join().expect("cara's service stops");
}

/// Without a codec the join from the document keeps the earlier boundary and does not burn a
/// replica number for a peer that could not receive the answer.
#[test]
fn a_join_from_the_document_is_refused_without_a_codec() {
    let relay = MockRelay::new(document());
    let (client, server) = Loopback::pair();
    let thread = RelayService::new(relay, "alice").spawn(Box::new(server));
    let mut session = WireSession::new(Box::new(client));
    let refusal = session.join(Role::Owner, None).expect_err("the wire has no codec");
    assert_eq!(refusal.code, RefusalCode::Unsupported);
    drop(session);
    thread.join().expect("the service stops");
}

/// A browser peer joined with (or without) the codec, and the relay service answering its frames.
fn browser_peer(relay: &MockRelay, name: &str, role: Role, codec: Option<MemoryCodec>) -> (BrowserSession, RelayService) {
    let mut socket = BrowserSocket::new();
    socket.on_open();
    let starting = relay.document().expect("the relay holds a document");
    let joined = BrowserSession::join_from(starting, name, Actor(1), role, 200, socket, 0).expect("the join frame queues");
    match codec {
        Some(codec) => {
            let session = joined.with_codec(Box::new(codec.clone()));
            (session, RelayService::with_codec(relay.clone(), name, Box::new(codec)))
        }
        None => (joined, RelayService::new(relay.clone(), name)),
    }
}

/// Move the frames the browser would hand to its socket into the relay and back.
fn pump(session: &mut BrowserSession, service: &mut RelayService) -> Result<Vec<BrowserEvent>, Refusal> {
    let mut events = Vec::new();
    loop {
        let mut moved = false;
        while let Some(frame) = session.poll_outgoing() {
            moved = true;
            match service.answer(&frame) {
                Some(answer) => session.on_message(&answer),
                None => session.on_close(),
            }
        }
        match session.step() {
            Ok(Some(event)) => {
                events.push(event);
                continue;
            }
            Ok(None) if !moved && session.pending_outgoing() == 0 => return Ok(events),
            Ok(None) => {}
            Err(refusal) => return Err(refusal),
        }
    }
}

/// The owner's replica writes the document it joined from through the host codec: the commit is
/// one pass, it does not move the version, and it never asks the caller to reopen the file.
#[test]
fn an_owner_commit_encodes_the_join_document_with_the_codec() {
    let doc = document();
    let relay = MockRelay::new(doc.clone());
    let mut codec = MemoryCodec::new();
    let (mut alice, mut service) = browser_peer(&relay, "alice", Role::Owner, Some(codec.clone()));
    pump(&mut alice, &mut service).expect("the frame loop answers");

    let commit = alice.commit().expect("the owner commits the replica's document");
    assert_eq!(commit.version, 0, "a commit is not an operation");
    assert!(!commit.bytes.is_empty());
    let decoded = codec.decode_document(&commit.bytes).expect("the bytes are the codec's document");
    assert!(diff(&decoded, &relay.document().expect("the relay holds a document")).expect("both documents read").is_empty());
    assert!(!alice.needs_reload(), "a commit never makes the page reopen its file");
    assert!(alice.is_idle(), "the commit sends no request");
}

/// A structural delivery is decoded with the browser session's codec. Without it the frame loop
/// refused every created layer or text edit at the delivery, so a browser replica could keep tile
/// deltas but never a text layer — the bug the browser acceptance found.
#[test]
fn a_browser_replica_decodes_a_structural_delivery_with_its_codec() {
    let doc = document();
    let relay = MockRelay::new(doc.clone());
    let codec = MemoryCodec::new();
    let (mut alice, mut service_a) = browser_peer(&relay, "alice", Role::Owner, Some(codec.clone()));
    pump(&mut alice, &mut service_a).expect("alice joins");
    let (mut bob, mut service_b) = browser_peer(&relay, "bob", Role::Editor, Some(codec));
    pump(&mut bob, &mut service_b).expect("bob joins");

    let mut after = alice.doc.clone();
    let mut issuer = LayerIdIssuer::for_replica(1);
    let mut fresh = Layer::raster("Fresh", doc.pixel_format());
    fresh.id = issuer.allocate().expect("the slice has room");
    after.insert_above(None, fresh);
    let change = diff(&alice.doc, &after).expect("the create reads");
    assert_eq!(change.structure.len(), 1, "a create is structural");
    alice.submit("layer.new", change).expect("alice's create queues");
    pump(&mut alice, &mut service_a).expect("alice's create lands");

    bob.sync().expect("bob asks for the tail");
    let events = pump(&mut bob, &mut service_b).expect("bob decodes the structural delivery with his codec");
    assert!(events.iter().any(|event| matches!(event, BrowserEvent::Synced { .. })));
    assert!(diff(&bob.doc, &relay.document().expect("the relay holds a document")).expect("both documents read").is_empty(), "bob applied the created layer");
}

/// Without a codec the commit is refused with `Unsupported`; the replica stays joined and the
/// file stays open (the join boundary's `needs_reload` is not set).
#[test]
fn a_commit_without_a_codec_is_unsupported_and_keeps_the_file_open() {
    let relay = MockRelay::new(document());
    let (mut alice, mut service) = browser_peer(&relay, "alice", Role::Owner, None);
    pump(&mut alice, &mut service).expect("the frame loop answers");

    let refusal = alice.commit().expect_err("there is no encoder");
    assert_eq!(refusal.code, RefusalCode::Unsupported);
    assert!(!alice.needs_reload());
    assert!(alice.is_idle());
}

/// Only the owner commits: an editor's replica has the same document but not the act.
#[test]
fn an_editor_cannot_commit_the_document() {
    let relay = MockRelay::new(document());
    let codec = MemoryCodec::new();
    let (mut bob, mut service) = browser_peer(&relay, "bob", Role::Editor, Some(codec));
    pump(&mut bob, &mut service).expect("the frame loop answers");

    let refusal = bob.commit().expect_err("editors do not commit");
    assert_eq!(refusal.code, RefusalCode::NotOwner);
    assert!(!bob.needs_reload());
}

/// The owner asks the relay to commit its authoritative document: the frame loop sends the
/// request, the answer is a receipt, and a replica that missed the editor's stroke still commits
/// the server's pixels.
#[test]
fn the_owner_commits_the_relays_document_over_the_wire() {
    struct Seen(Arc<Mutex<Option<(u64, Document)>>>);

    impl photocraft_collab_adapter::CommitSink for Seen {
        fn commit(&mut self, doc: &Document, version: u64) -> Result<photocraft_collab_adapter::CommitReceipt, String> {
            *self.0.lock().map_err(|_| "the test sink was poisoned".to_owned())? = Some((version, doc.clone()));
            Ok(photocraft_collab_adapter::CommitReceipt { version, bytes: 9 })
        }
    }

    let seen = Arc::new(Mutex::new(None));
    let relay = MockRelay::with_commit(document(), Box::new(Seen(Arc::clone(&seen))));
    let (mut alice, mut service) = browser_peer(&relay, "alice", Role::Owner, None);
    pump(&mut alice, &mut service).expect("the frame loop answers");

    // An editor paints while alice is idle; the relay has it, alice's replica has not synced.
    let mut bob = relay.connect("bob");
    bob.join(Role::Editor, Some(0)).expect("bob joins");
    let mut after = relay.document().expect("the relay holds a document");
    let layer = after.layers[0].id;
    paint(&mut after, layer, 100, 100, [0.0, 1.0, 0.0, 1.0]);
    bob.submit(Edit::new("paint.stroke", diff(&relay.document().expect("the relay holds a document"), &after).expect("the stroke reads")), 0)
        .expect("bob paints");
    assert_eq!(alice.version(), 0, "alice's replica is behind");

    alice.request_commit().expect("the owner asks the relay");
    let events = pump(&mut alice, &mut service).expect("the commit answer");
    let receipt = events.iter().find_map(|event| match event {
        BrowserEvent::Committed { version, bytes } => Some((*version, *bytes)),
        _ => None,
    });
    assert_eq!(receipt, Some((1, 9)), "the wire carries the relay's receipt, not a document");
    let (version, committed) = seen.lock().expect("the sink").clone().expect("the sink ran");
    assert_eq!(version, 1);
    assert!(diff(&committed, &after).expect("both documents read").is_empty(), "the relay committed its own document");
    assert_eq!(relay.head(), 1, "a commit is not an operation");
    assert!(alice.is_idle());
}

/// A relay with no commit sink refuses the request; the replica stays joined and its local codec
/// remains the fallback the browser lane uses.
#[test]
fn the_server_commit_is_refused_without_a_sink() {
    let relay = MockRelay::new(document());
    let (mut alice, mut service) = browser_peer(&relay, "alice", Role::Owner, None);
    pump(&mut alice, &mut service).expect("the frame loop answers");
    alice.request_commit().expect("the request leaves the frame loop");
    let refusal = pump(&mut alice, &mut service).expect_err("the relay has no sink");
    assert_eq!(refusal.code, RefusalCode::Unsupported);
    assert!(!alice.needs_reload(), "a refused server commit keeps the file open");
    assert!(alice.is_idle());
}

/// The wire JSON carries a structural step in `WireChanges::structure` and the codec rebuilds it
/// to the same delta; the decoded change applies to a replica and reproduces the author's stack.
#[test]
fn wire_changes_carry_a_structural_step_through_json() {
    let doc = document();
    let mut after = doc.clone();
    after.insert_above(None, fresh_layer(&doc));
    let change = diff(&doc, &after).expect("the creation reads");
    let mut codec = MemoryCodec::new();
    let wire = WireChanges::from_change_set_with(&change, &mut codec).expect("the codec carries the step");
    let bytes = photocraft_collab_adapter::wire::encode(&wire).expect("the envelope carries the structure field");
    let decoded: WireChanges = photocraft_collab_adapter::wire::decode(&bytes).expect("the envelope decodes");
    assert_eq!(decoded.structure.len(), 1, "the structural payload is on the wire");
    let rebuilt = decoded.into_change_set_with(&mut codec).expect("the codec rebuilds the step");
    assert_eq!(rebuilt.structure, change.structure);
    let mut replica = doc;
    apply(&mut replica, &rebuilt).expect("the decoded step applies");
    assert!(diff(&replica, &after).expect("both documents read").is_empty());
}

/// A join image the codec refuses is never adopted: the wire returns `Unsupported` and the
/// replica has not changed.
#[test]
fn a_broken_document_image_is_refused_at_the_join() {
    let relay = MockRelay::new(document());
    let codec = MemoryCodec::new();
    let (client, server) = Loopback::pair();
    let thread = RelayService::with_codec(relay, "alice", Box::new(codec.clone())).spawn(Box::new(server));
    let mut session = WireSession::with_codec(Box::new(client), Box::new(BrokenDocumentCodec { inner: codec }));
    let refusal = session.join(Role::Owner, None).expect_err("a broken image is refused");
    assert_eq!(refusal.code, RefusalCode::Unsupported);
    assert!(refusal.detail.contains("corrupt"), "the codec's reason reaches the refusal: {}", refusal.detail);
    drop(session);
    thread.join().expect("the service stops");
}

/// A browser replica behind the compaction point retries the join without `since` and adopts the
/// relay's document through its codec, keeping the document and the version it names.
#[test]
fn a_browser_replica_rejoins_a_compacted_room_without_since() {
    let starting = document();
    let relay = MockRelay::new(starting.clone());
    let codec = MemoryCodec::new();
    let (mut alice, mut service_a) = browser_peer(&relay, "alice", Role::Owner, Some(codec.clone()));
    pump(&mut alice, &mut service_a).expect("alice joins");
    let (mut bob, mut service_b) = browser_peer(&relay, "bob", Role::Editor, Some(codec.clone()));
    pump(&mut bob, &mut service_b).expect("bob joins");
    let layer = starting.layers[0].id;

    let mut after = alice.doc.clone();
    paint(&mut after, layer, 10, 10, [1.0, 0.0, 0.0, 1.0]);
    alice.submit("paint.stroke", diff(&alice.doc, &after).expect("the stroke reads")).expect("alice's stroke queues");
    pump(&mut alice, &mut service_a).expect("alice's stroke lands");
    assert_eq!(relay.head(), 1);
    relay.compact(1);

    // Bob is at version 0, behind the compaction point: an incremental join cannot be served, so
    // the session joins again without `since` and adopts the document at version 1.
    drop(service_b);
    let mut socket = BrowserSocket::new();
    socket.on_open();
    bob.reopen(socket).expect("the rejoin queues");
    let mut service_b = RelayService::with_codec(relay.clone(), "bob", Box::new(codec));
    let events = pump(&mut bob, &mut service_b).expect("the rejoin adopts the document");
    assert!(events.iter().any(|event| matches!(event, BrowserEvent::Joined { version: 1, .. })));
    assert_eq!(bob.version(), 1);
    assert!(diff(&bob.doc, &relay.document().expect("the relay holds a document")).expect("both read").is_empty());
    assert_eq!(bob.doc.layer(layer).and_then(|layer| layer.surface()).map(|surface| surface.rgba(10, 10)), Some([1.0, 0.0, 0.0, 1.0]));
    drop(alice);
    drop(bob);
}

/// A broken join image is refused by the browser frame loop and the replica says it needs a
/// reload instead of keeping half a document.
#[test]
fn a_browser_replica_marks_a_broken_join_document_for_reload() {
    let starting = document();
    let relay = MockRelay::new(starting.clone());
    let layer = starting.layers[0].id;
    let mut alice = relay.connect("alice");
    alice.join(Role::Owner, Some(0)).expect("alice joins");
    let mut after = starting.clone();
    paint(&mut after, layer, 10, 10, [1.0, 0.0, 0.0, 1.0]);
    alice.submit(Edit::new("paint.stroke", diff(&starting, &after).expect("the stroke reads")), 0).expect("alice paints");
    relay.compact(1);

    let codec = MemoryCodec::new();
    let mut socket = BrowserSocket::new();
    socket.on_open();
    let mut session = BrowserSession::join_from(starting.clone(), "bob", Actor(2), Role::Viewer, 200, socket, 0)
        .expect("the join queues")
        .with_codec(Box::new(BrokenDocumentCodec { inner: codec.clone() }));
    let mut service = RelayService::with_codec(relay.clone(), "bob", Box::new(codec));
    let refusal = pump(&mut session, &mut service).expect_err("the broken image is refused");
    assert_eq!(refusal.code, RefusalCode::Unsupported);
    assert!(session.needs_reload(), "the app reopens the file instead of keeping a partial state");
    drop(alice);
}
