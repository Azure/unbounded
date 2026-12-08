//! Pure Racer wire contracts: control records, object protocol values, the
//! HTTP/1.1 head codec, and bounded binary codecs.
//!
//! This crate performs no I/O and depends on no Racer I/O crate. Transport,
//! scheduling, credential ownership, and application policy stay with callers.
//!
//! - [`control`]: bounded control records and canonical JSON.
//! - [`object`]: object identities, metadata, ranges, and client/origin heads,
//!   shared with racer-object, plus the prefetch routes.
//! - [`http`]: strict HTTP/1.1 head codec, MIME values, and byte ranges.
//! - [`codec`]: bounded binary readers and writers and canonical hexadecimal.

pub mod codec;
pub mod control;
pub mod object;

pub use racer_object_wire::http;
