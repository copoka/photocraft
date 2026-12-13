//! The 100-megapixel PSD room: TASK §«Тесты» — a PSD of 10 000² with layers opens into a live
//! room, two clients edit it, the commit returns PSD bytes, and reopening those bytes gives the
//! same layers and the same render.
//!
//! This is the PSD half of the round-trip the `.pcraft` case already covers
//! (`crates/io/tests/it/collab_commit.rs`). It lives here, in `photocraft-io` (L4), because the PSD
//! reader and writer are L4: the adapter (L2) only declares the [`CommitSink`] seam, and a
//! conformance case that needs `craft-psd` cannot sit under the adapter without an upward
//! dependency `cargo xtask layers` refuses. Everything between the sink and the reader — the
//! relay, the two replicas, per-user edits, the commit callback — is the adapter's own code.
//!
//! It is env-gated rather than `#[ignore]`d: the acceptance measurement runs when the operator
//! sets `CRAFT_BIG_PSD=1`, and a normal `cargo test` returns at once and says it skipped.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common::assert_docs_eq;
use craft_psd::PsdFile;
use photocraft_collab_adapter::{Actor, CommitReceipt, CommitSink, DocSession, MockRelay, Role, Session, diff};
use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_doc::{Document, Layer};
use photocraft_geom::{Rect, Size, TileCoord};

/// The canvas edge. 10 000² is 100 megapixels; three layers make the room 300.
const SIDE: u32 = 10_000;
const LAYERS: usize = 3;

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// The cabinet's PSD before the room opens: three sparse raster layers with a mark on each, so
/// the writer has real layer channels and the reader has something to bring back.
fn big_document() -> Document {
    let mut doc = Document::new("big-psd", Size::new(SIDE, SIDE), ColorMode::Rgb, SampleType::U8);
    for index in 0..LAYERS {
        doc.layers.push(Layer::raster(format!("Layer {index}"), doc.pixel_format()));
    }
    for (index, color) in [RED, GREEN, BLUE].into_iter().enumerate() {
        let id = doc.layers[index].id;
        paint(&mut doc, id, 100 + index as i32 * 500, 100, color);
    }
    doc
}

fn paint(doc: &mut Document, layer: photocraft_doc::LayerId, x: i32, y: i32, rgba: [f32; 4]) {
    let l = doc.layer_mut(layer).expect("a layer");
    let surface = l.surface_mut().expect("a raster surface");
    let px = photocraft_raster::from_rgba(&surface.format(), rgba);
    surface.fill_rect(Rect::from_xywh(x, y, 8, 8), &px);
}

/// The delta of one dab, as the engine hook would produce it.
fn stroke(doc: &Document, layer: photocraft_doc::LayerId, x: i32, y: i32, rgba: [f32; 4]) -> photocraft_collab_adapter::ChangeSet {
    let mut after = doc.clone();
    paint(&mut after, layer, x, y, rgba);
    diff(doc, &after).expect("the dab reads")
}

fn pixel(doc: &Document, layer: usize, x: i32, y: i32) -> [u8; 4] {
    let surface = doc.layers[layer].surface().expect("a raster surface");
    surface.rgba(x, y).map(|channel| (channel * 255.0).round() as u8)
}

fn same(a: &Document, b: &Document) -> bool {
    diff(a, b).expect("the documents are readable").is_empty()
}

/// The commit seam's PSD half: serialise the relay's authoritative document with the real writer
/// and keep the bytes, exactly as the cabinet host will.
struct PsdSink {
    saved: Arc<Mutex<Option<Vec<u8>>>>,
    spent: Arc<Mutex<Option<Duration>>>,
}

impl CommitSink for PsdSink {
    fn commit(&mut self, doc: &Document, version: u64) -> Result<CommitReceipt, String> {
        let started = Instant::now();
        let out = photocraft_io::export(doc, "commit.psd", &photocraft_io::ExportOptions::default()).map_err(|error| error.to_string())?;
        let spent = started.elapsed();
        let size = out.bytes.len() as u64;
        *self.saved.lock().map_err(|_| "the test sink was poisoned".to_owned())? = Some(out.bytes);
        *self.spent.lock().map_err(|_| "the test sink was poisoned".to_owned())? = Some(spent);
        Ok(CommitReceipt { version, bytes: size })
    }
}

/// A digest of the composited image: every stored tile of the RGBA8 render, sorted by coordinate,
/// so the two documents are compared whole rather than at a few probe points. Transparent tiles
/// are pruned by the compositor, so this costs the painted area, not the 100-megapixel canvas.
fn render_digest(doc: &Document) -> (blake3::Hash, usize) {
    let surface = photocraft_compose::flatten_to_surface(doc, PixelFormat::RGBA8, None);
    let mut tiles: Vec<(TileCoord, &Arc<photocraft_raster::Tile>)> = surface.tiles().map(|(coord, tile)| (*coord, tile)).collect();
    tiles.sort_by_key(|(coord, _)| *coord);
    let mut hasher = blake3::Hasher::new();
    for (coord, tile) in &tiles {
        hasher.update(&coord.tx.to_le_bytes());
        hasher.update(&coord.ty.to_le_bytes());
        hasher.update(&tile.bytes());
    }
    (hasher.finalize(), tiles.len())
}

/// Peak resident set so far, in KiB. `/proc/self/status` is Linux-specific; elsewhere the case
/// still measures time and reports no RSS.
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("VmHWM:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        })
        .unwrap_or(0)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[test]
fn a_hundred_megapixel_psd_opens_edits_commits_and_reopens() {
    if std::env::var("CRAFT_BIG_PSD").as_deref() != Ok("1") {
        eprintln!("skipped the 100 MP PSD room; set CRAFT_BIG_PSD=1 to measure it");
        return;
    }
    let baseline = peak_rss_kib();

    // The cabinet's file: a real PSD with three 10 000² layers, written by the same writer a
    // single-user save uses.
    let source_started = Instant::now();
    let source = photocraft_io::export(&big_document(), "room.psd", &photocraft_io::ExportOptions::default()).expect("the source PSD writes");
    let source_export = source_started.elapsed();
    let source_bytes = source.bytes.len();

    let import_started = Instant::now();
    let imported = photocraft_io::import("room.psd", &source.bytes).expect("the source PSD opens");
    let import = import_started.elapsed();
    assert!(imported.warnings.is_empty(), "a file the same writer produced opens without warnings: {:?}", imported.warnings);
    let opened = imported.document;
    assert_eq!(opened.size, Size::new(SIDE, SIDE));
    assert_eq!(opened.layers.len(), LAYERS, "the PSD's layers came back");

    // The room is authoritative for this document. Two peers join from it instead of replaying a
    // journal, the snapshot path RFC-0020 describes.
    let saved = Arc::new(Mutex::new(None));
    let spent = Arc::new(Mutex::new(None));
    let relay = MockRelay::with_commit(opened, Box::new(PsdSink { saved: Arc::clone(&saved), spent: Arc::clone(&spent) }));

    let join_started = Instant::now();
    let mut alice = DocSession::attach("alice", Actor(1), Role::Owner, 64, Box::new(relay.connect("alice"))).expect("alice joins");
    let mut bob = DocSession::attach("bob", Actor(2), Role::Editor, 64, Box::new(relay.connect("bob"))).expect("bob joins");
    let join = join_started.elapsed();
    assert!(same(&alice.doc, &bob.doc), "both peers joined the same document");
    let ids: Vec<_> = alice.doc.layers.iter().map(|layer| layer.id).collect();

    // Two clients edit: Alice paints on layers 0 and 2, Bob on layers 0 and 1, and the two on
    // layer 0 land in the same tile so the sparse patch has to merge per pixel.
    let mut apply = Duration::ZERO;
    for (layer, x, y, color) in [(0usize, 30, 30, RED), (2, 9000, 9000, BLUE)] {
        let set = stroke(&alice.doc, ids[layer], x, y, color);
        let started = Instant::now();
        alice.submit("paint.stroke", set).expect("the replica paints");
        apply += started.elapsed();
    }
    for (layer, x, y, color) in [(0usize, 200, 40, GREEN), (1, 400, 400, RED)] {
        let set = stroke(&bob.doc, ids[layer], x, y, color);
        let started = Instant::now();
        bob.submit("paint.stroke", set).expect("the replica paints");
        apply += started.elapsed();
    }
    alice.sync().expect("alice converges");
    bob.sync().expect("bob converges");
    assert!(same(&alice.doc, &bob.doc), "four strokes across three layers converge");
    assert_eq!(relay.head(), 4);

    // The owner asks the relay to commit; the sink serialises the relay's document, not a replica.
    let mut owner = relay.connect("alice");
    owner.join(Role::Owner, None).expect("the owner joins");
    let commit_started = Instant::now();
    let receipt = owner.commit().expect("the PSD sink serialises the authoritative document");
    let commit = commit_started.elapsed();
    assert_eq!(receipt.version, relay.head());
    let psd_started = Instant::now();
    let bytes = saved.lock().expect("the sink").take().expect("the sink wrote the file");
    let psd_ready = psd_started.elapsed();
    assert_eq!(receipt.bytes, bytes.len() as u64);

    // The bytes are a PSD: the file model parses and re-serialises byte for byte.
    let file = PsdFile::from_bytes(&bytes).expect("the commit is a PSD");
    assert_eq!(file.to_bytes().expect("the file model serialises"), bytes, "the PSD model is stable");
    assert_eq!(file.header.width, SIDE);
    assert_eq!(file.header.height, SIDE);

    // Reopening the committed bytes gives the relay's layers and the relay's render.
    let reopen_started = Instant::now();
    let reopened = photocraft_io::import("commit.psd", &bytes).expect("the committed PSD opens").document;
    let reopen = reopen_started.elapsed();
    let authoritative = relay.document().expect("the relay holds the document");
    assert_eq!(reopened.layers.len(), LAYERS);
    assert_docs_eq(&authoritative, &reopened);

    let digest_started = Instant::now();
    let (authoritative_digest, authoritative_tiles) = render_digest(&authoritative);
    let (reopened_digest, reopened_tiles) = render_digest(&reopened);
    let digest = digest_started.elapsed();
    assert_eq!(authoritative_tiles, reopened_tiles);
    assert_eq!(authoritative_digest, reopened_digest, "the committed PSD renders the same image");

    // The actors' pixels are in the file, at the coordinates each of them painted.
    assert_eq!(pixel(&reopened, 0, 30, 30), [255, 0, 0, 255], "alice's red is in the PSD");
    assert_eq!(pixel(&reopened, 0, 200, 40), [0, 255, 0, 255], "bob's green is in the PSD");
    assert_eq!(pixel(&reopened, 1, 400, 400), [255, 0, 0, 255], "bob's red is in the PSD");
    assert_eq!(pixel(&reopened, 2, 9000, 9000), [0, 0, 255, 255], "alice's blue is in the PSD");
    assert_eq!(pixel(&reopened, 1, 30, 30), pixel(&authoritative, 1, 30, 30), "an untouched pixel matches");

    let peak = peak_rss_kib();
    println!(
        "BIG_PSD side={SIDE} layers={LAYERS} megapixels={} source_bytes={source_bytes} source_export_ms={:.2} import_ms={:.2} join_ms={:.2} apply_ms={:.2} commit_ms={:.2} psd_bytes={} psd_ready_ms={:.2} reopen_ms={:.2} render_digest_ms={:.2} render_tiles={authoritative_tiles} peak_rss_mib={:.1} baseline_rss_mib={:.1}",
        u64::from(SIDE) * u64::from(SIDE) * LAYERS as u64 / 1_000_000,
        ms(source_export),
        ms(import),
        ms(join),
        ms(apply),
        ms(commit),
        bytes.len(),
        ms(psd_ready),
        ms(reopen),
        ms(digest),
        peak as f64 / 1024.0,
        baseline as f64 / 1024.0,
    );
    #[cfg(target_os = "linux")]
    assert!(peak > baseline, "the peak RSS reading is live");
}
