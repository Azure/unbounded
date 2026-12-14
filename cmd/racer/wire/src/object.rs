//! Object identities, metadata, ranges, and client/origin heads, shared with
//! the racer-object sidecar and re-exported here, plus the prefetch routes on
//! the client socket.
//!
//! The optional `test-util` feature also provides a controllable Unix-socket
//! origin.

pub use racer_object_wire::object::*;

pub mod prefetch;

#[cfg(feature = "test-util")]
pub mod test_util;
