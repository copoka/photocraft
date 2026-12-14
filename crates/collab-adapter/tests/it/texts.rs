//! Conformance cases for the shared `craft_live::Texts` path behind a text layer's string.
//!
//! RFC-0020's text contract is the authority here: a text layer's string is a replicated sequence
//! of causally named characters, not a whole-string value. The three cases below are the ones a
//! restarted room, a redelivered edit and a persisted op log exercise:
//!
//! * a join after a restart seeds from the authoritative document and reaches the same bytes;
//! * applying the same edit twice changes nothing;
//! * the contract's opaque `TextState` round-trips through `ops()`/`from_ops()`.

use photocraft_collab_adapter::{
    Actor, DocSession, MockRelay, Role, STORE_DOCUMENT, TextEdit, TextState, TextStore, apply, apply_with_texts, diff, layer_text_id, seed_ops,
};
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

fn set_text(doc: &mut Document, text: &str) {
    let LayerContent::Text(content) = &mut doc.layers[0].content else { panic!("the layer is text") };
    content.text = text.to_owned();
}

/// A second edit written over the first one replaces it. The stateless path would seed the
/// second base with fresh ids and leave the first run beside it; the store path drops every live
/// character, so sequential typing reads as typing.
#[test]
fn a_sequential_edit_replaces_the_earlier_caption() {
    let base = text_layer("abc");
    let mut first = base.clone();
    set_text(&mut first, "one");
    let mut second = first.clone();
    set_text(&mut second, "two");

    let d1 = diff(&base, &first).expect("the first edit reads");
    let d2 = diff(&first, &second).expect("the second edit reads");

    let mut replica = base.clone();
    let store = TextStore::for_document(&base);
    apply_with_texts(&mut replica, &d1, &store).expect("the first edit lands");
    assert_eq!(caption(&replica), "one");
    apply_with_texts(&mut replica, &d2, &store).expect("the second edit lands");
    assert_eq!(caption(&replica), "two", "a sequential edit does not leave the previous run behind");
    apply_with_texts(&mut replica, &d2, &store).expect("a redelivery is free");
    assert_eq!(caption(&replica), "two");
}

/// Two edits written over the same base are a third-string case: both runs survive in the shared
/// engine's order instead of the second one being refused with `PropertyConflict`.
#[test]
fn two_concurrent_text_edits_both_survive() {
    let base = text_layer("abc");
    let mut left_doc = base.clone();
    set_text(&mut left_doc, "left");
    let mut right_doc = base.clone();
    set_text(&mut right_doc, "right");
    let left = diff(&base, &left_doc).expect("the left edit reads");
    let right = diff(&base, &right_doc).expect("the right edit reads");

    let mut replica = base.clone();
    let store = TextStore::for_document(&base);
    apply_with_texts(&mut replica, &left, &store).expect("the left run lands");
    apply_with_texts(&mut replica, &right, &store).expect("the third string merges instead of refusing");
    let merged = caption(&replica);
    assert!(merged.contains("left") && merged.contains("right"), "both concurrent runs survive: {merged:?}");

    // The same operations in the other order reach the same bytes: the merge is the engine's, not
    // the delivery order's.
    let mut other = base.clone();
    let other_store = TextStore::for_document(&base);
    apply_with_texts(&mut other, &right, &other_store).expect("the right run lands");
    apply_with_texts(&mut other, &left, &other_store).expect("the left run merges beside it");
    assert_eq!(caption(&other), merged);
}

/// A replica that joined a compacted document has no seeded base, but a whole-string replacement
/// still lands: the tombstones name characters it does not hold and the new run hangs from the
/// root, so the reading is the author's string.
#[test]
fn a_replica_without_the_base_still_lands_the_replacement() {
    let base = text_layer("abc");
    let mut after = base.clone();
    set_text(&mut after, "Привет, мир");
    let change = diff(&base, &after).expect("the edit reads");

    let store = TextStore::new(STORE_DOCUMENT);
    let mut replica = base.clone();
    apply_with_texts(&mut replica, &change, &store).expect("the replacement lands without a seeded base");
    assert_eq!(caption(&replica), "Привет, мир");
}

/// Two live sessions type over the same caption without syncing first. The relay sequences both
/// text deltas (text is lock-free by RFC-0020), and every replica converges on the merged string.
#[test]
fn two_sessions_converge_on_a_text_typed_concurrently() {
    let base = text_layer("abc");
    let relay = MockRelay::new(base);
    let mut alice = DocSession::attach("alice", Actor(1), Role::Owner, 8, Box::new(relay.connect("alice"))).expect("alice joins");
    let mut bob = DocSession::attach("bob", Actor(2), Role::Editor, 8, Box::new(relay.connect("bob"))).expect("bob joins");

    let mut alice_after = alice.doc.clone();
    set_text(&mut alice_after, "alice");
    let alice_edit = diff(&alice.doc, &alice_after).expect("alice's edit reads");
    let mut bob_after = bob.doc.clone();
    set_text(&mut bob_after, "bob");
    let bob_edit = diff(&bob.doc, &bob_after).expect("bob's edit reads");

    alice.submit("type", alice_edit).expect("alice's text is sequenced");
    // Bob never synced, so his delta is built on version 0 while the relay is at 1. A text delta
    // is the one structural step the relay still sequences: the shared engine merges the strings.
    bob.submit("type", bob_edit).expect("bob's concurrent text is sequenced, not refused as stale");
    assert_eq!(relay.head(), 2);

    alice.sync().expect("alice applies the tail");
    bob.sync().expect("bob applies the tail");
    let merged = caption(&alice.doc);
    assert!(merged.contains("alice") && merged.contains("bob"), "both runs survive: {merged:?}");
    assert_eq!(caption(&bob.doc), merged, "the two replicas and the relay agree");
    assert_eq!(caption(&relay.document().expect("the relay holds a document")), merged);
}
