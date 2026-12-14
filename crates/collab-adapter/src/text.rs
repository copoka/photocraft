//! The shared `craft_live::Texts` path behind a text layer's string.
//!
//! RFC-0020 keeps text lock-free: a [`TextOp`] names characters causally, so a relay sequences it
//! without a scope lock and the engine merges concurrent operations in any order and on a repeat.
//! A PhotoCraft text layer is one addressable text: [`layer_text_id`] derives the contract id from
//! the layer id, so two replicas name the same string without a table.
//!
//! [`TextStore`] is one replica's end of the contract: the shared [`craft_crdt::CrdtTexts`] store
//! behind a document binding, serving the engine's opaque [`TextState`]. The characters live in
//! the shared [`craft_crdt::CrdtText`] engine, not in a second, app-local list: a repeated
//! operation id is a no-op and a tombstone names characters, so convergence is the shared
//! engine's property. A [`TextEdit`] is what a document diff produces: the base the author saw
//! plus the operation log that replaces it. It travels beside the structural delta (the local
//! `photocraft_io::collab_codec` still encodes it), and applying it re-renders the string through
//! the shared engine, which is also the conformance oracle for the codec.
//!
//! Seeding is deterministic on purpose. The opened document is the base every replica starts
//! from, so the first `N` characters receive ids `(replica 0, counter index)` on every replica.
//! An edit's inserted characters get an author slice derived from the edit's content and anchor at
//! the root, so a re-delivery produces the same ids and an operation whose base is unknown to the
//! receiver still lands instead of waiting for an anchor that never arrives.
//!
//! ## A persistent store, not a render per delta
//!
//! A session and a room keep one [`TextStore`] seeded from the authoritative document and fed by
//! the journal (`ensure_with`, `replace_with`). Applying a text delta then has two paths:
//!
//! * the replica's string is the delta's base (or its store already reads that base): the whole
//!   text is replaced through the store, dropping every live character the replica holds, so a
//!   replica that seeded its store differently still lands on the author's string;
//! * the replica holds a third string (two actors typed concurrently): the author's operation log
//!   is merged beside the local one, so both runs survive instead of refusing the delta.
//!
//! The shared engine merges the two runs in a deterministic order, which is what turns a third
//! concurrent string from a `PropertyConflict` into a convergence.

use std::collections::HashSet;

use craft_crdt::CrdtTexts;
use craft_live::{DocumentId, ElementId, ReplicaId, TextError, TextId, TextOp, TextState, Texts};
use photocraft_doc::{Document, LayerContent, LayerId};

/// The replica a seeded base belongs to. Relay-granted replicas start at 1, so an authored
/// character never collides with a seeded one.
pub const SEED_REPLICA: ReplicaId = ReplicaId(0);

/// The binding one session's or one room's store uses. The store is per session, so a constant is
/// enough and keeps the shared contract's document id out of the app's arguments.
pub const STORE_DOCUMENT: &str = "photocraft:collab";

/// The scratch document a [`TextEdit`] renders into when it only needs the engine's reading.
const SCRATCH_DOCUMENT: &str = "photocraft:text-edit";

/// The stable contract id of one layer's string.
pub fn layer_text_id(layer: LayerId) -> TextId {
    TextId::new(format!("photocraft:text-layer/{}", layer.0))
}

/// Read a layer id back from a text id. `None` for an id this adapter does not name.
pub fn parse_text_id(text: &TextId) -> Option<LayerId> {
    text.as_str().strip_prefix("photocraft:text-layer/")?.parse().ok().map(LayerId)
}

/// The deterministic seed of a base string: one insert per scalar, chained in order, ids
/// `(replica 0, index)`. Every replica seeds the same document string to the same ids.
pub fn seed_ops(base: &str) -> Vec<TextOp> {
    let mut ops = Vec::with_capacity(base.chars().count());
    let mut after = None;
    for (index, scalar) in base.chars().enumerate() {
        let id = ElementId { replica: SEED_REPLICA, counter: index as u64 };
        ops.push(TextOp::Insert { id, after, text: scalar });
        after = Some(id);
    }
    ops
}

/// One author's replacement of a base string, as the shared engine sees it.
///
/// The operation log tombstones exactly the seeded characters of [`Self::base`] and inserts the
/// new string as a root run. A concurrent run is a root run too, so both sort beside each other
/// instead of one disappearing behind a tombstone whose anchor the receiver never had; a
/// re-delivery of the same edit is a no-op because the author ids are derived from the edit itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    /// The string the author edited.
    pub base: String,
    /// The shared engine's operations: the seeded tombstones and the new characters.
    pub ops: Vec<TextOp>,
}

impl TextEdit {
    /// The edit that replaces `base` with `after`. An unchanged string has no operations.
    pub fn replace(base: &str, after: &str) -> TextEdit {
        if base == after {
            return TextEdit { base: base.to_owned(), ops: Vec::new() };
        }
        let author = author_replica(base, after);
        let chars: Vec<char> = after.chars().collect();
        let mut ops = seed_ops(base)
            .into_iter()
            .filter_map(|op| match op {
                TextOp::Insert { id, .. } => Some(TextOp::Delete { id }),
                TextOp::Delete { .. } => None,
            })
            .collect::<Vec<_>>();
        // The new run hangs from the root. A replica that never seeded this text (a compacted
        // join) has no anchor to wait for, and a concurrent run anchored at the root sorts beside
        // this one instead of disappearing behind a tombstone.
        let mut anchor = None;
        for (counter, scalar) in chars.into_iter().enumerate() {
            let id = ElementId { replica: author, counter: counter as u64 };
            ops.push(TextOp::Insert { id, after: anchor, text: scalar });
            anchor = Some(id);
        }
        TextEdit { base: base.to_owned(), ops }
    }

    /// Whether the edit changes nothing.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// The string the edit produces from its own base, through the shared engine.
    pub fn render(&self) -> Result<String, TextError> {
        self.render_onto(&self.base)
    }

    /// The string the edit produces when the replica's current text is `current`.
    ///
    /// The seeded ids are per index, so a replica that holds a different string still applies the
    /// tombstones and the insertion to the characters at those positions. Edits written over the
    /// same base are idempotent and order-independent in the shared engine. A session does not
    /// render an edit in isolation: it merges the log into its persistent [`TextStore`], which
    /// keeps a concurrent third string instead of refusing it.
    pub fn render_onto(&self, current: &str) -> Result<String, TextError> {
        let store = TextStore::new(SCRATCH_DOCUMENT);
        let text = TextId::new("photocraft:text-edit");
        store.ensure(&text)?;
        for op in seed_ops(current) {
            store.merge_op(&text, &op)?;
        }
        for op in &self.ops {
            store.merge_op(&text, op)?;
        }
        store.read(&text).ok_or(TextError::Unknown)
    }

    /// The operation log re-read as the contract's opaque state. A restarted replica rebuilds the
    /// engine from this and reaches the same string.
    pub fn state(&self) -> TextState {
        TextState::from_ops(seed_ops(&self.base).into_iter().chain(self.ops.iter().copied()))
    }
}

/// A content-derived author slice: stable across processes and re-deliveries, never the seed
/// replica. FNV-1a keeps the dependency list empty.
fn author_replica(base: &str, after: &str) -> ReplicaId {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in base.bytes().chain(std::iter::once(0xff)).chain(after.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ReplicaId(hash.max(1))
}

/// Every character id the state still renders: an insert minus its tombstone. The reading order
/// is the engine's, not this function's; the caller deletes them all, so the order does not matter.
fn live_ids(state: &TextState) -> Vec<ElementId> {
    let mut inserted = Vec::new();
    let mut deleted = HashSet::new();
    for op in state.ops() {
        match op {
            TextOp::Insert { id, .. } => inserted.push(id),
            TextOp::Delete { id } => {
                deleted.insert(id);
            }
        }
    }
    inserted.into_iter().filter(|id| !deleted.contains(id)).collect()
}

/// One replica's `Texts` boundary: the shared engine behind a document binding.
///
/// The store is bound to a single document, the way a joined replica is. An operation for another
/// document is refused `Unknown`, never filed under this one. The shared engine already merges a
/// repeated operation idempotently, so the store keeps no second de-duplication set.
pub struct TextStore {
    texts: CrdtTexts,
    document: DocumentId,
}

impl TextStore {
    /// A store for `document`, with no texts yet. A caller creates a text before applying to it.
    pub fn new(document: impl Into<DocumentId>) -> TextStore {
        TextStore { texts: CrdtTexts::new(), document: document.into() }
    }

    /// A store bound to [`STORE_DOCUMENT`] and seeded from every text layer of `doc`.
    ///
    /// A session calls this with the authoritative document it joined from: the seeded characters
    /// carry the same ids on every replica, so the author's deletion set names the characters the
    /// receivers actually hold.
    pub fn for_document(doc: &Document) -> TextStore {
        let store = TextStore::new(STORE_DOCUMENT);
        store.seed_document(doc);
        store
    }

    /// Seed a text for every text layer of `doc` the store does not know yet. An existing text is
    /// left as the journal built it.
    pub fn seed_document(&self, doc: &Document) {
        for (_, _, layer) in doc.walk() {
            if let LayerContent::Text(text) = &layer.content {
                let _ = self.ensure_with(&layer_text_id(layer.id), &text.text);
            }
        }
    }

    /// Re-seed a text whose reading differs from the authoritative string of `doc`.
    ///
    /// A resync adopts a document the store never followed to: the stale characters are dropped so
    /// they cannot render beside the authoritative ones. The next delta over that string replaces
    /// the whole reading on every replica, so the differing ids do not reach another replica.
    pub fn reset_document(&self, doc: &Document) {
        for (_, _, layer) in doc.walk() {
            let LayerContent::Text(text) = &layer.content else { continue };
            let id = layer_text_id(layer.id);
            match self.read(&id) {
                Some(read) if read == text.text => {}
                Some(_) => {
                    let _ = self.delete_all(&id);
                    let _ = self.apply_all(&id, &seed_ops(&text.text));
                }
                None => {
                    let _ = self.ensure_with(&id, &text.text);
                }
            }
        }
    }

    /// The document this replica is bound to.
    pub fn document(&self) -> &DocumentId {
        &self.document
    }

    /// Create `text` if it is absent and return its current state.
    pub fn ensure(&self, text: &TextId) -> Result<TextState, TextError> {
        self.texts.create(&self.document, text)
    }

    /// Create `text` seeded from `base` if the store has no operations for it yet, and return its
    /// state. Seeding is deterministic: every replica that reaches this base without prior state
    /// files the same characters under the same ids.
    pub fn ensure_with(&self, text: &TextId, base: &str) -> Result<TextState, TextError> {
        let state = self.ensure(text)?;
        if state.ops().count() == 0 { self.apply_all(text, &seed_ops(base)) } else { Ok(state) }
    }

    /// A copy of the state of `text`, if this replica has created it.
    pub fn snapshot(&self, text: &TextId) -> Option<TextState> {
        self.texts.state(&self.document, text).ok()
    }

    /// The reading of `text`, if this replica has created it.
    pub fn read(&self, text: &TextId) -> Option<String> {
        self.texts.text(&self.document, text).ok()
    }

    /// Merge one operation into a text that already exists.
    pub fn merge_op(&self, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        self.texts.apply(&self.document, text, op)
    }

    /// Merge every operation of an edit into an existing text.
    pub fn apply_all(&self, text: &TextId, ops: &[TextOp]) -> Result<TextState, TextError> {
        let mut state = self.ensure(text)?;
        for op in ops {
            state = self.texts.apply(&self.document, text, op)?;
        }
        Ok(state)
    }

    /// Tombstone every live character the store holds for `text`. A redelivery is free: a delete
    /// of an already deleted character is a no-op.
    pub fn delete_all(&self, text: &TextId) -> Result<(), TextError> {
        let Some(state) = self.snapshot(text) else {
            return Ok(());
        };
        for id in live_ids(&state) {
            self.merge_op(text, &TextOp::Delete { id })?;
        }
        Ok(())
    }

    /// Replace the whole reading of `text` with `after`, authored over `base`.
    ///
    /// The current characters are tombstoned and the new run is inserted with the ids
    /// [`TextEdit::replace`] derives from `(base, after)`, so every replica that reaches the same
    /// base inserts the same characters under the same ids and a re-delivery is free. Returns the
    /// reading afterwards.
    pub fn replace_with(&self, text: &TextId, base: &str, after: &str) -> Result<String, TextError> {
        self.ensure_with(text, base)?;
        self.delete_all(text)?;
        self.apply_all(text, &TextEdit::replace(base, after).ops)?;
        self.read(text).ok_or(TextError::Unknown)
    }

    fn bind(&self, document: &DocumentId) -> Result<(), TextError> {
        if document == &self.document { Ok(()) } else { Err(TextError::Unknown) }
    }
}

impl Texts for TextStore {
    fn create(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.bind(document)?;
        self.ensure(text)
    }

    fn apply(&self, document: &DocumentId, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        self.bind(document)?;
        self.merge_op(text, op)
    }

    fn state(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.bind(document)?;
        self.snapshot(text).ok_or(TextError::Unknown)
    }

    fn text(&self, document: &DocumentId, text: &TextId) -> Result<String, TextError> {
        self.bind(document)?;
        self.read(text).ok_or(TextError::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::{TextEdit, TextStore, layer_text_id, parse_text_id, seed_ops};
    use craft_live::{DocumentId, TextId, TextOp, Texts};
    use photocraft_doc::LayerId;

    #[test]
    fn a_layer_address_maps_to_one_stable_text_id() {
        let id = layer_text_id(LayerId(42));
        assert_eq!(id.as_str(), "photocraft:text-layer/42");
        assert_eq!(parse_text_id(&id), Some(LayerId(42)));
        assert_eq!(parse_text_id(&TextId::new("photocraft:layer/42")), None);
        assert_ne!(layer_text_id(LayerId(42)), layer_text_id(LayerId(43)));
    }

    #[test]
    fn an_edit_renders_through_the_shared_engine() {
        let edit = TextEdit::replace("abc", "Привет, мир");
        assert_eq!(edit.render().expect("the edit renders"), "Привет, мир");

        let same = TextEdit::replace("abc", "abc");
        assert!(same.is_empty());
        assert_eq!(same.render().expect("an empty edit renders its base"), "abc");
    }

    #[test]
    fn a_seeded_base_survives_a_replay_without_duplicates() {
        let base = seed_ops("hello");
        assert_eq!(base.len(), 5);
        let mut seen = std::collections::HashSet::new();
        for op in &base {
            let TextOp::Insert { id, .. } = op else { panic!("the seed is inserts only") };
            assert!(seen.insert(*id), "every seeded character has its own id");
        }
    }

    #[test]
    fn a_store_refuses_an_operation_for_another_document() {
        let store = TextStore::new(DocumentId::new("room"));
        let text = layer_text_id(LayerId(1));
        store.create(&DocumentId::new("room"), &text).expect("the text exists");
        assert!(
            store
                .apply(&DocumentId::new("other"), &text, &TextOp::Delete { id: craft_live::ElementId { replica: craft_live::ReplicaId(0), counter: 0 } })
                .is_err()
        );
        assert_eq!(store.read(&text).as_deref(), Some(""));
    }
}
