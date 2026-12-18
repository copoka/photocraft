//! The production document codec for a live session: `.pcraft` bytes for the two payloads the
//! tile envelope does not carry.
//!
//! The adapter (L2) declares [`photocraft_collab_adapter::DocumentCodec`] and never links the
//! format crate. This module is the host's implementation where `photocraft-format` (L3) lives,
//! next to the rest of the format code. It gives the wire, the relay's join and the owner's commit
//! the same encoder: a structural step travels as a tiny `.pcraft` bundle whose document name
//! carries the step's ids and anchors, and a document travels as an ordinary `.pcraft` image.
//!
//! A live document's layer ids are the relay's identity space (a replica's slice is far from the
//! loader's process counter), and `.pcraft` refuses to reserve an id that is implausibly far
//! ahead, remapping it on load. The document image therefore records the ids in walk order in its
//! name and restores them after the load; a structural delta addressed by `LayerId` then names
//! the same layer on both sides. This is a requirement of any codec implementation, not only of
//! this one.
//!
//! The encoder is deliberately not a wire format: the adapter base64-wraps whatever bytes come
//! out of it. The name carrier is enough for the structural payloads v1 defines; a production
//! sidecar can replace it without changing the adapter's contract.

use std::sync::Arc;

use photocraft_collab_adapter::{DocumentCodec, ElementId, ReplicaId, StructuralDelta, TextEdit, TextOp};
use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, LayerId};
use photocraft_geom::Size;
use serde_json::{Value, json};

/// The document image carries the original layer ids beside the `.pcraft` bytes in its name.
const DOC_IDS_PREFIX: &str = "__pc_codec_doc__";

/// The host's `.pcraft` codec: documents and structural steps for a live session.
#[derive(Clone, Copy, Debug, Default)]
pub struct FormatCodec;

/// The one production document-codec factory every endpoint installs on the wire.
///
/// The cabinet listener, the host example and the browser lane all use the same `.pcraft`
/// encoder; a connection takes its own instance because the codec is called once per payload.
/// Without it the envelope refuses a structural step and a join from a compacted journal with
/// `Unsupported`; with it both travel on the wire like the tile frame does.
pub fn codec_factory() -> Arc<dyn Fn() -> Box<dyn DocumentCodec> + Send + Sync> {
    Arc::new(|| Box::new(FormatCodec))
}

impl FormatCodec {
    fn save(&self, doc: &Document) -> Result<Vec<u8>, String> {
        photocraft_format::save_to_bytes(doc, &photocraft_format::SaveOptions::default()).map_err(|error| error.to_string())
    }

    fn load(&self, bytes: &[u8]) -> Result<Document, String> {
        let opts = photocraft_format::LoadOptions { preserve_ids: true, ..Default::default() };
        photocraft_format::load_from_bytes_with(bytes, &opts).map_err(|error| error.to_string())
    }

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

fn opt_id(value: Option<LayerId>) -> Value {
    value.map_or(Value::Null, |id| json!(id.0))
}

fn id_of(value: &Value, key: &str) -> Option<LayerId> {
    value.get(key).and_then(Value::as_u64).map(LayerId)
}

fn index_of(value: &Value, key: &str) -> Option<usize> {
    value.get(key).and_then(Value::as_u64).map(|index| index as usize)
}

/// One shared `ElementId` as `[replica, counter]`. The text op log is the contract's, so the codec
/// carries its ids rather than re-deriving them from a position.
fn element_json(id: ElementId) -> Value {
    json!([id.replica.0, id.counter])
}

fn element_of(value: &Value) -> Result<ElementId, String> {
    let pair = value.as_array().ok_or_else(|| "a text element id is not a pair".to_owned())?;
    let (Some(replica), Some(counter)) = (pair.first().and_then(Value::as_u64), pair.get(1).and_then(Value::as_u64)) else {
        return Err("a text element id is not two numbers".to_owned());
    };
    Ok(ElementId { replica: ReplicaId(replica), counter })
}

fn ops_json(ops: &[TextOp]) -> Value {
    Value::Array(
        ops.iter()
            .map(|op| match op {
                TextOp::Insert { id, after, text } => json!({
                    "insert": { "id": element_json(*id), "after": after.map(element_json), "text": text.to_string() }
                }),
                TextOp::Delete { id } => json!({ "delete": element_json(*id) }),
            })
            .collect(),
    )
}

fn ops_of(value: &Value) -> Result<Vec<TextOp>, String> {
    let list = value.as_array().ok_or_else(|| "the text op log is not a list".to_owned())?;
    list.iter()
        .map(|op| {
            if let Some(insert) = op.get("insert") {
                let id = element_of(insert.get("id").ok_or_else(|| "an insert has no id".to_owned())?)?;
                let after = match insert.get("after") {
                    Some(Value::Null) | None => None,
                    Some(value) => Some(element_of(value)?),
                };
                let raw = insert.get("text").and_then(Value::as_str).ok_or_else(|| "an insert has no text".to_owned())?;
                let mut chars = raw.chars();
                let text = chars.next().ok_or_else(|| "an insert is empty".to_owned())?;
                if chars.next().is_some() {
                    return Err("an insert is not one scalar".to_owned());
                }
                Ok(TextOp::Insert { id, after, text })
            } else if let Some(delete) = op.get("delete") {
                Ok(TextOp::Delete { id: element_of(delete)? })
            } else {
                Err("a text op is neither an insert nor a delete".to_owned())
            }
        })
        .collect()
}

fn edit_json(edit: &Option<TextEdit>) -> Value {
    match edit {
        Some(edit) => json!({ "base": edit.base, "ops": ops_json(&edit.ops) }),
        None => Value::Null,
    }
}

fn edit_of(value: Option<&Value>) -> Result<Option<TextEdit>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let base = value.get("base").and_then(Value::as_str).ok_or_else(|| "the text edit has no base".to_owned())?.to_owned();
    let ops = ops_of(value.get("ops").ok_or_else(|| "the text edit has no op log".to_owned())?)?;
    Ok(Some(TextEdit { base, ops }))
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
            StructuralDelta::Text { layer, before, after, edit } => {
                doc.layers.push(layer_with_content(*layer, "text-before", &LayerContent::Text((**before).clone())));
                doc.layers.push(layer_with_content(*layer, "text-after", &LayerContent::Text((**after).clone())));
                json!({ "kind": "text", "layer": layer.0, "before": 0, "after": 1, "edit": edit_json(edit) })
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
            "text" => {
                let (Some(before), Some(after)) = (before, after) else {
                    return Err("the text step needs both layers".to_owned());
                };
                let (LayerContent::Text(before), LayerContent::Text(after)) = (&before.content, &after.content) else {
                    return Err("the text step layers are not text layers".to_owned());
                };
                let edit = edit_of(meta.get("edit"))?;
                Ok(StructuralDelta::Text { layer, before: Box::new(before.clone()), after: Box::new(after.clone()), edit })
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
