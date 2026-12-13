//! The cabinet host's commit point: a live room commits through the production sinks in
//! `photocraft_io::collab_commit`, and the bytes the cabinet stores open with the room's layers
//! and text — both as native `.pcraft` and as PSD (`TASK` §7).
//!
//! The sinks live in `photocraft-io` (L4) because serialising needs the format crate and this
//! crate's PSD writer; the adapter (L2) only declares the [`CommitSink`] seam. The relay here is
//! the cabinet host's own: a room whose commit callback is the production sink, not a relay
//! without one (which would answer `Unsupported`).

use photocraft_collab_adapter::{Actor, DocSession, Role, Session, diff};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, TextLayer};
use photocraft_geom::{Affine, Rect, Size};
use photocraft_io::collab_commit::{CommitFormat, relay_with_commit};

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
/// A Cyrillic caption: the commit path must keep non-ASCII text through both `.pcraft` and PSD.
const CAPTION: &str = "Привет, мир";

fn base() -> Document {
    let mut doc = Document::new("cabinet-commit", Size::new(800, 600), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
    let text =
        TextLayer { text: CAPTION.to_owned(), font_family: "Inter".to_owned(), size_pt: 24.0, transform: Affine::translate(40.0, 80.0), ..Default::default() };
    doc.layers.push(Layer::new("Caption", LayerContent::Text(text)));
    doc
}

fn paint(doc: &mut Document, x: i32, y: i32, rgba: [f32; 4]) {
    let layer = doc.layers[0].id;
    let surface = doc.layer_mut(layer).expect("a layer").surface_mut().expect("a raster surface");
    let px = photocraft_raster::from_rgba(&surface.format(), rgba);
    surface.fill_rect(Rect::from_xywh(x, y, 8, 8), &px);
}

fn stroke(doc: &Document, x: i32, y: i32, rgba: [f32; 4]) -> photocraft_collab_adapter::ChangeSet {
    let mut after = doc.clone();
    paint(&mut after, x, y, rgba);
    diff(doc, &after).expect("the dab reads")
}

fn pixel(doc: &Document, layer: usize, x: i32, y: i32) -> [u8; 4] {
    let surface = doc.layers[layer].surface().expect("a raster surface");
    surface.rgba(x, y).map(|channel| (channel * 255.0).round() as u8)
}

fn caption(doc: &Document) -> &str {
    doc.layers
        .iter()
        .find_map(|layer| match &layer.content {
            LayerContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .expect("the room keeps its text layer")
}

/// Two actors paint in one room and the owner commits the relay's authoritative document.
fn commit_room(relay: &photocraft_collab_adapter::MockRelay) -> u64 {
    let mut alice = DocSession::attach("alice", Actor(1), Role::Owner, 200, Box::new(relay.connect("alice"))).expect("alice joins");
    let mut bob = DocSession::attach("bob", Actor(2), Role::Editor, 200, Box::new(relay.connect("bob"))).expect("bob joins");

    alice.submit("paint.stroke", stroke(&alice.doc, 10, 10, RED)).expect("alice paints red");
    bob.sync().expect("bob sees red");
    bob.submit("paint.stroke", stroke(&bob.doc, 100, 100, GREEN)).expect("bob paints green");
    alice.sync().expect("alice sees green");
    assert_eq!(alice.version(), 2);

    let mut owner = relay.connect("alice");
    owner.join(Role::Owner, None).expect("the owner joins");
    owner.commit().expect("the sink serialises the relay's document").version
}

/// The committed file has the room's layers and its text, and the actors' pixels are in place.
fn assert_room_file(opened: &Document) {
    assert_eq!(opened.layers.len(), 2, "the room's layers came back");
    assert_eq!(opened.layers[0].name, "Paint");
    assert_eq!(opened.layers[1].name, "Caption");
    assert!(matches!(opened.layers[0].content, LayerContent::Raster(_)), "the paint layer stays a raster layer");
    assert!(matches!(opened.layers[1].content, LayerContent::Text(_)), "the caption stays a text layer");
    assert_eq!(caption(opened), CAPTION, "the text is the one the room committed");
    assert_eq!(pixel(opened, 0, 10, 10), [255, 0, 0, 255], "alice's red is in the file");
    assert_eq!(pixel(opened, 0, 100, 100), [0, 255, 0, 255], "bob's green is in the file");
}

#[test]
fn a_pcraft_commit_opens_with_the_rooms_layers_and_text() {
    let (relay, file) = relay_with_commit(base(), CommitFormat::Pcraft);
    assert!(!file.is_pending().expect("the handle"), "no file before the room commits");
    assert_eq!(commit_room(&relay), relay.head());

    let bytes = file.take().expect("the sink").expect("the sink wrote the file");
    assert!(photocraft_format::is_pcraft(&bytes));
    let opened = photocraft_format::load_from_bytes_with(&bytes, &photocraft_format::LoadOptions { preserve_ids: true, ..Default::default() })
        .expect("the committed .pcraft opens");
    assert_room_file(&opened);
    let authoritative = relay.document().expect("the relay holds the document");
    assert_eq!(opened.layers[0].id, authoritative.layers[0].id, "layer ids survive the .pcraft image");
    assert!(diff(&authoritative, &opened).expect("both documents are readable").is_empty(), "the .pcraft image is the authoritative document");
}

#[test]
fn a_psd_commit_opens_with_the_rooms_layers_and_text() {
    let (relay, file) = relay_with_commit(base(), CommitFormat::Psd);
    assert_eq!(commit_room(&relay), relay.head());

    let bytes = file.take().expect("the sink").expect("the sink wrote the file");
    let opened = photocraft_io::import("commit.psd", &bytes).expect("the committed PSD opens").document;
    assert_room_file(&opened);
}
