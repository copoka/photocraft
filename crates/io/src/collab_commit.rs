//! The cabinet host's commit point: production [`CommitSink`]s for a live room.
//!
//! The adapter (L2) declares the commit seam and serialises nothing: the relay hands the sink
//! the authoritative [`Document`] and the version it holds, and the layer that owns the writer
//! produces the file the cabinet stores (TASK §7, `INTEGRATION.md` «Открытие и сохранение»).
//! This module is that layer: `.pcraft` through `photocraft-format` and PSD through this crate's
//! own writer, the same code a single-user save uses. A commit is the one place the whole
//! document travels; the bytes are the file, never a wire envelope.
//!
//! The sink keeps the file beside the receipt because the cabinet stores the bytes: the host
//! installs the sink on the relay, asks for a commit as the owner, and takes the file out of the
//! [`CommitFile`] handle it kept. The adapter's contract does not change — these are ordinary
//! [`CommitSink`] implementations.

use std::sync::{Arc, Mutex};

use photocraft_collab_adapter::{CommitReceipt, CommitSink, MockRelay};
use photocraft_doc::Document;

/// The file a commit produced, shared between the host and the sink it installed.
///
/// The sink writes the bytes here and the host takes them for the cabinet's storage. A second
/// commit before the host takes the first replaces the file: the latest committed version is the
/// one the cabinet stores.
#[derive(Clone, Debug, Default)]
pub struct CommitFile {
    saved: Arc<Mutex<Option<Vec<u8>>>>,
}

impl CommitFile {
    /// An empty handle, to be given to a sink.
    pub fn new() -> CommitFile {
        CommitFile::default()
    }

    /// Take the committed file, leaving the handle empty for the next commit.
    pub fn take(&self) -> Result<Option<Vec<u8>>, String> {
        let mut saved = self.saved.lock().map_err(|_| "the commit sink was poisoned".to_owned())?;
        Ok(saved.take())
    }

    /// Whether a commit is waiting to be stored.
    pub fn is_pending(&self) -> Result<bool, String> {
        self.saved.lock().map(|saved| saved.is_some()).map_err(|_| "the commit sink was poisoned".to_owned())
    }

    fn put(&self, bytes: Vec<u8>) -> Result<(), String> {
        *self.saved.lock().map_err(|_| "the commit sink was poisoned".to_owned())? = Some(bytes);
        Ok(())
    }
}

/// Which file a room's commit writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitFormat {
    /// The native `.pcraft` image.
    Pcraft,
    /// Photoshop's PSD, for a room opened from one (`TASK` §7).
    Psd,
}

/// A [`CommitSink`] that writes the relay's document as `.pcraft`.
#[derive(Clone, Debug, Default)]
pub struct PcraftCommitSink {
    file: CommitFile,
}

impl PcraftCommitSink {
    /// A sink whose file is ready to be taken after a commit.
    pub fn new() -> PcraftCommitSink {
        PcraftCommitSink::default()
    }

    /// The handle the host takes the committed bytes from.
    pub fn file(&self) -> CommitFile {
        self.file.clone()
    }
}

impl CommitSink for PcraftCommitSink {
    fn commit(&mut self, doc: &Document, version: u64) -> Result<CommitReceipt, String> {
        let bytes = photocraft_format::save_to_bytes(doc, &photocraft_format::SaveOptions::default()).map_err(|error| error.to_string())?;
        let size = bytes.len() as u64;
        self.file.put(bytes)?;
        Ok(CommitReceipt { version, bytes: size })
    }
}

/// A [`CommitSink`] that writes the relay's document as PSD through this crate's writer.
#[derive(Clone, Debug)]
pub struct PsdCommitSink {
    file: CommitFile,
    name: String,
}

impl PsdCommitSink {
    /// A sink that writes `commit.psd`.
    pub fn new() -> PsdCommitSink {
        PsdCommitSink::default()
    }

    /// A sink that writes a file with the cabinet's name (the exporter detects the format from it).
    pub fn with_name(name: impl Into<String>) -> PsdCommitSink {
        PsdCommitSink { file: CommitFile::new(), name: name.into() }
    }

    /// The handle the host takes the committed bytes from.
    pub fn file(&self) -> CommitFile {
        self.file.clone()
    }
}

impl Default for PsdCommitSink {
    fn default() -> PsdCommitSink {
        PsdCommitSink { file: CommitFile::new(), name: "commit.psd".to_owned() }
    }
}

impl CommitSink for PsdCommitSink {
    fn commit(&mut self, doc: &Document, version: u64) -> Result<CommitReceipt, String> {
        let out = crate::export(doc, &self.name, &crate::ExportOptions::default()).map_err(|error| error.to_string())?;
        let size = out.bytes.len() as u64;
        self.file.put(out.bytes)?;
        Ok(CommitReceipt { version, bytes: size })
    }
}

/// The cabinet host's commit point: a room whose commit callback is the production sink.
///
/// The relay serves the room as usual; the returned [`CommitFile`] is where the host takes the
/// file after the owner's commit. This is the wiring a cabinet host installs instead of a relay
/// without a sink (whose commit answers `Unsupported`).
pub fn relay_with_commit(doc: Document, format: CommitFormat) -> (MockRelay, CommitFile) {
    match format {
        CommitFormat::Pcraft => {
            let sink = PcraftCommitSink::new();
            let file = sink.file();
            (MockRelay::with_commit(doc, Box::new(sink)), file)
        }
        CommitFormat::Psd => {
            let sink = PsdCommitSink::new();
            let file = sink.file();
            (MockRelay::with_commit(doc, Box::new(sink)), file)
        }
    }
}
