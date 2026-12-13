//! A live room for the browser acceptance harness: a real WebSocket relay that carries the
//! production document codec, plus a Native decoder so the harness can read what each replica
//! actually holds.
//!
//! ```sh
//! cargo run -p photocraft-io --example collab_e2e_room -- --doc /tmp/room.pcraft
//! ```
//!
//! Prints `ws=ws://ADDR/session` once bound, then answers stdin one line at a time:
//!
//! * `dump` — the relay's authoritative document and version as JSON on one line;
//! * `decode <hex>` — a `.pcraft` image (the bytes a browser committed) as JSON on one line;
//! * `stop` — shut down.
//!
//! The relay is the same [`RelayHost`] the conformance cases use, but with
//! [`FormatCodec`](photocraft_io::collab_codec::FormatCodec) installed, so a text edit (a
//! `StructuralDelta::Text`) and a join from the relay's document travel exactly as they do behind
//! the cabinet's `TlsFront`. The base document written to `--doc` is what the harness opens in the
//! page; its ids are small, so `.pcraft` keeps them and both replicas address the same layers.

use std::io::{BufRead, Write};
use std::sync::Arc;

use photocraft_collab_adapter::{DocumentCodec, MockRelay, RelayHost};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, TextLayer};
use photocraft_geom::{Affine, Size};
use photocraft_io::collab_codec::FormatCodec;
use serde_json::{Value, json};

fn base() -> Document {
    // Large enough that a click anywhere near the middle of the window lands on the document.
    let mut doc = Document::new("room", Size::new(1200, 800), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
    let text =
        TextLayer { text: "abc".to_owned(), font_family: "Inter".to_owned(), size_pt: 48.0, transform: Affine::translate(40.0, 80.0), ..Default::default() };
    doc.layers.push(Layer::new("Caption", LayerContent::Text(text)));
    doc
}

/// A document as JSON: the version and, per layer, its name and (for text) its string.
fn describe(doc: &Document, version: u64) -> Value {
    let layers: Vec<Value> = doc
        .walk()
        .into_iter()
        .map(|(_, _, layer)| {
            let text = match &layer.content {
                LayerContent::Text(text) => Some(text.text.clone()),
                _ => None,
            };
            json!({ "name": layer.name, "text": text })
        })
        .collect();
    json!({ "version": version, "layers": layers })
}

fn main() {
    let mut addr = "127.0.0.1:0".to_owned();
    let mut doc_path = "room.pcraft".to_owned();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => match args.next() {
                Some(value) => addr = value,
                None => {
                    eprintln!("--addr needs an address");
                    std::process::exit(2);
                }
            },
            "--doc" => match args.next() {
                Some(value) => doc_path = value,
                None => {
                    eprintln!("--doc needs a path");
                    std::process::exit(2);
                }
            },
            other => {
                eprintln!("unknown argument {other:?}; use --doc PATH, --addr ADDR");
                std::process::exit(2);
            }
        }
    }

    let doc = base();
    match photocraft_format::save_to_bytes(&doc, &photocraft_format::SaveOptions::default()) {
        Ok(bytes) => match std::fs::write(&doc_path, &bytes) {
            Ok(()) => {}
            Err(error) => {
                eprintln!("could not write {doc_path}: {error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            eprintln!("could not encode the base document: {error}");
            std::process::exit(1);
        }
    }

    let relay = MockRelay::new(doc);
    let codec: Arc<dyn Fn() -> Box<dyn DocumentCodec> + Send + Sync> = Arc::new(|| Box::new(FormatCodec));
    let host = match RelayHost::bind_with(relay.clone(), &addr, codec) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("the relay did not bind: {error}");
            std::process::exit(1);
        }
    };
    println!("ws=ws://{}/session", host.addr());
    let _ = std::io::stdout().flush();

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let mut parts = line.trim().splitn(2, ' ');
        match parts.next().unwrap_or("") {
            "dump" => {
                let document = relay.document();
                let value = match &document {
                    Some(doc) => describe(doc, relay.head()),
                    None => json!({ "version": relay.head(), "layers": [] }),
                };
                println!("{value}");
                let _ = std::io::stdout().flush();
            }
            "decode" => {
                let Some(hex) = parts.next() else {
                    println!("{}", json!({ "error": "no bytes" }));
                    let _ = std::io::stdout().flush();
                    continue;
                };
                let value = match decode_hex(hex).and_then(|bytes| photocraft_format::load_from_bytes(&bytes).map_err(|error| error.to_string())) {
                    Ok(doc) => describe(&doc, relay.head()),
                    Err(error) => json!({ "error": error }),
                };
                println!("{value}");
                let _ = std::io::stdout().flush();
            }
            "stop" => break,
            other if !other.is_empty() => {
                println!("{}", json!({ "error": format!("unknown command {other:?}") }));
                let _ = std::io::stdout().flush();
            }
            _ => {}
        }
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("odd hex length".to_owned());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = hex_digit(pair[0])?;
        let lo = hex_digit(pair[1])?;
        out.push(hi << 4 | lo);
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(format!("not a hex digit: {}", byte as char)),
    }
}
