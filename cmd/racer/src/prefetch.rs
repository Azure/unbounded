//! Node-local prefetch tickets on the client socket (`/v1/prefetches`).
//!
//! A client submits a ticket of object ranges. The node normalizes them to
//! `(version, page)` units, schedules missing pages to their rank-0 owners,
//! and the owners fill them through the normal flight table and persist them
//! with normal eviction. Nothing is pinned. See `designs/racer-prefetch.md`.

use crate::error::{Error, Result};

pub mod api;
pub mod metrics;
pub(crate) mod prefill;
pub mod registry;
pub mod service;
#[cfg(test)]
mod tests;

pub use racer_core::prefetch::Priority;

/// Fixed prefetch limits. These were administrator settings; they are now
/// constants so every node uses the same values.
pub const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_REFS: u64 = 16_384;
pub const MAX_TICKETS: u64 = 1024;
pub const MAX_TTL_SECS: u64 = 3600;
pub const TICKET_RETENTION_SECS: u64 = 300;
pub const DEFAULT_PENDING_BYTES: u64 = 1 << 30;
pub const MAX_PENDING_BYTES: u64 = 16 << 30;
pub const NODE_PENDING_BYTES: u64 = 64 << 30;
pub const CONCURRENT_FILLS: u64 = 16;
pub const MAX_ATTEMPTS: u64 = 5;

/// Prefetch limits. Tests may lower them; production uses [`Config::default`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub max_body_bytes: u64,
    pub max_refs: u64,
    pub max_tickets: u64,
    pub max_ttl_secs: u64,
    pub ticket_retention_secs: u64,
    pub default_pending_bytes: u64,
    pub max_pending_bytes: u64,
    pub node_pending_bytes: u64,
    pub concurrent_fills: u64,
    pub max_attempts: u64,
}

const MIB16: u64 = 16 * 1024 * 1024;

impl Default for Config {
    fn default() -> Self {
        Self {
            max_body_bytes: MAX_BODY_BYTES,
            max_refs: MAX_REFS,
            max_tickets: MAX_TICKETS,
            max_ttl_secs: MAX_TTL_SECS,
            ticket_retention_secs: TICKET_RETENTION_SECS,
            default_pending_bytes: DEFAULT_PENDING_BYTES,
            max_pending_bytes: MAX_PENDING_BYTES,
            node_pending_bytes: NODE_PENDING_BYTES,
            concurrent_fills: CONCURRENT_FILLS,
            max_attempts: MAX_ATTEMPTS,
        }
    }
}

impl Config {
    pub fn validate(self) -> Result<()> {
        let ok = (4096..=64 * 1024 * 1024).contains(&self.max_body_bytes)
            && (1..=1_048_576).contains(&self.max_refs)
            && (1..=65536).contains(&self.max_tickets)
            && (1..=86400).contains(&self.max_ttl_secs)
            && self.ticket_retention_secs <= 86400
            && (MIB16..=self.max_pending_bytes).contains(&self.default_pending_bytes)
            && (MIB16..=1 << 50).contains(&self.max_pending_bytes)
            && (MIB16..=1 << 52).contains(&self.node_pending_bytes)
            && (1..=1024).contains(&self.concurrent_fills)
            && (1..=32).contains(&self.max_attempts);
        if ok {
            Ok(())
        } else {
            Err(Error::InvalidConfiguration)
        }
    }

    /// Bounds the client-socket parser enforces before reading a body.
    pub fn limits(&self) -> racer_wire::object::prefetch::Limits {
        racer_wire::object::prefetch::Limits {
            max_body_bytes: self.max_body_bytes,
        }
    }
}
