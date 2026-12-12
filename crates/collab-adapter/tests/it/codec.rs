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
    DocSession, DocumentCodec, Loopback, MockRelay, RefusalCode, RelayService, Role, Session, WireChanges, WireError, WireSession,
};

/// One encoded value: a document or a structural step.
#[derive(Clone)]
enum Slot {
    Doc(Box<Document>),
    Step(StructuralDelta),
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
        Ok(self.put(Slot::Step(delta.clone())))
    }

    fn decode_structure(&mut self, bytes: &[u8]) -> Result<StructuralDelta, String> {
        match self.get(bytes)? {
            Slot::Step(delta) => Ok(delta),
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
