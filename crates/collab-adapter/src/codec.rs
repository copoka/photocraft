//! The document codec seam: the two payloads the tile envelope cannot carry by itself.
//!
//! An operation is usually pixels: a [`crate::delta::TileDelta`] and a
//! [`crate::props::PropertyDelta`] fit the wire without copying a document. Two payloads do not:
//!
//! * a [`crate::structure::StructuralDelta`] names a whole layer, a mask, a smart object or a
//!   content kind — values from [`photocraft_doc`], not tiny scalars;
//! * a join from the relay's document (`since = None`, or a resync after compaction) carries the
//!   authoritative [`Document`].
//!
//! The `.pcraft` encoder is `photocraft-format` (L3), one layer above this crate (L2). The same
//! split [`crate::commit`] and [`crate::snapshot`] use applies here: the adapter states the
//! contract, and the server supplies the implementation where the format crate lives. The codec
//! is not a wire format — it is the host's encoder, and the wire only base64-wraps its bytes.
//!
//! [`NoCodec`] is the default. A wire built without a codec still refuses a structural delta and a
//! join from a document with [`crate::wire::WireError::Unsupported`], exactly as before the seam
//! existed: half of a change must never be applied silently. Supplying a codec turns both
//! payloads on without changing the tile frame or the document half.

use photocraft_doc::Document;

use crate::structure::StructuralDelta;

/// Host-supplied encoding for the two document payloads a live session can carry.
///
/// Implementations are `Send` because a [`crate::wire::WireSession`] and a
/// [`crate::ws::RelayService`] are moved to a socket's thread. A codec may be stateful (a staging
/// buffer, a scratch archive); the wire calls it once per payload, in order.
pub trait DocumentCodec: Send {
    /// Serialise an authoritative document (a join or a resync).
    fn encode_document(&mut self, doc: &Document) -> Result<Vec<u8>, String>;

    /// Rebuild a document encoded by [`Self::encode_document`].
    fn decode_document(&mut self, bytes: &[u8]) -> Result<Document, String>;

    /// Serialise one structural step. The bytes are opaque to the adapter.
    fn encode_structure(&mut self, delta: &StructuralDelta) -> Result<Vec<u8>, String>;

    /// Rebuild a structural step encoded by [`Self::encode_structure`].
    fn decode_structure(&mut self, bytes: &[u8]) -> Result<StructuralDelta, String>;

    /// Whether this codec can carry a document. The relay asks before it joins a peer that has
    /// not asked for a version, so a refusal does not burn a replica number or record a role.
    fn carries_documents(&self) -> bool {
        true
    }
}

/// The codec of a wire that carries tiles and fields only.
///
/// Every document payload is refused with a message that names the missing codec. This is the
/// default of [`crate::wire::WireSession`] and [`crate::ws::RelayService`], so a deployment that
/// has not installed `photocraft-format` on the server keeps the earlier boundary rather than
/// silently dropping a layer or a document.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCodec;

impl DocumentCodec for NoCodec {
    fn encode_document(&mut self, _doc: &Document) -> Result<Vec<u8>, String> {
        Err(no_codec())
    }

    fn decode_document(&mut self, _bytes: &[u8]) -> Result<Document, String> {
        Err(no_codec())
    }

    fn encode_structure(&mut self, _delta: &StructuralDelta) -> Result<Vec<u8>, String> {
        Err(no_codec())
    }

    fn decode_structure(&mut self, _bytes: &[u8]) -> Result<StructuralDelta, String> {
        Err(no_codec())
    }

    fn carries_documents(&self) -> bool {
        false
    }
}

fn no_codec() -> String {
    "this wire has no document codec; supply one where photocraft-format is available".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::LayerIdIssuer;
    use crate::structure::StructuralDelta;
    use photocraft_color::{ColorMode, SampleType};
    use photocraft_doc::Layer;
    use photocraft_geom::Size;

    #[test]
    fn the_default_codec_refuses_both_document_payloads() {
        let mut codec = NoCodec;
        let doc = Document::new("doc", Size::new(8, 8), ColorMode::Rgb, SampleType::U8);
        assert!(!codec.carries_documents());
        assert!(codec.encode_document(&doc).is_err());
        assert!(codec.decode_document(&[]).is_err());
        let mut issuer = LayerIdIssuer::for_replica(1);
        let mut layer = Layer::raster("Fresh", doc.pixel_format());
        layer.id = issuer.allocate().expect("the slice has room");
        let delta = StructuralDelta::Create { layer: Box::new(layer), parent: None, above: None };
        assert!(codec.encode_structure(&delta).is_err());
        assert!(codec.decode_structure(&[]).is_err());
    }
}
