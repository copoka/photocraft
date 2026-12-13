//! The transport envelope: the messages a socket carries and the payload codec for them.
//!
//! The seam ([`crate::seam::Session`]) says what a live session must do; its payload is the
//! adapter's own [`ChangeSet`], not a command (ADR-0001). This module is the first wire that
//! carries that payload between two processes without the document half changing:
//!
//! * A request names its kind and carries a client-chosen `id`; the answer carries the same id,
//!   so one socket can be driven synchronously (native) or from a frame loop (wasm) without
//!   guessing which answer belongs to which request.
//! * Tile deltas keep the [`crate::frame`] codec: the tiles of one operation are zstd frames,
//!   bounded by [`crate::frame::DEFAULT_FRAME_LIMIT`], and base64 is the text-safe wrapper around
//!   those bytes. A brush stroke stays a tile frame, not a document.
//! * Layer fields ([`crate::props::PropertyDelta`]) travel as JSON next to the tile frames.
//! * The wire decodes no more than [`MAX_WIRE_TEXT`] before parsing, so a declared length cannot
//!   make the receiver allocate without bound.
//!
//! Two surfaces need a document encoder: a structural delta carries a whole
//! [`photocraft_doc::Layer`] (a `Create`), and a join from a compacted relay carries a
//! [`photocraft_doc::Document`]. The wire declares the seam ([`crate::codec::DocumentCodec`]) and
//! base64-wraps whatever bytes the host's encoder produces. A wire built with [`NoCodec`] — the
//! default of [`crate::ws::WireSession`] and [`crate::ws::RelayService`] — refuses both with
//! [`WireError::Unsupported`] instead of dropping half a change. [`WireChanges::from_change_set`]
//! and [`joined`] keep that default boundary; the `_with` variants take the host's codec.
//!
//! A commit is the one request whose whole answer is a receipt: the relay serialises its own
//! authoritative document through the [`crate::commit::CommitSink`] it was opened with, so no
//! document bytes travel. [`ClientMsg::Commit`] carries only the correlation id and
//! [`ServerMsg::Committed`] carries the version and the size the sink wrote. A relay without a
//! sink answers [`WireError::Unsupported`]-shaped [`ServerMsg::Refused`], which the owner's
//! replica turns into its local codec path.
//!
//! The types are public so the server and the browser glue in the layers above can name the
//! message they forward; they never see a [`ChangeSet`] assembled by somebody else.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::codec::{DocumentCodec, NoCodec};
use crate::commit::CommitReceipt;
use crate::delta::{ChangeSet, SurfaceAddr};
use crate::frame;
use crate::presence::PresenceEntry;
use crate::props::PropertyDelta;
use crate::seam::{Accepted, Delivery, Edit, Intent, Join, Peer, Presence, Refusal, RefusalCode, Role};

/// The largest text frame the codec accepts, before and after JSON parsing.
///
/// A tile frame is capped at [`crate::frame::DEFAULT_FRAME_LIMIT`] (512 KiB) and base64 adds a
/// third; one operation fits well below this. The cap stops a peer that declares a huge frame
/// from making the other side allocate it.
pub const MAX_WIRE_TEXT: usize = 16 * 1024 * 1024;

/// Why a wire message could not be encoded or decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The encoded text is over [`MAX_WIRE_TEXT`].
    TooLarge { len: usize, limit: usize },
    /// The JSON envelope is malformed.
    Json(String),
    /// A base64 tile frame is malformed.
    Base64,
    /// A tile frame did not decode (the [`crate::frame`] codec refused it).
    Frame(String),
    /// The value needs a codec this wire does not carry.
    Unsupported(String),
    /// The host's document codec refused an encode or a decode.
    Codec(String),
    /// The socket failed.
    Io(String),
    /// The peer spoke something this endpoint does not understand.
    Protocol(String),
    /// No frame is available yet (the browser's frame loop has not run).
    WouldBlock,
    /// The other end closed the link.
    Closed,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { len, limit } => write!(f, "wire frame is {len} bytes; the limit is {limit}"),
            Self::Json(detail) => write!(f, "malformed wire JSON: {detail}"),
            Self::Base64 => write!(f, "malformed base64 tile frame"),
            Self::Frame(detail) => write!(f, "tile frame refused: {detail}"),
            Self::Unsupported(detail) => write!(f, "this wire does not carry: {detail}"),
            Self::Codec(detail) => write!(f, "document codec: {detail}"),
            Self::Io(detail) => write!(f, "socket I/O: {detail}"),
            Self::Protocol(detail) => write!(f, "protocol: {detail}"),
            Self::WouldBlock => write!(f, "no frame arrived yet"),
            Self::Closed => write!(f, "the other end closed the link"),
        }
    }
}

impl std::error::Error for WireError {}

/// One operation as it travels: the label, what it means to the author, and the tile/field half.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireEdit {
    pub label: String,
    pub intent: Intent,
    pub changes: WireChanges,
}

impl WireEdit {
    /// Encode an engine edit without a document codec. Fails on a structural delta.
    pub fn from_edit(edit: &Edit) -> Result<WireEdit, WireError> {
        Ok(WireEdit { label: edit.label.clone(), intent: edit.intent, changes: WireChanges::from_change_set(&edit.changes)? })
    }

    /// Encode an engine edit, including structural steps through `codec`.
    pub fn from_edit_with(edit: &Edit, codec: &mut dyn DocumentCodec) -> Result<WireEdit, WireError> {
        Ok(WireEdit { label: edit.label.clone(), intent: edit.intent, changes: WireChanges::from_change_set_with(&edit.changes, codec)? })
    }

    /// Rebuild the seam's edit without a document codec. A structural step is refused.
    pub fn into_edit(self) -> Result<Edit, WireError> {
        if !self.changes.structure.is_empty() {
            return Err(WireError::Unsupported("structural deltas need a document codec".to_owned()));
        }
        self.into_edit_with(&mut NoCodec)
    }

    /// Rebuild the seam's edit, decoding structural steps through `codec`.
    pub fn into_edit_with(self, codec: &mut dyn DocumentCodec) -> Result<Edit, WireError> {
        Ok(Edit { label: self.label, intent: self.intent, changes: self.changes.into_change_set_with(codec)? })
    }
}

/// The pixel and field half of a [`ChangeSet`], in a form that fits on this wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WireChanges {
    /// One base64 [`crate::frame`] per group of tiles.
    pub tiles: Vec<String>,
    /// Surfaces whose format or default changed (still refused by `apply`; carried for the day it
    /// is not).
    pub resets: Vec<SurfaceAddr>,
    /// One base64 [`crate::codec::DocumentCodec`] payload per structural step.
    #[serde(default)]
    pub structure: Vec<String>,
    /// Layer fields and sibling order.
    pub properties: Vec<PropertyDelta>,
}

impl WireChanges {
    /// Turn an engine change set into the wire form without a document codec.
    ///
    /// A structural delta is refused rather than dropped: applying a set with its structure
    /// silently missing would make the replicas diverge.
    pub fn from_change_set(set: &ChangeSet) -> Result<WireChanges, WireError> {
        if !set.structure.is_empty() {
            return Err(WireError::Unsupported("structural deltas need a document codec".to_owned()));
        }
        Self::from_change_set_with(set, &mut NoCodec)
    }

    /// Turn an engine change set into the wire form, encoding structural steps through `codec`.
    ///
    /// A codec that refuses one step refuses the whole set before any tile is written.
    pub fn from_change_set_with(set: &ChangeSet, codec: &mut dyn DocumentCodec) -> Result<WireChanges, WireError> {
        let mut structure = Vec::with_capacity(set.structure.len());
        for delta in &set.structure {
            let bytes = codec.encode_structure(delta).map_err(WireError::Codec)?;
            structure.push(b64_encode(&bytes));
        }
        let frames = frame::encode_batch(&set.tiles, frame::DEFAULT_FRAME_LIMIT).map_err(frame_error)?;
        Ok(WireChanges {
            tiles: frames.iter().map(|frame| b64_encode(frame)).collect(),
            resets: set.resets.clone(),
            structure,
            properties: set.properties.clone(),
        })
    }

    /// Rebuild the engine change set without a document codec. A structural step is refused.
    pub fn into_change_set(self) -> Result<ChangeSet, WireError> {
        if !self.structure.is_empty() {
            return Err(WireError::Unsupported("structural deltas need a document codec".to_owned()));
        }
        self.into_change_set_with(&mut NoCodec)
    }

    /// Rebuild the engine change set, decoding structural steps through `codec`.
    pub fn into_change_set_with(self, codec: &mut dyn DocumentCodec) -> Result<ChangeSet, WireError> {
        let mut tiles = Vec::new();
        for text in &self.tiles {
            let bytes = b64_decode(text)?;
            tiles.extend(frame::decode(&bytes, frame::DEFAULT_DECODED_LIMIT).map_err(frame_error)?);
        }
        let mut structure = Vec::with_capacity(self.structure.len());
        for text in &self.structure {
            let bytes = b64_decode(text)?;
            structure.push(codec.decode_structure(&bytes).map_err(WireError::Codec)?);
        }
        Ok(ChangeSet { tiles, resets: self.resets, structure, properties: self.properties })
    }

    /// Whether the payload changes nothing.
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty() && self.resets.is_empty() && self.structure.is_empty() && self.properties.is_empty()
    }
}

/// One sequenced operation as it travels to a replica.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireDelivery {
    pub version: u64,
    pub author: String,
    pub edit: WireEdit,
}

impl WireDelivery {
    /// Encode a delivery the relay sequenced without a document codec.
    pub fn from_delivery(delivery: &Delivery) -> Result<WireDelivery, WireError> {
        Self::from_delivery_with(delivery, &mut NoCodec)
    }

    /// Encode a delivery the relay sequenced, through `codec`.
    pub fn from_delivery_with(delivery: &Delivery, codec: &mut dyn DocumentCodec) -> Result<WireDelivery, WireError> {
        Ok(WireDelivery { version: delivery.version, author: delivery.author.clone(), edit: WireEdit::from_edit_with(&delivery.edit, codec)? })
    }

    /// Rebuild the seam's delivery without a document codec.
    pub fn into_delivery(self) -> Result<Delivery, WireError> {
        self.into_delivery_with(&mut NoCodec)
    }

    /// Rebuild the seam's delivery, decoding structural steps through `codec`.
    pub fn into_delivery_with(self, codec: &mut dyn DocumentCodec) -> Result<Delivery, WireError> {
        Ok(Delivery { version: self.version, author: self.author, edit: self.edit.into_edit_with(codec)? })
    }
}

/// A request from a client to the relay. `id` correlates the answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Join {
        id: u64,
        role: Role,
        since: Option<u64>,
    },
    Submit {
        id: u64,
        base: u64,
        edit: WireEdit,
    },
    Receive {
        id: u64,
        since: u64,
    },
    PublishPresence {
        id: u64,
        at: Option<Presence>,
    },
    PresenceSince {
        id: u64,
        since: u64,
    },
    Peers {
        id: u64,
    },
    /// Ask the relay to serialise its authoritative document through its commit sink.
    Commit {
        id: u64,
    },
}

impl ClientMsg {
    /// The correlation id of this request.
    pub fn id(&self) -> u64 {
        match self {
            Self::Join { id, .. }
            | Self::Submit { id, .. }
            | Self::Receive { id, .. }
            | Self::PublishPresence { id, .. }
            | Self::PresenceSince { id, .. }
            | Self::Peers { id }
            | Self::Commit { id } => *id,
        }
    }
}

/// The relay's answer. The same `id` the request carried.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Joined {
        id: u64,
        version: u64,
        replica: u8,
        /// The role the relay holds for this peer. A deployment grants it from the cabinet's
        /// signed ticket, so the answer — not the request — is the authoritative role.
        role: Role,
        replay: Vec<WireDelivery>,
        peers: Vec<Peer>,
        /// Base64 document image from [`crate::codec::DocumentCodec`]; `None` on an incremental
        /// join that carries only the tail.
        #[serde(default)]
        document: Option<String>,
    },
    Accepted {
        id: u64,
        version: u64,
    },
    Deliveries {
        id: u64,
        deliveries: Vec<WireDelivery>,
    },
    PresenceFeed {
        id: u64,
        entries: Vec<PresenceEntry>,
    },
    Peers {
        id: u64,
        peers: Vec<Peer>,
    },
    /// The relay committed its authoritative document: the version it held and the size the
    /// sink wrote. The bytes stay on the server; only the receipt travels.
    Committed {
        id: u64,
        version: u64,
        bytes: u64,
    },
    Ok {
        id: u64,
    },
    Refused {
        id: u64,
        code: RefusalCode,
        detail: String,
    },
}

impl ServerMsg {
    /// The correlation id of this answer.
    pub fn id(&self) -> u64 {
        match self {
            Self::Joined { id, .. }
            | Self::Accepted { id, .. }
            | Self::Deliveries { id, .. }
            | Self::PresenceFeed { id, .. }
            | Self::Peers { id, .. }
            | Self::Committed { id, .. }
            | Self::Ok { id }
            | Self::Refused { id, .. } => *id,
        }
    }

    /// Turn a seam refusal into the wire's answer.
    pub fn refused(id: u64, refusal: Refusal) -> ServerMsg {
        ServerMsg::Refused { id, code: refusal.code, detail: refusal.detail }
    }

    /// Rebuild the seam refusal an answer names, if it is one.
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            Self::Refused { code, detail, .. } => Some(Refusal { code: *code, detail: detail.clone() }),
            _ => None,
        }
    }
}

/// Encode one message; refuses text over [`MAX_WIRE_TEXT`].
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, WireError> {
    let bytes = serde_json::to_vec(msg).map_err(|error| WireError::Json(error.to_string()))?;
    if bytes.len() > MAX_WIRE_TEXT {
        return Err(WireError::TooLarge { len: bytes.len(), limit: MAX_WIRE_TEXT });
    }
    Ok(bytes)
}

/// Decode one message; refuses text over [`MAX_WIRE_TEXT`] before parsing.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    if bytes.len() > MAX_WIRE_TEXT {
        return Err(WireError::TooLarge { len: bytes.len(), limit: MAX_WIRE_TEXT });
    }
    serde_json::from_slice(bytes).map_err(|error| WireError::Json(error.to_string()))
}

/// The server's answer to a join the wire cannot carry: it has no document encoding.
pub fn document_on_wire() -> WireError {
    WireError::Unsupported("a join from the relay's document needs a document codec; join with since = Some(version)".to_owned())
}

/// Build the wire's join answer without a document codec.
///
/// The relay's document is deliberately not copied: this wire only serves an incremental tail.
pub fn joined(id: u64, join: Join) -> Result<ServerMsg, WireError> {
    if join.document.is_some() {
        return Err(document_on_wire());
    }
    joined_with(id, join, &mut NoCodec)
}

/// Build the wire's join answer, encoding the relay's document through `codec`.
///
/// A join with a document carries no replay by the relay's contract (the document is the state at
/// `version`); a codec that refuses the document refuses the answer, and the relay's join already
/// succeeded, so a caller that wants to keep a refusal side-effect free asks
/// [`DocumentCodec::carries_documents`] first.
pub fn joined_with(id: u64, join: Join, codec: &mut dyn DocumentCodec) -> Result<ServerMsg, WireError> {
    let document = match &join.document {
        Some(doc) => Some(b64_encode(&codec.encode_document(doc).map_err(WireError::Codec)?)),
        None => None,
    };
    let mut replay = Vec::with_capacity(join.replay.len());
    for delivery in &join.replay {
        replay.push(WireDelivery::from_delivery_with(delivery, codec)?);
    }
    Ok(ServerMsg::Joined { id, version: join.version, replica: join.replica, role: join.role, replay, peers: join.peers, document })
}

/// Build the wire's answer to a submission.
pub fn accepted(id: u64, accepted: Accepted) -> ServerMsg {
    ServerMsg::Accepted { id, version: accepted.version }
}

/// Build the wire's answer to a commit: the relay's receipt, without the document bytes.
pub fn committed(id: u64, receipt: CommitReceipt) -> ServerMsg {
    ServerMsg::Committed { id, version: receipt.version, bytes: receipt.bytes }
}

fn frame_error(error: frame::FrameError) -> WireError {
    WireError::Frame(format!("{error:?}"))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding. Kept here so the wire and the native handshake use one table.
pub fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { B64[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Decode standard base64 with padding; refuses anything else rather than guessing.
pub fn b64_decode(text: &str) -> Result<Vec<u8>, WireError> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(WireError::Base64);
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        let mut pad = 0usize;
        let mut seen_pad = false;
        for &byte in chunk {
            if byte == b'=' {
                n <<= 6;
                pad += 1;
                seen_pad = true;
                continue;
            }
            if seen_pad {
                return Err(WireError::Base64);
            }
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(WireError::Base64),
            };
            n = (n << 6) | u32::from(value);
        }
        if pad > 2 {
            return Err(WireError::Base64);
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{WireError, b64_decode, b64_encode};

    #[test]
    fn base64_round_trips_every_padding_case() {
        for len in 0..32usize {
            let bytes: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37)).collect();
            let text = b64_encode(&bytes);
            assert_eq!(b64_decode(&text), Ok(bytes));
        }
    }

    #[test]
    fn base64_refuses_bad_alphabet_and_length() {
        assert_eq!(b64_decode("abc"), Err(WireError::Base64));
        assert_eq!(b64_decode("ab*c"), Err(WireError::Base64));
        assert_eq!(b64_decode("a==="), Err(WireError::Base64));
    }
}
