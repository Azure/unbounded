//! Racer control plane that runs inside every racer Pod.
//!
//! There is no separate controller Deployment. Each dataplane Pod starts this
//! runtime before dataplane enrollment. Pods compete for a small number of
//! seat Leases (`racer-seat-0` to `racer-seat-15`). Seat holders serve the
//! control API (`/v1/bootstrap`, `/v1/snapshot`, `/v1/keyring`). One seat
//! holder also holds the `racer-primary`
//! Lease. Only the primary watches Nodes, Pods, ClusterCaches and seat Leases,
//! builds publications, and writes the `racer-state` Secret.
//!
//! # Durable state
//!
//! The operator creates the `racer-state` Secret empty. Its UID is the cluster
//! ID. The primary stores counters, content hashes, the cache keyring, the
//! cluster CA certificate and key, and a writer fence in it. Publications do
//! not fit in a Secret, so seats copy the current image from the primary and
//! accept it only when its hash matches the committed record.
//!
//! # Trust
//!
//! The first primary creates one cluster CA and commits it with its first
//! record, under the same term fencing as every other write. Every seat
//! loads it from the committed record and signs its serving certificate and
//! node certificates with it. Clients read the CA from the primary Lease and
//! verify seats with WebPKI; nodes get it as the only peer trust root in the
//! keyring bundle.
//!
//! # Fencing
//!
//! A resourceVersion CAS alone is not leader fencing. Each write records the
//! primary term (primary Lease UID and `leaseTransitions`) and the writer Pod
//! UID. A writer rejects state from a newer term, and never retries a conflict
//! after another writer has committed. A writer checks its Lease is still
//! fresh, by the local monotonic clock, before every commit.
//!
//! # Threads
//!
//! [`start`] spawns exactly one thread, see [`CONTROL_THREADS`]. It runs one
//! [`Authority`]: a single-threaded executor over a `racer-io` reactor
//! (`io_uring`). There is no Tokio and no thread pool. Connection and task
//! counts are fixed by [`limits`]. A simulation builds an [`Authority`] on
//! the simulated driver instead and steps it with [`Authority::turn`].
//!
//! # Discovery annotations
//!
//! See [`annotations`] for exact names shared with manifests and clients.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod annotations;
mod auth;
mod config;
mod conn;
mod control;
pub mod entropy;
mod kube;
mod lease;
pub mod limits;
mod pki;
mod primary;
mod rt;
pub mod rules;
mod seat;
mod server;
mod shared;
#[cfg(any(test, feature = "dst"))]
pub mod simulation;
mod sync;
#[cfg(test)]
mod tests;
mod tls;

pub use config::{Config, Rotation, SeatPolicy};
pub use control::{Authority, Bootstrap, Diagnostics, Handle, Role, start};
pub use racer_io::exec::Next;
pub use rules::prefills::PrefillStatusReport;
pub use shared::PrimaryView;

/// Threads started by [`start`]. The dataplane counts this against its budget.
pub const CONTROL_THREADS: usize = 1;

pub use racer_wire::control::{DiscoveredEndpoint, DiscoveredEndpoints};

/// Payload-free runtime failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The environment or a value is invalid.
    InvalidConfiguration,

    /// A required resource is not ready yet. Retry.
    Unavailable,

    /// A caller deadline passed.
    Timeout,

    /// The runtime stopped.
    Stopped,

    /// Durable state is invalid. The runtime fails closed.
    InvalidState,

    /// Local I/O failed.
    Io,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}
