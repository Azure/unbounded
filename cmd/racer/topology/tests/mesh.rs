//! Pool and route tests through the public API.

use std::{collections::BTreeSet, num::NonZeroU32};

use topology::{Error, FULL_MESH_MAX, Member, Membership, PoolSpec, RDMA_PEERS};

/// Test member with a Site.
#[derive(Clone, Debug)]
struct Node {
    id: Vec<u8>,

    site: Vec<u8>,
}

impl Member for Node {
    const DOMAIN: &'static str = "mesh-tests";

    /// Return the ID.
    fn id(&self) -> &[u8] {
        &self.id
    }

    /// Every member has weight 1.
    fn weight(&self) -> NonZeroU32 {
        NonZeroU32::new(1).unwrap()
    }

    /// Return the Site.
    fn site(&self) -> &[u8] {
        &self.site
    }
}

/// `k` members in two Sites.
fn nodes(k: usize) -> Vec<Node> {
    (0..k)
        .map(|i| Node {
            id: format!("node-{i:06}").into_bytes(),
            site: if i % 2 == 0 {
                b"a".to_vec()
            } else {
                b"b".to_vec()
            },
        })
        .collect()
}

/// Pool spec of the members in `range`.
fn pool(id: &[u8], rank: u64, all: &[Node], range: std::ops::Range<usize>) -> PoolSpec {
    PoolSpec {
        id: id.into(),
        rank,
        members: Some(
            all[range]
                .iter()
                .map(|n| n.id.clone().into_boxed_slice())
                .collect(),
        ),
    }
}

/// Every pool is a full mesh, up to the cap.
#[test]
fn pools_up_to_the_cap_are_full_meshes() {
    for k in [0, 1, 2, 3, 64, FULL_MESH_MAX] {
        let members = Membership::new(nodes(k)).unwrap();
        for a in 0..k {
            let expected: Vec<_> = (0..k).filter(|&b| b != a).collect();
            assert_eq!(members.neighbors(a), expected);
            assert_eq!(members.degree(a), k - 1);
        }
        assert_eq!(members.max_degree(), k.saturating_sub(1));
    }
}

/// A pool over the cap is rejected, whether it is the default pool or a
/// selected one. Placement-only memberships (no pools) have no cap.
#[test]
fn pools_over_the_cap_are_rejected() {
    assert_eq!(
        Membership::new(nodes(FULL_MESH_MAX + 1)).unwrap_err(),
        Error::PoolTooLarge
    );
    let all = nodes(FULL_MESH_MAX + 10);
    assert_eq!(
        Membership::with_pools(
            all.clone(),
            vec![pool(b"big", 0, &all, 0..FULL_MESH_MAX + 1)]
        )
        .unwrap_err(),
        Error::PoolTooLarge
    );
    let fits = Membership::with_pools(
        all.clone(),
        vec![
            pool(b"left", 0, &all, 0..FULL_MESH_MAX),
            pool(b"right", 0, &all, 10..FULL_MESH_MAX + 10),
        ],
    )
    .unwrap();
    assert_eq!(fits.pools().len(), 2);
    let old = Membership::new(nodes(FULL_MESH_MAX)).unwrap();
    assert_eq!(
        Membership::new_with_predecessor(nodes(FULL_MESH_MAX + 1), &old).unwrap_err(),
        Error::PoolTooLarge
    );
    assert!(Membership::with_pools(nodes(5000), vec![]).is_ok());
}

/// Routes are direct only: one link when the ends share a pool, none to
/// yourself, and a blocked or missing link is unreachable, never relayed.
#[test]
fn routes_are_direct_only() {
    let all = nodes(300);
    let members = Membership::with_pools(
        all.clone(),
        vec![
            pool(b"left", 0, &all, 0..160),
            pool(b"right", 0, &all, 140..300),
        ],
    )
    .unwrap();
    assert_eq!(members.route(0, 159, |_| false), Ok(vec![0, 159]));
    assert_eq!(members.route(299, 140, |_| false), Ok(vec![299, 140]));
    assert_eq!(members.route(150, 0, |_| false), Ok(vec![150, 0]));
    assert_eq!(members.route(150, 299, |_| false), Ok(vec![150, 299]));
    // 0 and 299 share no pool. 150 is linked to both, but never relays.
    assert!(!members.is_neighbor(0, 299));
    assert_eq!(members.route(0, 299, |_| false), Err(Error::Unreachable));
    // A blocked direct link is not routed around through a common neighbor.
    assert_eq!(members.route(0, 1, |p| p == 1), Err(Error::Unreachable));
    assert_eq!(members.route(0, 1, |p| p == 2), Ok(vec![0, 1]));
    // A route to yourself ignores blocking.
    assert_eq!(members.route(7, 7, |_| true), Ok(vec![7]));
    assert_eq!(members.route(0, 300, |_| false), Err(Error::InvalidQuery));
    assert_eq!(members.route(300, 0, |_| false), Err(Error::InvalidQuery));
    let none = Membership::with_pools(nodes(10), vec![]).unwrap();
    assert_eq!(none.route(0, 1, |_| false), Err(Error::Unreachable));
}

/// RDMA peers are within budget, eligible, symmetric, and prefer edges of
/// higher ranked pools.
#[test]
fn rdma_ranking_is_mutual_bounded_and_prefers_rank() {
    let all = nodes(250);
    let selected = pool(b"sel", 1 << 32, &all, 0..100);
    let members = Membership::with_pools(all, vec![PoolSpec::default_pool(), selected]).unwrap();
    let same_site = |a: usize, b: usize| members.members()[a].site == members.members()[b].site;
    let selector = members.pool(b"sel").unwrap();
    for budget in [0, 8, 40, RDMA_PEERS] {
        for p in (0..250).step_by(13) {
            let peers = members.rdma_peers(p, budget, same_site);
            assert!(peers.len() <= budget);
            let unique: BTreeSet<_> = peers.iter().collect();
            assert_eq!(unique.len(), peers.len());
            for &q in &peers {
                assert!(members.is_neighbor(p, q) && same_site(p, q));
                assert_eq!(
                    members.is_rdma_edge(p, q, budget, same_site),
                    members.is_rdma_edge(q, p, budget, same_site)
                );
            }
            if selector.contains(p) {
                // Selector edges come first.
                let eligible = selector
                    .neighbors(p)
                    .into_iter()
                    .filter(|&q| same_site(p, q))
                    .count();
                let taken = peers.iter().filter(|&&q| selector.edge(p, q)).count();
                assert_eq!(taken, eligible.min(budget));
            }
        }
    }
    assert!(members.rdma_peers(0, RDMA_PEERS, |_, _| false).is_empty());
}

/// Bad pools are rejected; zero pools give no edges.
#[test]
fn invalid_pools_and_zero_pools() {
    let spec = |id: &[u8], members: Option<Vec<&[u8]>>| PoolSpec {
        id: id.into(),
        rank: 0,
        members: members.map(|m| m.into_iter().map(Into::into).collect()),
    };
    let input = || nodes(10);
    assert_eq!(
        Membership::with_pools(input(), vec![spec(b"p", Some(vec![b"missing"]))]).unwrap_err(),
        Error::InvalidPool
    );
    assert_eq!(
        Membership::with_pools(
            input(),
            vec![spec(b"p", Some(vec![b"node-000001", b"node-000001"]))]
        )
        .unwrap_err(),
        Error::InvalidPool
    );
    assert_eq!(
        Membership::with_pools(input(), vec![spec(b"p", None), spec(b"p", None)]).unwrap_err(),
        Error::InvalidPool
    );
    let empty = Membership::with_pools(input(), vec![spec(b"p", Some(vec![]))]).unwrap();
    assert!(empty.pools()[0].members().is_empty());
    let none = Membership::with_pools(nodes(50), vec![]).unwrap();
    assert!(none.pools().is_empty());
    assert!(none.neighbors(0).is_empty());
    assert!(!none.is_neighbor(0, 1));
    assert_eq!(none.max_degree(), 0);
}

/// `is_neighbor` agrees with the neighbor lists both ways and rejects bad
/// positions.
#[test]
fn is_neighbor_matches_neighbor_lists() {
    let all = nodes(200);
    let members = Membership::with_pools(
        all.clone(),
        vec![pool(b"a", 0, &all, 0..120), pool(b"b", 0, &all, 100..200)],
    )
    .unwrap();
    for a in 0..200 {
        let list = members.neighbors(a);
        for b in 0..200 {
            assert_eq!(members.is_neighbor(a, b), list.contains(&b));
        }
        assert!(!members.is_neighbor(a, a));
        assert!(!members.is_neighbor(a, 200));
    }
    assert!(members.neighbors(usize::MAX).is_empty());
}
