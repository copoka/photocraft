//! The document codec, implemented where `photocraft-format` lives, carries a structural delta and
//! a join from the relay's document over the wire.
//!
//! The adapter (L2) declares [`DocumentCodec`] and never links the format crate. This case is the
//! server's half of that split: `.pcraft` bytes are the document payload, and a structural step is
//! a tiny `.pcraft` bundle whose document name carries the step's ids and anchors and whose layers
//! carry the before/after values. The encoder is deliberately not the production one — it exists
//! to prove that real format bytes pass through the wire and apply as the same change.

use photocraft_collab_adapter::{
    Actor, DocSession, DocumentCodec, Edit, LayerIdIssuer, Loopback, MockRelay, RelayService, Role, StructuralDelta, WireChanges, WireEdit, WireSession, apply,
    diff,
};
use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, LayerId};
use photocraft_geom::{Rect, Size};
use serde_json::{Value, json};

/// The host codec: `.pcraft` for documents, a one-layer `.pcraft` bundle plus a small metadata
/// document name for structural steps.
#[derive(Default)]
struct FormatCodec;

impl FormatCodec {
    fn save(&self, doc: &Document) -> Result<Vec<u8>, String> {
        photocraft_format::save_to_bytes(doc, &photocraft_format::SaveOptions::default()).map_err(|error| error.to_string())
    }

    fn load(&self, bytes: &[u8]) -> Result<Document, String> {
        let opts = photocraft_format::LoadOptions { preserve_ids: true, ..Default::default() };
        photocraft_format::load_from_bytes_with(bytes, &opts).map_err(|error| error.to_string())
    }
}

fn opt_id(value: Option<LayerId>) -> Value {
    value.map_or(Value::Null, |id| json!(id.0))
}

fn id_of(value: &Value, key: &str) -> Option<LayerId> {
    value.get(key).and_then(Value::as_u64).map(LayerId)
}

fn index_of(value: &Value, key: &str) -> Option<usize> {
    value.get(key).and_then(Value::as_u64).map(|index| index as usize)
}

fn layer_with_mask(id: LayerId, name: &str, mask: Option<&photocraft_doc::LayerMask>) -> Layer {
    let mut layer = Layer::raster(name, PixelFormat::RGBA8);
    layer.id = id;
    layer.mask = mask.cloned();
    layer
}

fn layer_with_content(id: LayerId, name: &str, content: &LayerContent) -> Layer {
    let mut layer = Layer::new(name, content.clone());
    layer.id = id;
    layer
}

/// The document image carries the original layer ids beside the `.pcraft` bytes.
///
/// `.pcraft` refuses to reserve a server id that is implausibly far ahead of the loader's process
/// counter (`reserve_ids_through`) and remaps it instead. A live document's ids are the relay's
/// identity space ([`photocraft_collab_adapter::LayerIdIssuer`]), so the codec records the ids in
/// walk order and restores them after the load; a layer delivered by a delta then addresses the
/// same layer on both sides.
const DOC_IDS_PREFIX: &str = "__pc_codec_doc__";

impl FormatCodec {
    fn document_ids(doc: &Document) -> Vec<u64> {
        doc.walk().into_iter().map(|(_, _, layer)| layer.id.0).collect()
    }

    fn restore_document_ids(doc: &mut Document, ids: &[u64]) -> Result<(), String> {
        let loaded: Vec<LayerId> = doc.walk().into_iter().map(|(_, _, layer)| layer.id).collect();
        if loaded.len() != ids.len() {
            return Err(format!("the image has {} layers and the metadata {} ids", loaded.len(), ids.len()));
        }
        for (loaded, original) in loaded.into_iter().zip(ids.iter().copied()) {
            let layer = doc.layer_mut(loaded).ok_or_else(|| format!("layer {:?} is missing after the load", loaded))?;
            layer.id = LayerId(original);
        }
        Ok(())
    }
}

impl DocumentCodec for FormatCodec {
    fn encode_document(&mut self, doc: &Document) -> Result<Vec<u8>, String> {
        let ids = Self::document_ids(doc);
        let mut copy = doc.clone();
        copy.name = format!("{DOC_IDS_PREFIX}{}", json!({ "name": doc.name, "ids": ids }));
        self.save(&copy)
    }

    fn decode_document(&mut self, bytes: &[u8]) -> Result<Document, String> {
        let mut doc = self.load(bytes)?;
        let Some(raw) = doc.name.strip_prefix(DOC_IDS_PREFIX) else {
            return Ok(doc);
        };
        let meta: Value = serde_json::from_str(raw).map_err(|error| error.to_string())?;
        let ids: Vec<u64> = meta
            .get("ids")
            .and_then(Value::as_array)
            .ok_or_else(|| "the document image has no id list".to_owned())?
            .iter()
            .map(|value| value.as_u64().ok_or_else(|| "the document id list is not numeric".to_owned()))
            .collect::<Result<_, _>>()?;
        doc.name = meta.get("name").and_then(Value::as_str).ok_or_else(|| "the document image has no name".to_owned())?.to_owned();
        Self::restore_document_ids(&mut doc, &ids)?;
        Ok(doc)
    }

    fn encode_structure(&mut self, delta: &StructuralDelta) -> Result<Vec<u8>, String> {
        let mut doc = Document::new("", Size::new(1, 1), ColorMode::Rgb, SampleType::U8);
        let meta = match delta {
            StructuralDelta::Create { layer, parent, above } => {
                doc.layers.push((**layer).clone());
                json!({ "kind": "create", "layer": layer.id.0, "parent": opt_id(*parent), "above": opt_id(*above), "after": 0 })
            }
            StructuralDelta::Delete { layer, parent } => {
                json!({ "kind": "delete", "layer": layer.0, "parent": opt_id(*parent) })
            }
            StructuralDelta::Move { layer, from_parent, from_above, to_parent, to_above } => json!({
                "kind": "move",
                "layer": layer.0,
                "from_parent": opt_id(*from_parent),
                "from_above": opt_id(*from_above),
                "to_parent": opt_id(*to_parent),
                "to_above": opt_id(*to_above),
            }),
            StructuralDelta::Mask { layer, before, after } => {
                doc.layers.push(layer_with_mask(*layer, "mask-before", before.as_ref()));
                doc.layers.push(layer_with_mask(*layer, "mask-after", after.as_ref()));
                json!({ "kind": "mask", "layer": layer.0, "before": 0, "after": 1 })
            }
            StructuralDelta::Smart { layer, before, after } => {
                doc.layers.push(layer_with_content(*layer, "smart-before", &LayerContent::Smart((**before).clone())));
                doc.layers.push(layer_with_content(*layer, "smart-after", &LayerContent::Smart((**after).clone())));
                json!({ "kind": "smart", "layer": layer.0, "before": 0, "after": 1 })
            }
            StructuralDelta::Content { layer, before, after } => {
                doc.layers.push(layer_with_content(*layer, "content-before", before));
                doc.layers.push(layer_with_content(*layer, "content-after", after));
                json!({ "kind": "content", "layer": layer.0, "before": 0, "after": 1 })
            }
        };
        doc.name = meta.to_string();
        self.save(&doc)
    }

    fn decode_structure(&mut self, bytes: &[u8]) -> Result<StructuralDelta, String> {
        let doc = self.load(bytes)?;
        let meta: Value = serde_json::from_str(&doc.name).map_err(|error| error.to_string())?;
        let kind = meta.get("kind").and_then(Value::as_str).ok_or_else(|| "the step has no kind".to_owned())?;
        let layer = id_of(&meta, "layer").ok_or_else(|| "the step has no layer id".to_owned())?;
        let after = index_of(&meta, "after").and_then(|index| doc.layers.get(index));
        let before = index_of(&meta, "before").and_then(|index| doc.layers.get(index));
        match kind {
            "create" => {
                let mut created = after.ok_or_else(|| "the create has no layer".to_owned())?.clone();
                // The `.pcraft` load may have remapped the id; the step's identity is the one the
                // relay issued, so restore it from the metadata.
                created.id = layer;
                Ok(StructuralDelta::Create { layer: Box::new(created), parent: id_of(&meta, "parent"), above: id_of(&meta, "above") })
            }
            "delete" => Ok(StructuralDelta::Delete { layer, parent: id_of(&meta, "parent") }),
            "move" => Ok(StructuralDelta::Move {
                layer,
                from_parent: id_of(&meta, "from_parent"),
                from_above: id_of(&meta, "from_above"),
                to_parent: id_of(&meta, "to_parent"),
                to_above: id_of(&meta, "to_above"),
            }),
            "mask" => {
                let before = before.ok_or_else(|| "the mask step has no before layer".to_owned())?;
                let after = after.ok_or_else(|| "the mask step has no after layer".to_owned())?;
                Ok(StructuralDelta::Mask { layer, before: before.mask.clone(), after: after.mask.clone() })
            }
            "smart" => {
                let (Some(before), Some(after)) = (before, after) else {
                    return Err("the smart step needs both layers".to_owned());
                };
                let (LayerContent::Smart(before), LayerContent::Smart(after)) = (&before.content, &after.content) else {
                    return Err("the smart step layers are not smart objects".to_owned());
                };
                Ok(StructuralDelta::Smart { layer, before: Box::new(before.clone()), after: Box::new(after.clone()) })
            }
            "content" => {
                let (Some(before), Some(after)) = (before, after) else {
                    return Err("the content step needs both layers".to_owned());
                };
                Ok(StructuralDelta::Content { layer, before: Box::new(before.content.clone()), after: Box::new(after.content.clone()) })
            }
            other => Err(format!("unknown structural kind {other}")),
        }
    }
}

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
