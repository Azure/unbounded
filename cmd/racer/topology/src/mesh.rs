//! Per-pool full meshes.
//!
//! Every pool is a full mesh: each member links directly to every other member
//! of the pool. A pool holds at most [`FULL_MESH_MAX`] members; a larger pool is
//! rejected when the membership is built. See `designs/racer-mesh-v2.md`.

use crate::{Member, hash};

use std::{mem::size_of, sync::Arc};

/// Most members a pool may have. Every pool is a full mesh.
pub const FULL_MESH_MAX: usize = 256;

/// Most RDMA peers a node takes (queue pairs per device).
pub const RDMA_PEERS: usize = 256;

/// Hash prefix for the symmetric edge tie-break used by RDMA ranking.
const EDGE_DOMAIN: &[u8] = b"/mesh/v2/edge\0";

/// `H("/mesh/v2/edge\0", min(a, b), max(a, b))`. Symmetric in `a` and `b`.
pub(crate) fn edge_hash<M: Member>(a: &[u8], b: &[u8]) -> u64 {
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    let mut digest = hash::domain::<M>(EDGE_DOMAIN);
    hash::bytes(&mut digest, low);
    hash::bytes(&mut digest, high);
    u64::from_be_bytes(hash::finish(digest)[..8].try_into().unwrap())
}

/// Which members a pool has. Input to [`crate::Membership::with_pools`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolSpec {
    /// Opaque pool ID. Unique within a membership.
    pub id: Box<[u8]>,

    /// RDMA preference. Higher wins.
    pub rank: u64,

    /// Member IDs in the pool. `None` means every member.
    pub members: Option<Vec<Box<[u8]>>>,
}

impl PoolSpec {
    /// The default pool: every member, rank 0, ID `default`.
    #[must_use]
    pub fn default_pool() -> Self {
        Self {
            id: (*b"default").into(),
            rank: 0,
            members: None,
        }
    }
}

/// One pool of a [`crate::Membership`]: a full mesh of its members.
///
/// Positions are positions in the membership. Methods return `None` or
/// `false` for positions that are not in the pool.
#[derive(Clone, Debug)]
pub struct Pool {
    /// Opaque pool ID.
    id: Box<[u8]>,

    /// Pool rank.
    rank: u64,

    /// Member positions, ascending. Shared with equal pools and predecessors.
    members: Arc<[usize]>,
}

impl Pool {
    /// A pool of `members` (ascending, unique).
    pub(crate) fn new(id: Box<[u8]>, rank: u64, members: Arc<[usize]>) -> Self {
        Self { id, rank, members }
    }

    /// The shared member list.
    pub(crate) fn shared_members(&self) -> &Arc<[usize]> {
        &self.members
    }

    /// Opaque pool ID.
    #[must_use]
    pub fn id(&self) -> &[u8] {
        &self.id
    }

    /// Pool rank. Higher wins.
    #[must_use]
    pub fn rank(&self) -> u64 {
        self.rank
    }

    /// Member positions, ascending.
    #[must_use]
    pub fn members(&self) -> &[usize] {
        &self.members
    }

    /// Whether `position` is in the pool.
    #[must_use]
    pub fn contains(&self, position: usize) -> bool {
        self.members.binary_search(&position).is_ok()
    }

    /// Whether `a` and `b` are distinct members of the pool, and so linked.
    #[must_use]
    pub fn edge(&self, a: usize, b: usize) -> bool {
        a != b && self.contains(a) && self.contains(b)
    }

    /// Neighbors of a member in this pool, sorted. Empty if not in the pool.
    #[must_use]
    pub fn neighbors(&self, position: usize) -> Vec<usize> {
        let mut out = Vec::new();
        self.extend_neighbors(position, &mut out);
        out
    }

    /// Append neighbors (sorted within this pool).
    pub(crate) fn extend_neighbors(&self, position: usize, out: &mut Vec<usize>) {
        if self.contains(position) {
            out.extend(self.members.iter().copied().filter(|&m| m != position));
        }
    }

    /// Any member's degree in this pool.
    #[must_use]
    pub fn max_degree(&self) -> usize {
        self.members.len().saturating_sub(1)
    }

    /// Estimated heap bytes of the member list.
    pub(crate) fn bytes(&self) -> usize {
        2 * size_of::<usize>() + self.members.len() * size_of::<usize>()
    }
}
