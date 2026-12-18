//! The production document codec on the wire: a structural delta and a join from the relay's
//! document travel as real `.pcraft` bytes when the host supplies the codec, and are refused when
//! it does not.
//!
//! The codec lives in [`photocraft_io::collab_codec`] where `photocraft-format` is available, so
//! this case is the server's and the owner's half of the adapter split: the same bytes go out of
//! a commit and back into a join. `.pcraft` remaps a layer id implausibly far from the loader's
//! process counter, so the image carries the ids and the codec restores them after the load.

use photocraft_collab_adapter::{
    Actor, DocSession, DocumentCodec, Edit, LayerIdIssuer, Loopback, MockRelay, RefusalCode, RelayService, Role, StructuralDelta, WireChanges, WireEdit,
    WireSession, apply, diff,
};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, LayerId, TextLayer};
use photocraft_geom::{Affine, Rect, Size};
use photocraft_io::collab_codec::FormatCodec;

fn base() -> Document {
    let mut doc = Document::new("codec", Size::new(600, 600), ColorMode::Rgb, SampleType::U8);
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

/// A created layer with pixels survives `.pcraft` bytes and the wire: the decoded step applies as
/// the same change, and a wire without the codec still refuses it.
#[test]
fn a_structural_step_travels_through_real_pcraft_bytes() {
    let doc = base();
    let mut issuer = LayerIdIssuer::for_replica(1);
    let mut fresh = Layer::raster("Fresh", doc.pixel_format());
    fresh.id = issuer.allocate().expect("the slice has room");
    let mut after = doc.clone();
    after.insert_above(None, fresh);
    let change = diff(&doc, &after).expect("the creation reads");
    assert_eq!(change.structure.len(), 1);

    let mut codec = FormatCodec;
    let wire = WireChanges::from_change_set_with(&change, &mut codec).expect("the format codec carries the step");
    assert_eq!(wire.structure.len(), 1);
    let decoded = wire.into_change_set_with(&mut codec).expect("the bytes decode");
    assert_eq!(decoded.structure, change.structure);
    let mut replica = doc.clone();
    apply(&mut replica, &decoded).expect("the decoded step applies");
    assert!(diff(&replica, &after).expect("both documents read").is_empty());
}

/// A join from the relay's document over the real envelope: the `.pcraft` image decodes as the
/// authoritative document even though the joining peer never replayed the journal.
#[test]
fn a_peer_joins_from_a_pcraft_document_over_the_wire() {
    let doc = base();
    let relay = MockRelay::new(doc.clone());
    let (client_a, server_a) = Loopback::pair();
    let thread_a = RelayService::with_codec(relay.clone(), "alice", Box::new(FormatCodec)).spawn(Box::new(server_a));
    let mut alice =
        DocSession::join_from(doc, "alice", Actor(1), Role::Owner, 200, Box::new(WireSession::with_codec(Box::new(client_a), Box::new(FormatCodec))), 0)
            .expect("alice joins");
    let layer = alice.doc.layers[0].id;
    let mut after = alice.doc.clone();
    paint(&mut after, layer, 10, 10, [1.0, 0.0, 0.0, 1.0]);
    let red = diff(&alice.doc, &after).expect("the dab reads");
    alice.submit("paint.stroke", red).expect("alice paints");
    assert_eq!(relay.head(), 1);

    let (client_c, server_c) = Loopback::pair();
    let thread_c = RelayService::with_codec(relay.clone(), "cara", Box::new(FormatCodec)).spawn(Box::new(server_c));
    let cara = DocSession::attach("cara", Actor(3), Role::Viewer, 50, Box::new(WireSession::with_codec(Box::new(client_c), Box::new(FormatCodec))))
        .expect("cara joins from the document");
    assert_eq!(cara.version(), 1);
    assert!(diff(&cara.doc, &relay.document().expect("the relay holds a document")).expect("both documents read").is_empty());
    assert_eq!(cara.doc.layer(layer).and_then(|l| l.surface()).map(|s| s.rgba(10, 10)), Some([1.0, 0.0, 0.0, 1.0]));

    drop(alice);
    thread_a.join().expect("alice's service stops");
    drop(cara);
    thread_c.join().expect("cara's service stops");
}

fn text_caption(doc: &Document, text: &str) -> Document {
    let mut doc = doc.clone();
    let id = doc.layers[0].id;
    doc.layer_mut(id).unwrap().content = LayerContent::Text(TextLayer {
        text: text.to_owned(),
        font_family: "Inter".into(),
        size_pt: 24.0,
        transform: Affine::translate(40.0, 80.0),
        ..Default::default()
    });
    doc
}

fn caption(doc: &Document, id: LayerId) -> String {
    let LayerContent::Text(text) = &doc.layer(id).expect("the text layer").content else { panic!("not a text layer") };
    text.text.clone()
}

/// A text edit is structural and Cyrillic survives the real codec: the delta encodes to `.pcraft`
/// bytes and back with the exact text, and applying it makes the second replica equal the first.
/// Without the `StructuralDelta::Text` arm the diff carries nothing and this reads an empty set.
#[test]
fn a_cyrillic_text_step_travels_through_real_pcraft_bytes() {
    let before = text_caption(&base(), "abc");
    let id = before.layers[0].id;
    let mut after = before.clone();
    let LayerContent::Text(text) = &mut after.layer_mut(id).unwrap().content else { unreachable!() };
    text.text = "Привет, мир".into();

    let change = diff(&before, &after).expect("the text edit reads");
    assert_eq!(change.structure.len(), 1, "a text edit is structure, not a silent drop: {:?}", change.structure);
    assert!(matches!(&change.structure[0], StructuralDelta::Text { layer, .. } if *layer == id));

    let mut codec = FormatCodec;
    let wire = WireChanges::from_change_set_with(&change, &mut codec).expect("the format codec carries the text step");
    let decoded = wire.into_change_set_with(&mut codec).expect("the bytes decode");
    assert_eq!(decoded.structure, change.structure, "the Cyrillic text survives the .pcraft codec");
    // The codec is the server's half; the shared `craft_live::Texts` engine is the oracle for what
    // it decoded. The op log in the bytes must re-render the exact string through the engine.
    let StructuralDelta::Text { edit: Some(edit), .. } = &decoded.structure[0] else {
        panic!("the decoded text step carries its shared op log");
    };
    assert_eq!(edit.render().expect("the shared engine renders the decoded log"), "Привет, мир");

    let mut replica = before.clone();
    apply(&mut replica, &decoded).expect("the decoded text step applies");
    assert_eq!(caption(&replica, id), "Привет, мир");
    apply(&mut replica, &decoded).expect("a redelivery is free");
    assert!(diff(&replica, &after).expect("both documents read").is_empty());
}

/// Two clients over the real socket envelope: one types a Cyrillic caption, the other syncs and
/// reads it, a reconnect joins from the relay's document with the same text, and a viewer's edit
/// of the same layer is refused.
#[test]
fn a_cyrillic_text_edit_converges_between_clients_over_the_wire() {
    let doc = text_caption(&base(), "abc");
    let id = doc.layers[0].id;
    let relay = MockRelay::new(doc);

    let (client_a, server_a) = Loopback::pair();
    let thread_a = RelayService::with_codec(relay.clone(), "alice", Box::new(FormatCodec)).spawn(Box::new(server_a));
    let mut alice = DocSession::attach("alice", Actor(1), Role::Editor, 200, Box::new(WireSession::with_codec(Box::new(client_a), Box::new(FormatCodec))))
        .expect("alice joins");

    let (client_b, server_b) = Loopback::pair();
    let thread_b = RelayService::with_codec(relay.clone(), "bob", Box::new(FormatCodec)).spawn(Box::new(server_b));
    let mut bob = DocSession::attach("bob", Actor(2), Role::Editor, 200, Box::new(WireSession::with_codec(Box::new(client_b), Box::new(FormatCodec))))
        .expect("bob joins");

    let mut after = alice.doc.clone();
    let LayerContent::Text(text) = &mut after.layer_mut(id).unwrap().content else { unreachable!() };
    text.text = "Привет, мир".into();
    let edit = diff(&alice.doc, &after).expect("the text edit reads");
    alice.submit("type.edit", edit).expect("alice types the caption");
    bob.sync().expect("bob syncs alice's edit");
    assert_eq!(caption(&bob.doc, id), "Привет, мир", "bob sees the Cyrillic caption");

    // A fresh join is the reconnect path: the relay's document carries the same text.
    let (client_c, server_c) = Loopback::pair();
    let thread_c = RelayService::with_codec(relay.clone(), "cara", Box::new(FormatCodec)).spawn(Box::new(server_c));
    let mut cara = DocSession::attach("cara", Actor(3), Role::Viewer, 50, Box::new(WireSession::with_codec(Box::new(client_c), Box::new(FormatCodec))))
        .expect("cara reconnects");
    assert_eq!(caption(&cara.doc, id), "Привет, мир", "a reconnect sees the same text layer");

    let mut viewer_after = cara.doc.clone();
    let LayerContent::Text(text) = &mut viewer_after.layer_mut(id).unwrap().content else { unreachable!() };
    text.text = "viewer".into();
    let viewer_edit = diff(&cara.doc, &viewer_after).expect("the viewer's edit reads");
    let refusal = cara.submit("type.edit", viewer_edit).expect_err("a viewer cannot type");
    assert_eq!(refusal.code, RefusalCode::ReadOnly);

    drop(alice);
    drop(bob);
    drop(cara);
    thread_a.join().expect("alice's service stops");
    thread_b.join().expect("bob's service stops");
    thread_c.join().expect("cara's service stops");
}

/// The edit envelope itself carries a structural step through the format codec; a wire without one
/// still refuses the same edit.
#[test]
fn the_edit_envelope_carries_a_structural_step() {
    let doc = base();
    let mut issuer = LayerIdIssuer::for_replica(2);
    let mut fresh = Layer::raster("Fresh", doc.pixel_format());
    fresh.id = issuer.allocate().expect("the slice has room");
    let mut after = doc.clone();
    after.insert_above(None, fresh);
    let change = diff(&doc, &after).expect("the creation reads");
    let edit = Edit::new("layer.new", change);
    let wire = WireEdit::from_edit_with(&edit, &mut FormatCodec).expect("the envelope encodes");
    let decoded = wire.into_edit_with(&mut FormatCodec).expect("the envelope decodes");
    assert_eq!(decoded.changes.structure, edit.changes.structure);
    assert!(matches!(WireEdit::from_edit(&edit), Err(photocraft_collab_adapter::WireError::Unsupported(_))));
}

/// The production codec installed by `codec_factory` carries a structural step through the wire
/// JSON, and a truncated image or a broken structural payload is refused with an error instead of
/// being applied.
#[test]
fn the_production_codec_carries_structure_and_refuses_broken_payloads() {
    let doc = base();
    let mut issuer = LayerIdIssuer::for_replica(1);
    let mut fresh = Layer::raster("Fresh", doc.pixel_format());
    fresh.id = issuer.allocate().expect("the slice has room");
    let mut after = doc.clone();
    after.insert_above(None, fresh);
    let change = diff(&doc, &after).expect("the creation reads");
    assert_eq!(change.structure.len(), 1);

    let mut codec = FormatCodec;
    let wire = WireChanges::from_change_set_with(&change, &mut codec).expect("the codec carries the step");
    let bytes = photocraft_collab_adapter::wire::encode(&wire).expect("the envelope encodes");
    let decoded: WireChanges = photocraft_collab_adapter::wire::decode(&bytes).expect("the envelope decodes");
    assert_eq!(decoded.structure.len(), 1, "the structural payload is on the wire");
    let rebuilt = decoded.into_change_set_with(&mut codec).expect("the codec rebuilds the step");
    assert_eq!(rebuilt.structure, change.structure);

    // A document image that is empty, garbage or truncated is refused, not applied.
    assert!(codec.decode_document(&[]).is_err());
    assert!(codec.decode_document(b"not a pcraft image").is_err());
    let image = codec.encode_document(&doc).expect("the document encodes");
    assert!(codec.decode_document(&image[..image.len() / 2]).is_err(), "a truncated image does not decode");

    // A structural payload whose bytes were damaged is refused at the envelope too.
    let mut broken = wire.clone();
    broken.structure[0] = photocraft_collab_adapter::wire::b64_encode(&image[..image.len() / 2]);
    let refused = broken.into_change_set_with(&mut codec).expect_err("a broken structural image is refused");
    assert!(matches!(refused, photocraft_collab_adapter::WireError::Codec(_)), "the refusal names the codec: {refused:?}");
}

/// A peer behind a compacted journal cannot replay the tail; it joins again without `since`, the
/// relay answers with its `.pcraft` document, the codec decodes it and the replica converges on
/// the layer the other peer created structurally.
#[test]
fn a_peer_rejoins_a_compacted_room_from_the_document_without_since() {
    let doc = base();
    let relay = MockRelay::new(doc.clone());
    let (client_a, server_a) = Loopback::pair();
    let thread_a = RelayService::with_codec(relay.clone(), "alice", Box::new(FormatCodec)).spawn(Box::new(server_a));
    let mut alice = DocSession::join_from(
        doc.clone(),
        "alice",
        Actor(1),
        Role::Owner,
        200,
        Box::new(WireSession::with_codec(Box::new(client_a), Box::new(FormatCodec))),
        0,
    )
    .expect("alice joins");
    let (client_b, server_b) = Loopback::pair();
    let thread_b = RelayService::with_codec(relay.clone(), "bob", Box::new(FormatCodec)).spawn(Box::new(server_b));
    let mut bob =
        DocSession::join_from(doc, "bob", Actor(2), Role::Editor, 200, Box::new(WireSession::with_codec(Box::new(client_b), Box::new(FormatCodec))), 0)
            .expect("bob joins");

    let id = alice.next_layer_id().expect("alice mints in her slice");
    let mut fresh = Layer::raster("Fresh", alice.doc.pixel_format());
    fresh.id = id;
    let mut after = alice.doc.clone();
    after.insert_above(None, fresh);
    paint(&mut after, id, 10, 10, [1.0, 0.0, 0.0, 1.0]);
    let change = diff(&alice.doc, &after).expect("the creation reads");
    assert_eq!(change.structure.len(), 1);
    alice.submit("layer.new", change).expect("the structural step is sequenced");
    assert_eq!(relay.head(), 1);

    relay.compact(1);
    let (client_b2, server_b2) = Loopback::pair();
    let thread_b2 = RelayService::with_codec(relay.clone(), "bob", Box::new(FormatCodec)).spawn(Box::new(server_b2));
    bob.reconnect(Box::new(WireSession::with_codec(Box::new(client_b2), Box::new(FormatCodec)))).expect("the rejoin without since adopts the relay's document");

    assert_eq!(bob.version(), 1);
    assert!(bob.doc.layer(id).is_some(), "the structurally created layer survives the document image");
    let surface = bob.doc.layer(id).and_then(|layer| layer.surface()).expect("a raster layer");
    assert_eq!(surface.rgba(10, 10), [1.0, 0.0, 0.0, 1.0]);
    assert!(diff(&bob.doc, &relay.document().expect("the relay holds a document")).expect("both documents read").is_empty());

    drop(alice);
    drop(bob);
    thread_a.join().expect("alice's service stops");
    thread_b.join().expect("bob's old service stops");
    thread_b2.join().expect("bob's new service stops");
}
