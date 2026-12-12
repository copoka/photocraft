//! The 100-megapixel room: TASK §5's "a big document, two clients, no lost pixels" measured
//! headlessly.
//!
//! Four 10 000 × 10 000 raster layers are 400 megapixels in one document, which the document
//! model holds as sparse copy-on-write tiles: an untouched layer costs nothing, a stroke costs
//! the tiles it touched and a join from the relay's document shares those tiles instead of
//! copying them. The case joins two peers from the authoritative document, paints more than ten
//! strokes across all four layers — including two pairs in one tile — undoes the long per-actor
//! history, catches a peer up by its last version and checks the tile-frame and snapshot bounds.
//!
//! It is env-gated rather than `#[ignore]`d: the acceptance measurement runs when the operator
//! sets `CRAFT_BIG_DOC=1`, and a normal `cargo test` returns at once and says it skipped.

use std::time::{Duration, Instant};

use photocraft_collab_adapter::{
    Actor, ChangeSet, DEFAULT_DECODED_LIMIT, DEFAULT_FRAME_LIMIT, DocSession, MockRelay, Role, SnapshotSink, decode_batch, diff, encode_batch,
};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer, LayerId};
use photocraft_geom::{Rect, Size, TileCoord};

/// The canvas edge. 10 000² is 100 megapixels; four layers make the room 400.
const SIDE: u32 = 10_000;
const LAYERS: usize = 4;

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn big_document() -> Document {
    let mut doc = Document::new("big", Size::new(SIDE, SIDE), ColorMode::Rgb, SampleType::U8);
    for index in 0..LAYERS {
        doc.layers.push(Layer::raster(format!("Layer {index}"), doc.pixel_format()));
    }
    doc
}

fn paint(doc: &mut Document, layer: LayerId, x: i32, y: i32, rgba: [f32; 4]) {
    let l = doc.layer_mut(layer).expect("a layer");
    let surface = l.surface_mut().expect("a raster surface");
    let px = photocraft_raster::from_rgba(&surface.format(), rgba);
    surface.fill_rect(Rect::from_xywh(x, y, 8, 8), &px);
}

/// The delta of one dab, as the engine hook would produce it.
fn stroke(doc: &Document, layer: LayerId, x: i32, y: i32, rgba: [f32; 4]) -> ChangeSet {
    let mut after = doc.clone();
    paint(&mut after, layer, x, y, rgba);
    diff(doc, &after).expect("the dab reads")
}

fn pixel(doc: &Document, layer: LayerId, x: i32, y: i32) -> [u8; 4] {
    let surface = doc.layer(layer).and_then(|l| l.surface()).expect("a raster surface");
    surface.rgba(x, y).map(|channel| (channel * 255.0).round() as u8)
}

fn same(a: &Document, b: &Document) -> bool {
    diff(a, b).expect("the documents are readable").is_empty()
}

fn attach(relay: &MockRelay, peer: &str, actor: u64, role: Role) -> DocSession {
    DocSession::attach(peer, Actor(actor), role, 64, Box::new(relay.connect(peer))).expect("the relay accepts the join")
}

/// Encode one operation the way the socket would and check both bounds: no frame over the
/// encoded limit, the decoded tiles identical to the stroke, and every frame under the decoded
/// limit too. Returns the frame count and the largest frame.
fn frame_bounds(set: &ChangeSet) -> (usize, usize) {
    let frames = encode_batch(&set.tiles, DEFAULT_FRAME_LIMIT).expect("a stroke fits the frame limit");
    assert!(frames.iter().all(|frame| frame.len() <= DEFAULT_FRAME_LIMIT), "a frame over the encoded limit escaped");
    let decoded = decode_batch(&frames, DEFAULT_DECODED_LIMIT).expect("the frame decodes under the decoded limit");
    assert_eq!(decoded, set.tiles, "the frame bound did not lose the stroke");
    let largest = frames.iter().map(Vec::len).max().unwrap_or(0);
    (frames.len(), largest)
}

/// A snapshot image of the stored tiles only. The relay's sink is the host's encoder; this test
/// has no `.pcraft` writer, so it serialises the tiles the document actually holds and compresses
/// them, which is enough to prove the image is bounded by the strokes, not the canvas.
struct TileImageSink;

impl SnapshotSink for TileImageSink {
    fn snapshot(&mut self, doc: &Document, version: u64) -> Result<Vec<u8>, String> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&version.to_le_bytes());
        for (_, _, layer) in doc.walk() {
            raw.extend_from_slice(&layer.id.0.to_le_bytes());
            if let Some(surface) = layer.surface() {
                raw.extend_from_slice(&(surface.tile_count() as u32).to_le_bytes());
                for (coord, tile) in surface.tiles() {
                    raw.extend_from_slice(&coord.tx.to_le_bytes());
                    raw.extend_from_slice(&coord.ty.to_le_bytes());
                    raw.extend_from_slice(&tile.bytes());
                }
            }
        }
        Ok(ruzstd::encoding::compress_to_vec(&raw[..], ruzstd::encoding::CompressionLevel::Fastest))
    }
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

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// What a batch of strokes cost: time on the latency path and the frames they produced.
#[derive(Default)]
struct StrokeStats {
    apply: Duration,
    frames: usize,
    largest_frame: usize,
}

/// Submit a batch of dabs the way the engine hook would: build each delta, check its frames, and
/// time the relay round-trip. Returns the accumulated cost.
fn submit_strokes(session: &mut DocSession, ids: &[LayerId], strokes: &[(usize, i32, i32, [f32; 4])]) -> StrokeStats {
    let mut stats = StrokeStats::default();
    for &(layer, x, y, color) in strokes {
        let set = stroke(&session.doc, ids[layer], x, y, color);
        let (count, largest) = frame_bounds(&set);
        (stats.frames, stats.largest_frame) = (stats.frames + count, stats.largest_frame.max(largest));
        let started = Instant::now();
        session.submit("paint.stroke", set).expect("the replica paints");
        stats.apply += started.elapsed();
    }
    stats
}

/// Undo `steps` steps of the actor's history and time the whole pass.
fn undo_steps(session: &mut DocSession, steps: usize) -> Duration {
    let mut undo = Duration::ZERO;
    for _ in 0..steps {
        let started = Instant::now();
        session.undo().expect("a step of the long history reverts");
        undo += started.elapsed();
    }
    undo
}

/// The owner's dabs are gone and the editor's stay, in both shared tiles and elsewhere.
fn assert_owner_undone(
    doc: &Document,
    ids: &[LayerId],
    owner: &[(usize, i32, i32, [f32; 4])],
    editor: &[(usize, i32, i32, [f32; 4])],
    untouched: &[[u8; 4]],
    editor_pixels: &[[u8; 4]],
) {
    for &(layer, x, y, _) in owner {
        assert_eq!(pixel(doc, ids[layer], x, y), untouched[layer], "the owner's dab is gone");
    }
    for (&(layer, x, y, _), expected) in editor.iter().zip(editor_pixels) {
        assert_eq!(pixel(doc, ids[layer], x, y), *expected, "the editor's dab stayed");
    }
}

#[test]
fn a_hundred_megapixel_room_joins_paints_undoes_and_reconnects() {
    if std::env::var("CRAFT_BIG_DOC").as_deref() != Ok("1") {
        eprintln!("skipped the 100 MP room; set CRAFT_BIG_DOC=1 to measure it");
        return;
    }
    let baseline = peak_rss_kib();

    // The cabinet's `.pcraft` already contains one stroke when the room opens. Both peers join
    // from the relay's document, the snapshot path RFC-0020 describes.
    let mut doc = big_document();
    let pre = doc.layers[0].id;
    paint(&mut doc, pre, 10, 10, RED);
    let relay = MockRelay::with_snapshot(doc, Box::new(TileImageSink));

    let join_started = Instant::now();
    let mut alice = attach(&relay, "alice", 1, Role::Owner);
    let mut bob = attach(&relay, "bob", 2, Role::Editor);
    let join = join_started.elapsed();

    assert_eq!(alice.doc.size.width, SIDE);
    assert_eq!(alice.doc.size.height, SIDE);
    assert_eq!(alice.doc.layers.len(), LAYERS);
    assert!(same(&alice.doc, &bob.doc), "both peers joined the same document");

    // A join from the document shares the stored tiles: the pre-existing stroke costs one Arc,
    // not a 256 KiB copy per peer.
    let server = relay.document().expect("the relay holds the document");
    let server_tile = server.layer(pre).and_then(|l| l.surface()).and_then(|s| s.tile(TileCoord::new(0, 0))).expect("the pre-stroke tile");
    let joined_tile = alice.doc.layer(pre).and_then(|l| l.surface()).and_then(|s| s.tile(TileCoord::new(0, 0))).expect("the joined tile");
    assert!(std::sync::Arc::ptr_eq(server_tile, joined_tile), "a document join shares tiles instead of copying them");

    let ids: Vec<LayerId> = alice.doc.layers.iter().map(|layer| layer.id).collect();
    // Eight strokes from the owner across all four layers, two of them in tile (0,0) and (1,1)
    // so the other peer's strokes land in the same tiles.
    let alice_strokes = [
        (0usize, 30, 30, RED),
        (0, 100, 100, BLUE),
        (1, 300, 300, GREEN),
        (1, 1200, 40, RED),
        (2, 600, 600, BLUE),
        (2, 5000, 5000, GREEN),
        (3, 2400, 2400, RED),
        (3, 9000, 9000, BLUE),
        // Painted after bob's socket drops, so his reconnect has a tail to replay.
        (2, 1000, 1000, RED),
        (3, 7000, 7000, GREEN),
    ];
    let bob_strokes = [(0usize, 200, 40, GREEN), (1, 400, 400, RED), (2, 8000, 100, BLUE), (3, 100, 8000, RED)];

    let mut apply = Duration::ZERO;
    let mut frames = 0usize;
    let mut largest_frame = 0usize;

    // The first eight owner strokes; the last two wait until bob is disconnected.
    let first = submit_strokes(&mut alice, &ids, &alice_strokes[..8]);
    (apply, frames, largest_frame) = (apply + first.apply, frames + first.frames, largest_frame.max(first.largest_frame));

    // The editor's four strokes; two of them share a tile with an owner stroke and must merge.
    let editor = submit_strokes(&mut bob, &ids, &bob_strokes);
    (apply, frames, largest_frame) = (apply + editor.apply, frames + editor.frames, largest_frame.max(editor.largest_frame));

    alice.sync().expect("alice converges");
    bob.sync().expect("bob converges");
    assert!(same(&alice.doc, &relay.document().expect("the relay's document")));
    assert!(same(&alice.doc, &bob.doc), "twelve strokes across four layers converge");

    // The pairs that shared a tile both survive: a sparse patch merges per pixel.
    assert_eq!(pixel(&bob.doc, ids[0], 30, 30), [255, 0, 0, 255]);
    assert_eq!(pixel(&bob.doc, ids[0], 200, 40), [0, 255, 0, 255]);
    assert_eq!(pixel(&alice.doc, ids[1], 300, 300), [0, 255, 0, 255]);
    assert_eq!(pixel(&alice.doc, ids[1], 400, 400), [255, 0, 0, 255]);

    // Bob's socket drops; Alice paints two more; the reconnect replays exactly the tail after
    // bob's last version, not the document.
    let tail = &alice_strokes[8..];
    let catch_up = submit_strokes(&mut alice, &ids, tail);
    (apply, frames, largest_frame) = (apply + catch_up.apply, frames + catch_up.frames, largest_frame.max(catch_up.largest_frame));
    let missed = relay.head() - bob.version();
    let replay_started = Instant::now();
    bob.reconnect(Box::new(relay.connect("bob"))).expect("bob rejoins from his last version");
    let replay = replay_started.elapsed();
    assert_eq!(missed, tail.len() as u64, "only the tail was replayed");
    assert_eq!(bob.version(), relay.head());
    assert!(same(&alice.doc, &bob.doc), "the tail brought bob current");

    // Undo the owner's whole ten-step history. The editor's pixels share two tiles but never the
    // owner's pixels, so every undo applies; the owner's dabs go, the editor's stay.
    let untouched: Vec<[u8; 4]> = ids.iter().map(|&id| pixel(&alice.doc, id, 9900, 9900)).collect();
    let bob_pixels: Vec<[u8; 4]> = bob_strokes.iter().map(|&(layer, x, y, _)| pixel(&alice.doc, ids[layer], x, y)).collect();
    assert_eq!(alice.history().map_or(0, |history| history.undo_len()), alice_strokes.len(), "the owner's whole history is undoable before the undo pass");
    let undo = undo_steps(&mut alice, alice_strokes.len());
    assert!(!alice.can_undo(), "the whole owner history was undone");
    assert!(alice.can_redo());
    bob.sync().expect("bob sees the undos");
    assert_owner_undone(&alice.doc, &ids, &alice_strokes, &bob_strokes, &untouched, &bob_pixels);
    assert!(same(&alice.doc, &bob.doc));

    // A durable snapshot is the compaction point; its image holds the stored tiles, so it is
    // bounded by the strokes and not by the 400-megapixel canvas.
    let snapshot_started = Instant::now();
    let snapshot = relay.snapshot().expect("the relay writes a snapshot through its sink");
    let snapshot_time = snapshot_started.elapsed();
    assert_eq!(snapshot.version, relay.head());
    assert_eq!(relay.journal_len(), 0, "the journal behind the snapshot is dropped");
    assert!(!snapshot.is_empty());
    assert!(snapshot.len() < 4 * 1024 * 1024, "a 100 MP room's snapshot is {} bytes, not megabytes of canvas", snapshot.len());

    // A third peer joins the compacted room from the document and reads the same bytes.
    let carol_started = Instant::now();
    let carol = attach(&relay, "carol", 3, Role::Viewer);
    let carol_join = carol_started.elapsed();
    assert_eq!(carol.version(), relay.head());
    assert!(same(&carol.doc, &alice.doc), "a late viewer joins the snapshot and converges");

    let peak = peak_rss_kib();
    println!(
        "BIG_DOC side={SIDE} layers={LAYERS} megapixels={} strokes={} join_ms={:.2} apply_ms={:.2} undo_ms={:.2} replay_ms={:.2} late_join_ms={:.2} snapshot_ms={:.2} frames={} max_frame_bytes={} snapshot_bytes={} peak_rss_mib={:.1} baseline_rss_mib={:.1}",
        u64::from(SIDE) * u64::from(SIDE) * LAYERS as u64 / 1_000_000,
        alice_strokes.len() + bob_strokes.len(),
        ms(join),
        ms(apply),
        ms(undo),
        ms(replay),
        ms(carol_join),
        ms(snapshot_time),
        frames,
        largest_frame,
        snapshot.len(),
        mib(peak),
        mib(baseline),
    );
    #[cfg(target_os = "linux")]
    assert!(peak > baseline, "the peak RSS reading is live");
}
