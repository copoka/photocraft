//! Conformance cases for the shared `craft_live::Texts` path behind a text layer's string.
//!
//! RFC-0020's text contract is the authority here: a text layer's string is a replicated sequence
//! of causally named characters, not a whole-string value. The three cases below are the ones a
//! restarted room, a redelivered edit and a persisted op log exercise:
//!
//! * a join after a restart seeds from the authoritative document and reaches the same bytes;
//! * applying the same edit twice changes nothing;
//! * the contract's opaque `TextState` round-trips through `ops()`/`from_ops()`.

use photocraft_collab_adapter::{TextEdit, TextState, TextStore, apply, diff, layer_text_id, seed_ops};
use photocraft_doc::{Document, LayerContent, TextLayer};

fn text_layer(text: &str) -> Document {
    let mut doc = Document::new("texts", photocraft_geom::Size::new(64, 64), photocraft_color::ColorMode::Rgb, photocraft_color::SampleType::U8);
    let mut layer = photocraft_doc::Layer::raster("Caption", doc.pixel_format());
    layer.content = LayerContent::Text(TextLayer { text: text.to_owned(), font_family: "Inter".into(), ..Default::default() });
    doc.layers.push(layer);
    doc
}

fn caption(doc: &Document) -> String {
    let LayerContent::Text(text) = &doc.layers[0].content else { panic!("the layer is text") };
    text.text.clone()
}

/// A room restarted from its journal replays the persisted op log onto the base document, and a
/// replica joining a compacted room reads the authoritative string. Both reach the same bytes: the
/// shared state is the operation log, not a second copy of the text.
#[test]
fn a_join_after_a_restart_seeds_the_text_to_the_authoritative_bytes() {
    let before = text_layer("abc");
    let mut after = before.clone();
    let LayerContent::Text(text) = &mut after.layers[0].content else { unreachable!() };
    text.text = "Привет, мир".into();

    let change = diff(&before, &after).expect("the text edit reads");
    let Some(photocraft_collab_adapter::StructuralDelta::Text { edit: Some(edit), .. }) = change.structure.first() else {
        panic!("the text step carries its shared op log");
    };

    // A restart that kept the journal: the store seeds from the base the journal was authored
    // against and replays the persisted operations, exactly as `TextState` holds them.
    let store = TextStore::new("texts");
    let id = layer_text_id(before.layers[0].id);
    store.apply_all(&id, &seed_ops("abc")).expect("the base seeds");
    for op in edit.state().ops() {
        store.merge_op(&id, &op).expect("the persisted operation merges");
    }
    assert_eq!(store.read(&id).as_deref(), Some("Привет, мир"), "the journal replay rebuilds the string");

    // A replica joining a compacted room opens the authoritative document and reads the same
    // bytes; there is no journal step left to apply.
    let mut restarted = after.clone();
    let compacted = TextStore::new("texts");
    let id = layer_text_id(restarted.layers[0].id);
    compacted.apply_all(&id, &seed_ops(&caption(&restarted))).expect("the authoritative string seeds");
    assert_eq!(compacted.read(&id).as_deref(), Some("Привет, мир"));

    // A replica that reconnects from the relay's document applies the step on the base replica,
    // and a replayed step on an authoritative replica is free.
    restarted = before.clone();
    apply(&mut restarted, &change).expect("the step lands on the base replica");
    assert_eq!(caption(&restarted), "Привет, мир");
    apply(&mut restarted, &change).expect("a replayed step is free on an authoritative replica");
}

/// A redelivery of the same text step changes nothing: the shared engine merges a repeated
/// operation id as a no-op, and the delta is idempotent on the side the document already holds.
#[test]
fn applying_the_same_text_edit_twice_changes_nothing() {
    let before = text_layer("hello");
    let mut after = before.clone();
    let LayerContent::Text(text) = &mut after.layers[0].content else { unreachable!() };
    text.text = "hello world".into();

    let change = diff(&before, &after).expect("the text edit reads");
    let Some(photocraft_collab_adapter::StructuralDelta::Text { edit: Some(edit), .. }) = change.structure.first() else {
        panic!("the text step carries its shared op log");
    };
    let once = edit.render().expect("the edit renders");
    let twice = edit.render().expect("a second render is the same");
    assert_eq!(once, twice);
    assert_eq!(once, "hello world");

    let mut replica = before.clone();
    apply(&mut replica, &change).expect("the first delivery lands");
    let snapshot = replica.clone();
    apply(&mut replica, &change).expect("the second delivery is a no-op");
    assert_eq!(replica, snapshot);

    let store = TextStore::new("texts");
    let id = layer_text_id(replica.layers[0].id);
    store.apply_all(&id, &seed_ops("hello")).expect("the base seeds");
    store.apply_all(&id, &edit.ops).expect("the first delivery merges");
    store.apply_all(&id, &edit.ops).expect("the redelivery merges to the same state");
    assert_eq!(store.read(&id).as_deref(), Some("hello world"));
}

/// The contract state is the operation log: rebuilding it from `ops()` is the same state, and a
/// store replaying those operations reaches the same string.
#[test]
fn the_contract_state_roundtrips_the_operator_log() {
    let edit = TextEdit::replace("abc", "Привет, мир");
    let state = edit.state();
    let rebuilt = TextState::from_ops(state.ops());
    assert_eq!(rebuilt, state, "from_ops(ops()) is the same opaque state");
    assert_eq!(rebuilt.ops().count(), state.ops().count());

    let store = TextStore::new("texts");
    let id = layer_text_id(photocraft_doc::LayerId(7));
    store.ensure(&id).expect("the text exists");
    for op in rebuilt.ops() {
        store.merge_op(&id, &op).expect("every persisted operation merges");
    }
    assert_eq!(store.read(&id).as_deref(), Some("Привет, мир"));
}
