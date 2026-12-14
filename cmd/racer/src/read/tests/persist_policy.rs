//! Real `Fill` persistence against the core `persist` rule the simulator uses
//! (`sim/src/node/world.rs`, `publish_page`).

use super::fill::Fixture;
use super::fill::fixture_with;
use super::*;
use racer_core::read::Persist;
use racer_core::read::PersistFacts;

const CIPHER: usize = crate::model::PAGE_BYTES as usize + 16;

/// A fixture whose dirty ciphertext limit is `dirty` bytes, with `held`
/// bytes of it already reserved, and ownership fixed to `owned`.
fn persisting(env: &racer_io::Env, owned: bool, dirty: usize) -> Fixture {
    let mut limits = crate::test_support::cluster::config(false).limits;
    limits.dirty_bytes = std::num::NonZeroUsize::new(dirty).unwrap();
    let f = fixture_with(env, 3, Some(limits));
    f.fill
        .dependencies
        .writer
        .retention()
        .set_ownership(Rc::new(move |_| owned));
    f
}

/// Seen-before (second sight) by `observations` earlier interests, then one
/// more: production `Fill::observe_verified` against `persist` for the facts
/// it saw. Owned pages bypass optional headroom but still need a dirty
/// reservation, which `persist` leaves to the caller (the simulator models
/// a failed one as `disk_write_rejected`).
#[test]
fn fill_persistence_matches_core_policy() {
    let env = racer_io::Env::host();
    let mut cases = std::collections::BTreeSet::new();
    for (owned, seen) in [(true, false), (false, false), (false, true)] {
        for (limit, held) in [
            (4 * CIPHER, 0),
            (4 * CIPHER, 2 * CIPHER - 19),
            (4 * CIPHER, 2 * CIPHER - 18),
            (4 * CIPHER, 3 * CIPHER),
            (CIPHER, CIPHER),
            (CIPHER, CIPHER - 8),
        ] {
            let f = persisting(&env, owned, limit);
            let deps = &f.fill.dependencies;
            let admission = &deps.admission;
            let page = crate::memory::tests::bundle_for(admission, f.origin.metadata.immutable());
            if seen {
                // A non-owned first sight is never persisted.
                f.fill.observe_verified(&page, &f.scope);
                assert_eq!(deps.writer.pending_count(), 0);
            }
            let cache = &f.context.object.cache;
            let reserved = (held > 0).then(|| {
                admission
                    .reserve(Some(cache), ResourceClass::DirtyCiphertext, held)
                    .unwrap()
            });
            let facts = PersistFacts {
                eligible: racer_core::read::retention_eligible(owned, true, seen),
                metadata_valid: true,
                resident: false,
                owned,
                dirty_limit: admission.limit(ResourceClass::DirtyCiphertext),
                dirty_used: admission.used(ResourceClass::DirtyCiphertext),
                amount: page.ciphertext.bytes().len(),
                one_page: CIPHER,
            };
            f.fill.observe_verified(&page, &f.scope);
            let decision = racer_core::read::persist(facts);
            let reservable = facts.dirty_used + facts.amount <= facts.dirty_limit;
            let pending = deps.writer.pending_count();
            assert_eq!(
                pending,
                usize::from(decision == Persist::Write && reservable),
                "owned={owned} seen={seen} limit={limit} held={held} {decision:?}"
            );
            assert_eq!(deps.writer.discarded_count(), 0);
            cases.insert(format!("{decision:?}/{pending}"));
            drop(reserved);
        }
    }
    // Enqueued, Write but the hard quota rejects, no optional headroom, and
    // first-sight ineligible.
    for case in ["Write/1", "Write/0", "NoHeadroom/0", "Ineligible/0"] {
        assert!(cases.contains(case), "{case}: {cases:?}");
    }
}

/// The optional headroom boundary of `persist`: a non-owned eligible page is
/// persisted only within the optional ceiling. Production
/// `Fill::persist_verified` (`src/read/fill.rs`) re-exports and calls the same
/// `optional_headroom`; this pins the boundary both use.
#[test]
fn non_owned_persistence_uses_optional_headroom() {
    let limit = 4 * CIPHER;
    for (used, expected) in [
        (0, Persist::Write),
        (CIPHER, Persist::Write),
        (2 * CIPHER - 19, Persist::Write),
        (2 * CIPHER - 18, Persist::NoHeadroom),
        (3 * CIPHER, Persist::NoHeadroom),
    ] {
        let facts = PersistFacts {
            eligible: true,
            metadata_valid: true,
            resident: false,
            owned: false,
            dirty_limit: limit,
            dirty_used: used,
            amount: 19,
            one_page: CIPHER,
        };
        assert_eq!(racer_core::read::persist(facts), expected, "{used}");
        assert_eq!(
            crate::read::fill::optional_headroom(limit, used, 19, CIPHER),
            expected == Persist::Write
        );
        assert_eq!(
            racer_core::read::persist(PersistFacts {
                owned: true,
                ..facts
            }),
            Persist::Write
        );
    }
}
