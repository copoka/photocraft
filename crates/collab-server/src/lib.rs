#![cfg(not(target_arch = "wasm32"))]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

//! The cabinet-side listener of one PhotoCraft live room.
//!
//! RFC-0020's mechanism B puts the authority in the server: the relay sequences the operations,
//! every replica applies what it sequenced, and a commit serialises the relay's own document.
//! [`photocraft_collab_adapter::ws::RelayService`] is the server half of one connection, and
//! [`photocraft_collab_adapter::ws::RelayHost`] put it on a socket for the conformance cases. What
//! a deployment still needs in front of that socket is here:
//!
//! * a **ticket door** — the cabinet's signed identity (`peer.role.expiry.mac`, the format
//!   [`photocraft_io::collab_cabinet::CabinetKey`] issues and `TlsFront` verifies) is checked
//!   before the WebSocket upgrade, so a connection without it never becomes a relay peer;
//! * **health and metrics before the upgrade** — `/healthz` and `/metrics` answer plain HTTP
//!   without a ticket, so a load balancer can probe the room without a secret;
//! * **limits** — a bounded number of connections and a bounded frame size, both refused with a
//!   status instead of an allocation.
//!
//! The wire does not change: frames are [`photocraft_collab_adapter::wire::ClientMsg`] and
//! [`photocraft_collab_adapter::wire::ServerMsg`] exactly as the adapter encodes them, and the
//! server keeps no copy of the document other than the relay's authoritative one. Nothing is
//! logged: no document bytes, no ticket, no peer name.

pub mod door;
mod server;

pub use server::{Config, Limits, Metrics, Server, ServerError, unix_now};
