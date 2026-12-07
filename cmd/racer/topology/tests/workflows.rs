//! End-to-end tests that use only the public API.

use futures::{executor::block_on, task::noop_waker_ref};

use std::{future::Future, num::NonZeroU32, task::Context};

use topology::{Error, Maintenance, Member, Membership, Placement};

/// Test member with a 2-byte ID.
#[derive(Clone, Debug)]
struct Node([u8; 2]);

impl Member for Node {
    const DOMAIN: &'static str = "workflow-store";

    /// Return the ID.
    fn id(&self) -> &[u8] {
        &self.0
    }

    /// Every member has weight 1.
    fn weight(&self) -> NonZeroU32 {
        NonZeroU32::new(1).unwrap()
    }
}

/// Build a membership, passing members in reverse order.
fn members(ids: std::ops::Range<u16>) -> Membership<Node> {
    // Discovery order is intentionally different from membership position order.
    Membership::with_pools(
        ids.rev().map(|id| Node(id.to_be_bytes())).collect(),
        Vec::new(),
    )
    .unwrap()
}

/// Route to a key's owners: one direct link, and no relay around a failure.
#[test]
fn route_to_a_replica_directly_and_fail_blocked_links() {
    let members =
        Membership::new((0..200u16).rev().map(|id| Node(id.to_be_bytes())).collect()).unwrap();
    let placement = Placement::new(1);
    let key = b"objects/hello\0page-0";
    let replicas = block_on(placement.rank_async(&members, key)).unwrap();
    assert_eq!(replicas.len(), 3);
    for (index, &replica) in replicas.iter().enumerate() {
        assert!(!replicas[..index].contains(&replica));
    }
    assert_eq!(placement.rank(&members, key), replicas);

    let to = replicas[0];
    let from = usize::from(to == 0);
    assert_eq!(members.route(from, to, |_| false), Ok(vec![from, to]));
    // A failed link fails the route; ownership does not change.
    assert_eq!(
        members.route(from, to, |p| p == to),
        Err(Error::Unreachable)
    );
    assert_eq!(placement.rank(&members, key), replicas);
    assert_eq!(members.route(to, to, |_| true), Ok(vec![to]));
}

/// Swap memberships during async placement and recover after cancellation.
#[test]
fn replace_membership_during_pending_placement_then_fall_back_for_large_changes() {
    let old = members(0..600);
    let key = b"objects/snapshot";
    let oracle = Placement::new(0);
    let expected_old = oracle.rank(&old, key);
    let removed_id = old.members()[expected_old[0]].0;
    let mut replacement = old.members().to_vec();
    replacement.remove(expected_old[0]);
    replacement.push(Node(600u16.to_be_bytes()));
    let next = Membership::with_pools(replacement, Vec::new())
        .unwrap()
        .with_predecessor(&old);
    assert_ne!(old.identity(), next.identity());
    assert_eq!(next.position(&removed_id), None);

    let placement = Placement::new(1);
    let mut cx = Context::from_waker(noop_waker_ref());
    let mut pending = Box::pin(placement.rank_async(&old, key));
    assert!(pending.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        block_on(placement.rank_async(&next, key)),
        Err(Error::Overloaded)
    );
    assert_eq!(placement.maintain(&next), Maintenance::Blocked);
    assert_eq!(placement.maintain(&next), Maintenance::Blocked);

    // Dropping the old request frees admission. Retry the interrupted maintenance
    // before requesting a rank; an incomplete predecessor must never be reused.
    drop(pending);
    assert_eq!(placement.maintain(&next), Maintenance::Progress);
    let ranked = block_on(placement.rank_async(&next, key)).unwrap();
    assert_eq!(ranked, oracle.rank(&next, key));
    assert_eq!(ranked.len(), 3);
    assert!(
        ranked
            .iter()
            .all(|&index| next.members()[index].0 != removed_id)
    );
    assert_eq!(placement.rank(&old, key), expected_old);
    assert_eq!(placement.rank(&next, key), ranked);

    // Replacing every member exceeds the bounded predecessor hint. The public
    // workflow must still yield cooperatively and produce an exact cold ranking.
    let fresh = members(1000..1600).with_predecessor(&next);
    placement.maintain(&fresh);
    let mut pending = Box::pin(placement.rank_async(&fresh, key));
    assert!(pending.as_mut().poll(&mut cx).is_pending());
    let fresh_ranked = block_on(pending).unwrap();
    assert_eq!(fresh_ranked, oracle.rank(&fresh, key));
    assert!(
        fresh_ranked
            .iter()
            .all(|&index| { next.position(fresh.members()[index].id()).is_none() })
    );
    // Returning to a retained snapshot after eviction is still safe.
    assert_eq!(placement.rank(&old, key), expected_old);
}
