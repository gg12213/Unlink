//! Wire-level building blocks for the Unlink server.
//!
//! This crate is pure and I/O-free: it parses and builds byte buffers and never
//! touches sockets, clocks, files or logs. Everything here is deterministic and
//! unit-testable without a headset. Each module documents which protocol note
//! it follows and how well the behavior is verified.
//!
//! - [`transport`]: the 4-byte-word frame header and an incremental decoder.
//! - [`slice`]: the encrypted video slice envelope (topic 10, "SLICE0").
//! - [`control`]: the 16-byte prefix in front of pairing/control Cap'n Proto messages.
//! - [`pairing_code`]: the six-digit confirmation code math.

pub mod audio;
pub mod boundary;
pub mod builtin;
pub mod capnp;
pub mod control;
pub mod driver_link;
pub mod error;
pub mod haptics;
pub mod launch;
pub mod mdns;
pub mod media;
pub mod pairing;
pub mod pairing_code;
pub mod ripc;
pub mod ripc_call;
pub mod slice;
pub mod tracking;
pub mod transport;

pub use error::ProtoError;
