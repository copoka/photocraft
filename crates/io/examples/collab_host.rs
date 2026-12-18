//! The cabinet host with the production commit sink: a real WebSocket room whose owner commit
//! writes the relay's authoritative document as a file the cabinet can store.
//!
//! ```sh
//! cargo run -p photocraft-io --example collab_host -- --format psd --out room-commit.psd
//! ```
//!
//! Prints `listening ws://ADDR/session` once the listener is bound, then answers stdin:
//!
//! * `verify` — prints `head=N` and the file size of the last commit (if any);
//! * `commit` — joins as the owner, commits through [`photocraft_io::collab_commit`], drains the
//!   file into the `--store` directory (when given) and writes the bytes to `--out`;
//! * `verify` also prints the version and size the store kept, so a restart that found the last
//!   commit is visible before anything commits again;
//! * `stop` — shuts the host down.
//!
//! The pages dial `ws://ADDR/session?peer=alice`. This is the same listener as the browser
//! conformance host; the difference is the commit point: the relay carries the production sink
//! instead of answering `Unsupported`, and the cabinet's store keeps the file across restarts.

use std::io::{BufRead, Write};

use photocraft_collab_adapter::{RelayHost, Role, Session};
use photocraft_color::{ColorMode, SampleType};
use photocraft_doc::{Document, Layer};
use photocraft_geom::Size;
use photocraft_io::collab_cabinet::CommitStore;
use photocraft_io::collab_codec::codec_factory;
use photocraft_io::collab_commit::{CommitFile, CommitFormat, relay_with_commit};

fn base() -> Document {
    let mut doc = Document::new("cabinet-host", Size::new(600, 600), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
    doc
}

fn main() {
    let mut format = CommitFormat::Pcraft;
    let mut out = "commit.pcraft".to_owned();
    let mut addr = "127.0.0.1:0".to_owned();
    let mut store: Option<CommitStore> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--psd" => {
                format = CommitFormat::Psd;
                out = "commit.psd".to_owned();
            }
            "--pcraft" => format = CommitFormat::Pcraft,
            "--out" => match args.next() {
                Some(path) => out = path,
                None => {
                    eprintln!("--out needs a path");
                    std::process::exit(2);
                }
            },
            "--store" => match args.next() {
                Some(path) => match CommitStore::open(&path) {
                    Ok(opened) => store = Some(opened),
                    Err(error) => {
                        eprintln!("the store did not open: {error}");
                        std::process::exit(1);
                    }
                },
                None => {
                    eprintln!("--store needs a directory");
                    std::process::exit(2);
                }
            },
            "--addr" => match args.next() {
                Some(value) => addr = value,
                None => {
                    eprintln!("--addr needs an address");
                    std::process::exit(2);
                }
            },
            other => {
                eprintln!("unknown argument {other:?}; use --psd/--pcraft, --out PATH, --store DIR, --addr ADDR");
                std::process::exit(2);
            }
        }
    }

    let (relay, file) = relay_with_commit(base(), format);
    let host = match RelayHost::bind_with(relay.clone(), &addr, codec_factory()) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("the host did not bind: {error}");
            std::process::exit(1);
        }
    };
    println!("listening ws://{}/session", host.addr());
    if let Some(store) = &store {
        // A restart finds the room's last commit where the previous process left it.
        match store.latest() {
            Ok(Some(commit)) => println!("stored version={} bytes={} digest={}", commit.version, commit.bytes.len(), commit.digest),
            Ok(None) => println!("store empty: {}", store.dir().display()),
            Err(error) => println!("store refused: {error}"),
        }
    }
    let _ = std::io::stdout().flush();

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        match line.trim() {
            "verify" => {
                println!("head={} pending={}", relay.head(), pending(&file));
                let _ = std::io::stdout().flush();
            }
            "commit" => match commit(&relay, &file) {
                Ok((version, bytes)) => {
                    if let Some(store) = &store {
                        // The cabinet keeps the file the sink produced; a restart serves this one.
                        match store.store(format, version, &bytes) {
                            Ok(commit) => println!("stored version={} bytes={}", commit.version, commit.bytes.len()),
                            Err(error) => eprintln!("the commit did not reach the cabinet's store: {error}"),
                        }
                    }
                    match std::fs::write(&out, &bytes) {
                        Ok(()) => println!("committed version={version} bytes={} file={out}", bytes.len()),
                        Err(error) => eprintln!("the commit did not reach the cabinet's storage: {error}"),
                    }
                }
                Err(error) => eprintln!("the room did not commit: {error}"),
            },
            "stop" => break,
            other if !other.is_empty() => eprintln!("unknown command {other:?}"),
            _ => {}
        }
    }
    // `host` drops here and stops its accept thread.
}

fn pending(file: &CommitFile) -> bool {
    file.is_pending().unwrap_or(false)
}

/// The owner's commit, through the same seam the cabinet calls.
fn commit(relay: &photocraft_collab_adapter::MockRelay, file: &CommitFile) -> Result<(u64, Vec<u8>), String> {
    let mut owner = relay.connect("cabinet");
    owner.join(Role::Owner, None).map_err(|refusal| refusal.to_string())?;
    let receipt = owner.commit().map_err(|refusal| refusal.to_string())?;
    let bytes = file.take()?.ok_or_else(|| "the sink wrote no file".to_owned())?;
    Ok((receipt.version, bytes))
}
